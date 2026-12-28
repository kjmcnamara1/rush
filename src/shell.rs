//! Shell execution: statements, `&&`/`||` lists, pipelines, redirections and jobs.
//! The state lives in `Interp::shell` because Ruby code can run command lines too.

use crate::ruby::{Emit, Interp, Names};
use crate::syntax::{self, Op, Pipeline, Redir, Stage};
use std::collections::{BTreeMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Seek, Write};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// What the line editor's highlighter/completer can see, refreshed after every line.
#[derive(Default)]
pub struct Shared {
    pub names: Names,
    pub abbrs: BTreeMap<String, String>,
    pub aliases: BTreeMap<String, String>,
    pub bindings: Vec<(String, String)>,
    pub bindings_dirty: bool,
}

#[derive(Default)]
pub struct State {
    pub status: i32,
    pub interactive: bool,
    pub shared: Arc<Mutex<Shared>>,
    pub exit: Option<i32>,
    /// rush owns the terminal and hands it to foreground jobs (interactive, on a tty).
    job_control: bool,
    pub jobs: Vec<Job>,
    /// Running the left side of `&&`/`||`: a Ruby condition shouldn't echo `=> true`.
    condition: bool,
}

pub struct Job {
    id: usize,
    pgid: i32,
    pids: Vec<i32>,
    text: String,
    stopped: bool,
}

/// Change directory and keep `$PWD` and `$OLDPWD` true for child processes.
pub fn chdir(to: &str) -> io::Result<()> {
    let old = std::env::current_dir();
    std::env::set_current_dir(to)?;
    let now = std::env::current_dir()?;
    // SAFETY: single-threaded here.
    unsafe {
        if let Ok(old) = old {
            std::env::set_var("OLDPWD", old);
        }
        std::env::set_var("PWD", &now);
    }
    if std::env::var_os("RUSH_ZOXIDE").is_some_and(|v| v == "1") {
        let path = now.display().to_string();
        let _ = std::thread::Builder::new().spawn(move || {
            let _ = Command::new("zoxide")
                .args(["add", "--", &path])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        });
    }
    Ok(())
}

/// Unquote a single POSIX-shell token (used for `mise hook-env -s bash` output).
fn unquote_sh(raw: &str) -> String {
    let mut out = String::new();
    let mut chars = raw.chars().peekable();
    let mut quote = None;
    while let Some(c) = chars.next() {
        match (quote, c) {
            (None, q @ ('\'' | '"')) => quote = Some(q),
            (Some(q), c) if c == q => quote = None,
            (Some('\''), c) => out.push(c),
            (Some('"'), '\\') => match chars.next() {
                Some(e @ ('"' | '\\' | '$' | '`')) => out.push(e),
                Some(e) => {
                    out.push('\\');
                    out.push(e);
                }
                None => {}
            },
            (None, '\\') => {
                if let Some(e) = chars.next() {
                    out.push(e);
                }
            }
            (_, c) => out.push(c),
        }
    }
    out
}

/// Run `mise hook-env -s bash` and apply its `export`/`unset` lines to this process.
pub fn apply_mise_env() {
    if !std::env::var_os("RUSH_MISE").is_some_and(|v| v == "1") {
        return;
    }
    let Ok(out) = Command::new("mise").args(["hook-env", "-s", "bash"]).stderr(std::process::Stdio::null()).output() else {
        return;
    };
    if !out.status.success() {
        return;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    // SAFETY: rush is single-threaded between prompts/commands.
    unsafe {
        for line in text.lines() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("export ") {
                if let Some((k, v)) = rest.split_once('=')
                    && !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                        std::env::set_var(k, unquote_sh(v));
                    }
            } else if let Some(k) = line.strip_prefix("unset ") {
                let k = k.trim();
                if !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    std::env::remove_var(k);
                }
            }
        }
    }
}

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

/// Ctrl-C arrived while rush itself was running (a Ruby loop, a mixed pipeline).
pub fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::Relaxed)
}

pub fn clear_interrupt() {
    INTERRUPTED.store(false, Ordering::Relaxed);
}

extern "C" fn on_sigint(_: libc::c_int) {
    INTERRUPTED.store(true, Ordering::Relaxed);
}

const JOB_SIGNALS: [libc::c_int; 4] = [libc::SIGQUIT, libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU];

/// Children start with default signal handling, whatever rush ignores. Async-signal-safe.
pub fn reset_signals() {
    // SAFETY: signal(2) is async-signal-safe; called between fork and exec.
    unsafe {
        for sig in JOB_SIGNALS.into_iter().chain([libc::SIGINT, libc::SIGPIPE]) {
            libc::signal(sig, libc::SIG_DFL);
        }
    }
}

/// An anonymous in-memory file: the pipe between two in-process Ruby stages.
pub fn pipe() -> io::Result<(File, File)> {
    let mut fds = [0; 2];
    // SAFETY: pipe2 fills both fds on success; each is owned by exactly one File.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    use std::os::fd::FromRawFd;
    Ok(unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) })
}

pub fn memfd() -> io::Result<File> {
    // SAFETY: memfd_create returns a fresh fd we own, or -1.
    let fd = unsafe { libc::memfd_create(c"rush".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is valid and owned by nobody else.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn dup_std(fd: i32) -> io::Result<File> {
    // SAFETY: 0-2 stay open for rush's whole life.
    unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned().map(File::from)
}

fn apply_redir(io: &mut [Option<File>; 3], r: &Redir) -> Result<(), String> {
    match r {
        Redir::In(p) => io[0] = Some(File::open(p).map_err(|e| format!("{p}: {e}"))?),
        Redir::Out { fd, path, append } => {
            let f = OpenOptions::new().create(true).write(true).append(*append).truncate(!*append).open(path).map_err(|e| format!("{path}: {e}"))?;
            io[*fd as usize] = Some(f);
        }
        Redir::Dup { fd, to } => {
            if !(0..=2).contains(to) {
                return Err(format!("{fd}>&{to}: only file descriptors 0-2 are supported"));
            }
            let f = match &io[*to as usize] {
                Some(f) => f.try_clone(),
                None => dup_std(*to),
            };
            io[*fd as usize] = Some(f.map_err(|e| e.to_string())?);
        }
    }
    Ok(())
}

enum Wait {
    Done(i32),
    Stopped,
}

fn wait_pid(pid: i32, untraced: bool) -> Wait {
    let mut st = 0;
    loop {
        // SAFETY: plain waitpid on our own child.
        let r = unsafe { libc::waitpid(pid, &mut st, if untraced { libc::WUNTRACED } else { 0 }) };
        if r >= 0 {
            break;
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Wait::Done(1);
        }
    }
    if libc::WIFSTOPPED(st) {
        Wait::Stopped
    } else if libc::WIFSIGNALED(st) {
        Wait::Done(128 + libc::WTERMSIG(st))
    } else {
        Wait::Done(libc::WEXITSTATUS(st))
    }
}

fn give_terminal(pgid: i32) {
    // SAFETY: rush ignores SIGTTOU, so this can't stop us.
    unsafe { libc::tcsetpgrp(0, pgid) };
}

fn own_pgrp() -> i32 {
    // SAFETY: no arguments, can't fail.
    unsafe { libc::getpgrp() }
}

impl Interp {
    pub fn new(interactive: bool) -> Interp {
        let mut i = Interp::default();
        i.shell.interactive = interactive;
        i
    }

    /// Take the terminal: own process group, Ctrl-C/Ctrl-Z go to foreground jobs, not rush.
    pub fn init_job_control(&mut self) {
        // SAFETY: installs an async-signal-safe handler and ignores job-control signals, like every shell.
        unsafe {
            libc::signal(libc::SIGINT, on_sigint as *const () as libc::sighandler_t);
            for sig in JOB_SIGNALS {
                libc::signal(sig, libc::SIG_IGN);
            }
            if libc::getpgrp() != libc::getpid() {
                libc::setpgid(0, 0);
            }
            self.shell.job_control = libc::isatty(0) == 1 && libc::tcsetpgrp(0, libc::getpgrp()) == 0;
        }
    }

    pub fn expand_abbr(&self, line: &str) -> String {
        let shared = self.shell.shared.lock().unwrap();
        let trimmed = line.trim_start();
        let word = trimmed.split_whitespace().next().unwrap_or("");
        match shared.abbrs.get(word) {
            Some(exp) => format!("{exp}{}", &trimmed[word.len()..]),
            None => line.to_owned(),
        }
    }

    /// Recursively expand aliases at the start of each command stage (cycle-safe; `command` bypasses).
    fn expand_aliases(&self, text: &str, names: &Names) -> String {
        let aliases = self.shell.shared.lock().unwrap().aliases.clone();
        if aliases.is_empty() {
            return text.to_owned();
        }
        let mut out = String::with_capacity(text.len());
        let mut at = 0;
        for range in syntax::split_pipes(text) {
            out.push_str(&text[at..range.start]);
            let piece = &text[range.clone()];
            let lead = piece.len() - piece.trim_start().len();
            let body = &piece[lead..];
            let expanded = expand_stage_alias(body, &aliases, names);
            out.push_str(&piece[..lead]);
            out.push_str(&expanded);
            at = range.end;
        }
        out.push_str(&text[at..]);
        out
    }

    fn set_status(&mut self, status: i32) {
        self.shell.status = status;
        syntax::LAST_STATUS.store(status, Ordering::Relaxed);
    }

    /// Run a line or a whole script: `;`/newline-separated statements, each an `&&`/`||` list.
    pub fn run_line(&mut self, text: &str) {
        let mut rest = text;
        while let Some((stmt, tail)) = syntax::next_statement(rest, &self.names()) {
            rest = tail;
            let stmt = stmt.trim();
            if stmt.is_empty() || stmt.starts_with('#') {
                continue;
            }
            if interrupted() || self.shell.exit.is_some() {
                break;
            }
            let list = syntax::and_or(stmt, &self.names());
            let status = if list.background {
                self.background(stmt.trim_end_matches('&').trim_end(), &list.parts)
            } else {
                self.run_and_or(&list.parts)
            };
            self.set_status(status);
        }
        self.shell.shared.lock().unwrap().names = self.names();
    }

    pub fn run_script(&mut self, text: &str) {
        let body = if text.starts_with("#!") { text.split_once('\n').map_or("", |(_, b)| b) } else { text };
        self.run_line(body);
    }

    fn run_and_or(&mut self, parts: &[(Option<Op>, &str)]) -> i32 {
        let mut status = self.shell.status;
        for (k, &(op, text)) in parts.iter().enumerate() {
            self.shell.condition = k + 1 < parts.len();
            let go = match op {
                None => true,
                Some(Op::And) => status == 0,
                Some(Op::Or) => status != 0,
            };
            if !go {
                continue;
            }
            if interrupted() || self.shell.exit.is_some() {
                break;
            }
            let names = self.names();
            let expanded = self.expand_aliases(text, &names);
            let parsed = if expanded.contains("$(") {
                let snap = self.var_snapshot();
                let lookup = |n: &str| snap.get(n).cloned().or_else(|| syntax::env_lookup(n));
                let mut capture = |cmd: &str| self.capture(cmd, None);
                syntax::parse_pipeline_with(&expanded, &names, &lookup, &mut capture)
            } else {
                let lookup = |n: &str| self.var_words(n).or_else(|| syntax::env_lookup(n));
                syntax::parse_pipeline(&expanded, &names, &lookup)
            };
            status = match parsed {
                Ok(p) => self.run_pipeline(p, &expanded),
                Err(e) => {
                    eprintln!("rush: {e}");
                    2
                }
            };
            self.set_status(status);
        }
        status
    }

    /// `cmd &`: fork the whole shell, so Ruby stages run in the background too.
    fn background(&mut self, text: &str, parts: &[(Option<Op>, &str)]) -> i32 {
        let _ = io::stdout().flush();
        // SAFETY: rush is single-threaded, so the child can keep running Rust code.
        match unsafe { libc::fork() } {
            -1 => {
                eprintln!("rush: fork: {}", io::Error::last_os_error());
                1
            }
            0 => {
                // SAFETY: own process group, so terminal signals don't reach the job.
                unsafe { libc::setpgid(0, 0) };
                self.shell.job_control = false;
                self.shell.interactive = false;
                self.shell.jobs.clear();
                self.forget_cruby();
                let status = self.run_and_or(parts);
                let _ = io::stdout().flush();
                // SAFETY: skip destructors and atexit handlers that belong to the parent shell.
                unsafe { libc::_exit(status) }
            }
            pid => {
                // SAFETY: mirrors the child's setpgid to close the race.
                unsafe { libc::setpgid(pid, pid) };
                let id = self.add_job(pid, vec![pid], text, false);
                if self.shell.interactive {
                    eprintln!("[{id}] {pid}");
                }
                0
            }
        }
    }

    fn add_job(&mut self, pgid: i32, pids: Vec<i32>, text: &str, stopped: bool) -> usize {
        let id = self.shell.jobs.iter().map(|j| j.id).max().unwrap_or(0) + 1;
        self.shell.jobs.push(Job { id, pgid, pids, text: text.to_owned(), stopped });
        id
    }

    /// Collect finished background jobs; called before each prompt.
    pub fn reap_jobs(&mut self) {
        let interactive = self.shell.interactive;
        self.shell.jobs.retain_mut(|job| {
            let mut stopped = job.stopped;
            job.pids.retain(|&pid| {
                let mut st = 0;
                let flags = libc::WNOHANG | libc::WUNTRACED | libc::WCONTINUED;
                // SAFETY: non-blocking waitpid on our own child.
                match unsafe { libc::waitpid(pid, &mut st, flags) } {
                    0 => true,
                    r if r == pid && libc::WIFSTOPPED(st) => {
                        stopped = true;
                        true
                    }
                    r if r == pid && libc::WIFCONTINUED(st) => {
                        stopped = false;
                        true
                    }
                    _ => false,
                }
            });
            job.stopped = stopped;
            if job.pids.is_empty() && interactive {
                eprintln!("[{}] done  {}", job.id, job.text);
            }
            !job.pids.is_empty()
        });
    }

    /// An interactive rush exiting takes its jobs with it, like fish.
    pub fn hangup_jobs(&self) {
        for j in &self.shell.jobs {
            // SAFETY: signals our own jobs' process groups.
            unsafe {
                libc::kill(-j.pgid, libc::SIGHUP);
                libc::kill(-j.pgid, libc::SIGCONT);
            }
        }
    }

    /// `kill %2` → `kill -- -<pgid>`: the external kill knows nothing about jobs.
    fn kill_jobspecs(&self, argv: &mut Vec<String>) -> Result<(), String> {
        let Some(first) = argv.iter().position(|a| a.starts_with('%')) else { return Ok(()) };
        for a in argv.iter_mut().filter(|a| a.starts_with('%')) {
            *a = format!("-{}", self.shell.jobs[self.pick_job(Some(a))?].pgid);
        }
        if !argv[..first].iter().any(|a| a == "--") {
            argv.insert(first, "--".into());
        }
        Ok(())
    }

    fn pick_job(&self, arg: Option<&String>) -> Result<usize, String> {
        let found = match arg {
            None => self.shell.jobs.len().checked_sub(1),
            Some(a) => {
                let id: usize = a.trim_start_matches('%').parse().map_err(|_| format!("{a}: not a job number"))?;
                self.shell.jobs.iter().position(|j| j.id == id)
            }
        };
        found.ok_or_else(|| "no such job".into())
    }

    /// Wait for job `idx`'s processes; a stopped job stays in the table.
    fn wait_job(&mut self, idx: usize, foreground: bool) -> i32 {
        let job = &mut self.shell.jobs[idx];
        let untraced = self.shell.job_control;
        if foreground && untraced {
            give_terminal(job.pgid);
        }
        let mut status = 0;
        let mut stopped = vec![];
        for pid in std::mem::take(&mut job.pids) {
            match wait_pid(pid, untraced) {
                Wait::Done(st) => status = st,
                Wait::Stopped => stopped.push(pid),
            }
        }
        if foreground && untraced {
            give_terminal(own_pgrp());
        }
        if stopped.is_empty() {
            self.shell.jobs.remove(idx);
            return status;
        }
        job.pids = stopped;
        job.stopped = true;
        eprintln!("rush: job {} stopped: {}", job.id, job.text);
        148
    }

    fn builtin(&mut self, argv: &[String]) -> Option<i32> {
        Some(match argv[0].as_str() {
            "cd" => {
                let home = std::env::var("HOME").unwrap_or_default();
                let zoxide_on = std::env::var_os("RUSH_ZOXIDE").is_some_and(|v| v == "1");
                let target = match argv.len() {
                    1 => home,
                    2 if argv[1] == "-" => std::env::var("OLDPWD").unwrap_or(home),
                    2 if std::path::Path::new(&argv[1]).is_dir() => argv[1].clone(),
                    _ if zoxide_on => {
                        let cwd = std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default();
                        match Command::new("zoxide").args(["query", "--exclude", &cwd, "--"]).args(&argv[1..]).output() {
                            Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_owned(),
                            _ => argv[1..].join(" "),
                        }
                    }
                    _ => argv[1].clone(),
                };
                match chdir(&target) {
                    Ok(()) => 0,
                    Err(e) => {
                        eprintln!("cd: {target}: {e}");
                        1
                    }
                }
            }
            "exit" => {
                self.shell.exit = Some(argv.get(1).and_then(|c| c.parse().ok()).unwrap_or(self.shell.status));
                self.shell.exit.unwrap()
            }
            "abbr" => {
                let mut shared = self.shell.shared.lock().unwrap();
                match argv.get(1) {
                    None => shared.abbrs.iter().for_each(|(k, v)| println!("abbr {k} {v}")),
                    Some(flag) if flag == "--erase" || flag == "-e" => {
                        argv[2..].iter().for_each(|k| drop(shared.abbrs.remove(k)));
                    }
                    Some(name) if argv.len() > 2 => drop(shared.abbrs.insert(name.clone(), argv[2..].join(" "))),
                    Some(name) => {
                        eprintln!("abbr: {name}: missing expansion");
                        return Some(2);
                    }
                }
                0
            }
            "alias" => {
                let mut shared = self.shell.shared.lock().unwrap();
                match argv.get(1) {
                    None => shared.aliases.iter().for_each(|(k, v)| println!("alias {k}={v:?}")),
                    Some(flag) if flag == "--erase" || flag == "-e" => {
                        argv[2..].iter().for_each(|k| drop(shared.aliases.remove(k)));
                    }
                    Some(spec) if argv.len() == 2 => match spec.split_once('=') {
                        Some((k, v)) if !k.is_empty() => drop(shared.aliases.insert(k.to_owned(), v.to_owned())),
                        _ => match shared.aliases.get(spec) {
                            Some(v) => println!("alias {spec}={v:?}"),
                            None => {
                                eprintln!("alias: {spec}: not found");
                                return Some(1);
                            }
                        },
                    },
                    Some(name) => {
                        shared.aliases.insert(name.clone(), argv[2..].join(" "));
                    }
                }
                0
            }
            "unalias" => {
                let mut shared = self.shell.shared.lock().unwrap();
                argv[1..].iter().for_each(|k| drop(shared.aliases.remove(k)));
                0
            }
            "bind" => {
                let mut shared = self.shell.shared.lock().unwrap();
                match argv.get(1) {
                    None => shared.bindings.iter().for_each(|(k, v)| println!("bind {k} {v}")),
                    Some(flag) if flag == "--erase" || flag == "-e" => {
                        for k in &argv[2..] {
                            shared.bindings.retain(|(bk, _)| bk != k);
                        }
                        shared.bindings_dirty = true;
                    }
                    Some(key) if argv.len() > 2 => {
                        let action = argv[2..].join(" ");
                        if let Some(entry) = shared.bindings.iter_mut().find(|(bk, _)| bk == key) {
                            entry.1 = action;
                        } else {
                            shared.bindings.push((key.clone(), action));
                        }
                        shared.bindings_dirty = true;
                    }
                    Some(key) => {
                        eprintln!("bind: {key}: missing action");
                        return Some(2);
                    }
                }
                0
            }
            "source" => match argv.get(1) {
                Some(path) => {
                    let real = syntax::expand_tilde(path);
                    match std::fs::read_to_string(&real) {
                        Ok(text) => {
                            self.run_script(&text);
                            self.shell.status
                        }
                        Err(e) => {
                            eprintln!("source: {real}: {e}");
                            1
                        }
                    }
                }
                None => {
                    eprintln!("source: missing file name");
                    2
                }
            },
            "jobs" => {
                self.reap_jobs();
                for j in &self.shell.jobs {
                    println!("[{}] {}  {}", j.id, if j.stopped { "stopped" } else { "running" }, j.text);
                }
                0
            }
            "fg" | "bg" => match self.pick_job(argv.get(1)) {
                Err(e) => {
                    eprintln!("{}: {e}", argv[0]);
                    1
                }
                Ok(idx) => {
                    let job = &mut self.shell.jobs[idx];
                    job.stopped = false;
                    // SAFETY: signals our own job's process group.
                    unsafe { libc::kill(-job.pgid, libc::SIGCONT) };
                    if argv[0] == "fg" {
                        eprintln!("{}", job.text);
                        self.wait_job(idx, true)
                    } else {
                        0
                    }
                }
            },
            "wait" => {
                let mut status = 0;
                if argv.len() > 1 {
                    match self.pick_job(argv.get(1)) {
                        Ok(idx) => status = self.wait_job(idx, false),
                        Err(e) => {
                            eprintln!("wait: {e}");
                            return Some(1);
                        }
                    }
                }
                while let Some(idx) = self.shell.jobs.iter().position(|j| !j.stopped).filter(|_| argv.len() == 1) {
                    status = self.wait_job(idx, false);
                }
                status
            }
            _ => return None,
        })
    }

    pub fn run_pipeline(&mut self, p: Pipeline, text: &str) -> i32 {
        let mut stages = p.stages;
        if let Some((Stage::Cmd(argv), _)) = stages.first_mut().filter(|(s, _)| matches!(s, Stage::Cmd(a) if a[0] == "kill"))
            && let Err(e) = self.kill_jobspecs(argv) {
                eprintln!("kill: {e}");
                return 1;
            }
        if let [(Stage::Cmd(argv), redirs)] = &stages[..]
            && redirs.is_empty()
                && let Some(st) = self.builtin(argv) {
                    return st;
                }
        match self.wire(&stages) {
            Ok(ios) => self.launch(stages, ios, text),
            Err(e) => {
                eprintln!("rush: {e}");
                1
            }
        }
    }

    /// stdin/stdout/stderr for every stage. In-process Ruby stages run one at a time, so
    /// output headed into a later Ruby stage is buffered in a memfd instead of a pipe.
    fn wire(&self, stages: &[(Stage, Vec<Redir>)]) -> Result<Vec<[Option<File>; 3]>, String> {
        let is_ruby = |s: &Stage| matches!(s, Stage::Ruby(_) | Stage::Func(..));
        let n = stages.len();
        let mut ios: Vec<[Option<File>; 3]> = (0..n).map(|_| [None, None, None]).collect();
        for i in 0..n.saturating_sub(1) {
            let buffered = is_ruby(&stages[i + 1].0) && stages[..=i].iter().any(|(s, _)| is_ruby(s));
            let (r, w) = if buffered {
                let f = memfd().map_err(|e| e.to_string())?;
                (f.try_clone().map_err(|e| e.to_string())?, f)
            } else {
                let (r, w) = io::pipe().map_err(|e| e.to_string())?;
                (File::from(OwnedFd::from(r)), File::from(OwnedFd::from(w)))
            };
            ios[i][1] = Some(w);
            ios[i + 1][0] = Some(r);
        }
        for (io, (_, redirs)) in ios.iter_mut().zip(stages) {
            for r in redirs {
                apply_redir(io, r)?;
            }
        }
        Ok(ios)
    }

    fn launch(&mut self, stages: Vec<(Stage, Vec<Redir>)>, mut ios: Vec<[Option<File>; 3]>, text: &str) -> i32 {
        let n = stages.len();
        let job_control = self.shell.job_control && stages.iter().all(|(s, _)| matches!(s, Stage::Cmd(_) | Stage::Unknown(_)));
        let to_terminal = ios[n - 1][1].is_none();
        if to_terminal {
            // Inside a Ruby stage, a command's output is that stage's output.
            ios[n - 1][1] = self.current_out();
        }
        let emit = match (n, to_terminal) {
            (1, true) if self.nested() || !self.shell.interactive || self.shell.condition => Emit::Quiet,
            (1, true) => Emit::Echo,
            _ => Emit::Lines,
        };
        let mut status = 0;
        let mut pgid = 0;
        let mut pids: Vec<(usize, i32)> = vec![];
        let mut ruby = vec![];
        for (i, ((stage, _), io)) in stages.into_iter().zip(ios).enumerate() {
            let last = i + 1 == n;
            match stage {
                Stage::Cmd(mut argv) => {
                    if argv.first().is_some_and(|a| a == "command") {
                        argv.remove(0);
                        if argv.is_empty() {
                            continue;
                        }
                    }
                    let mut envs = vec![];
                    let mut idx = 0;
                    while idx < argv.len() {
                        let Some((k, v)) = syntax::split_env_assign(&argv[idx]) else { break };
                        envs.push((k.to_owned(), v.to_owned()));
                        idx += 1;
                    }
                    if idx > 0 {
                        argv.drain(..idx);
                    }
                    if argv.is_empty() {
                        // Standalone `FOO=bar` sets the env var for the shell.
                        // SAFETY: single-threaded here.
                        unsafe {
                            for (k, v) in envs {
                                std::env::set_var(k, v);
                            }
                        }
                        continue;
                    }
                    let [stdin, stdout, stderr] = io;
                    let mut cmd = Command::new(&argv[0]);
                    cmd.args(&argv[1..]);
                    for (k, v) in envs {
                        cmd.env(k, v);
                    }
                    stdin.map(|f| cmd.stdin(f));
                    stdout.map(|f| cmd.stdout(f));
                    stderr.map(|f| cmd.stderr(f));
                    let group = pgid;
                    // SAFETY: only async-signal-safe calls between fork and exec.
                    unsafe {
                        cmd.pre_exec(move || {
                            if job_control {
                                libc::setpgid(0, group);
                                libc::tcsetpgrp(0, libc::getpgrp());
                            }
                            reset_signals();
                            Ok(())
                        });
                    }
                    match cmd.spawn() {
                        Ok(child) => {
                            let pid = child.id() as i32;
                            if job_control {
                                pgid = if pgid == 0 { pid } else { pgid };
                                // SAFETY: mirrors the child's own setpgid to close the race.
                                unsafe { libc::setpgid(pid, pgid) };
                            }
                            pids.push((i, pid));
                        }
                        Err(e) => {
                            eprintln!("rush: {}: {e}", argv[0]);
                            status = if last { 127 } else { status };
                        }
                    }
                }
                Stage::Unknown(name) => {
                    eprintln!("rush: unknown command or method: {name}");
                    status = if last { 127 } else { status };
                }
                Stage::Func(name, words) => match self.shell_call(&name, &words) {
                    Ok(src) => ruby.push((i, src, io)),
                    Err(e) => {
                        eprintln!("rush: {e}");
                        status = if last { 2 } else { status };
                    }
                },
                Stage::Ruby(src) => ruby.push((i, src, io)),
            }
        }
        if job_control && pgid != 0 {
            give_terminal(pgid);
        }
        let mut done: Vec<(usize, i32)> = vec![];
        let ruby_at: Vec<usize> = ruby.iter().map(|(i, ..)| *i).collect();
        for (k, (i, src, [stdin, stdout, stderr])) in ruby.into_iter().enumerate() {
            if k > 0 {
                // Commands between two Ruby stages write a memfd: they must finish before it is read.
                let prev = ruby_at[k - 1];
                for (j, pid) in pids.iter().copied().filter(|&(j, _)| prev < j && j < i).collect::<Vec<_>>() {
                    pids.retain(|&(_, p)| p != pid);
                    if let Wait::Done(st) = wait_pid(pid, false) {
                        done.push((j, st));
                    }
                }
            }
            let mut stdin = stdin;
            if let Some(f) = &mut stdin {
                let _ = f.rewind(); // memfds were just written; pipes ignore this
            }
            // SAFETY: point fd 2 at the stage's stderr for the duration, then restore it.
            let saved_err = stderr.map(|f| unsafe {
                let saved = libc::dup(2);
                libc::dup2(f.as_raw_fd(), 2);
                saved
            });
            let next_is_ruby = ruby_at.get(k + 1) == Some(&(i + 1));
            let st = self.run(&src, stdin, stdout, if next_is_ruby { Emit::Carry } else { emit });
            if let Some(saved) = saved_err {
                // SAFETY: `saved` is the dup made above.
                unsafe {
                    libc::dup2(saved, 2);
                    libc::close(saved);
                }
            }
            if i + 1 == n {
                status = st;
            }
        }
        self.carry_clear();
        let mut stopped = vec![];
        for (i, pid) in pids {
            match wait_pid(pid, job_control) {
                Wait::Done(st) => done.push((i, st)),
                Wait::Stopped => stopped.push(pid),
            }
        }
        if let Some(&(_, st)) = done.iter().find(|(i, _)| i + 1 == n) {
            status = st;
        }
        if job_control && pgid != 0 {
            give_terminal(own_pgrp());
        }
        if !stopped.is_empty() {
            let id = self.add_job(pgid, stopped, text, true);
            eprintln!("rush: job {id} stopped: {text}");
            return 148;
        }
        if status == 130 {
            INTERRUPTED.store(true, Ordering::Relaxed); // Ctrl-C ends the rest of the line or script
        }
        status
    }
}

fn expand_stage_alias(body: &str, aliases: &BTreeMap<String, String>, names: &Names) -> String {
    let mut cur = body.to_owned();
    let mut seen = HashSet::new();
    while let Some(word) = cur.split_whitespace().next() {
        if word == "command" || seen.contains(word) {
            break;
        }
        if names.locals.contains(word) || !aliases.contains_key(word) {
            break;
        }
        let Some(exp) = aliases.get(word) else { break };
        seen.insert(word.to_owned());
        let rest = &cur[word.len()..];
        cur = format!("{exp}{rest}");
    }
    cur
}
