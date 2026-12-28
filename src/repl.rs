//! Interactive frontend: fish-style highlighting, autosuggestions, completion.

use crate::ruby::Interp;
use crate::shell::{self, Shared};
use crate::syntax::{self, Kind};
use nu_ansi_term::{Color, Style};
use reedline::{
    default_emacs_keybindings, ColumnarMenu, CompletionResult, Completer, DefaultHinter, EditCommand, Emacs,
    FileBackedHistory, Highlighter, KeyCode, KeyModifiers, Keybindings, MenuBuilder, Prompt, PromptEditMode,
    PromptHistorySearch, Reedline, ReedlineEvent, ReedlineMenu, SearchDirection, SearchQuery, Signal, Span,
    StyledText, Suggestion, ValidationResult, Validator,
};
use std::borrow::Cow;
use std::collections::HashSet;
use std::io::{self, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Hl(Arc<Mutex<Shared>>);

impl Highlighter for Hl {
    fn highlight(&self, line: &str, _cursor: usize) -> StyledText {
        let shared = self.0.lock().unwrap();
        let mut out = StyledText::new();
        let mut at = 0;
        for piece in syntax::split_stages(line) {
            out.push((Style::new(), line[at..piece.start].to_owned()));
            let text = &line[piece.clone()];
            let lead = text.len() - text.trim_start().len();
            out.push((Style::new(), text[..lead].to_owned()));
            let body = &text[lead..];
            let first_word = body.split_whitespace().next().unwrap_or("");
            let is_alias = shared.aliases.contains_key(first_word);
            let head_len = if is_alias {
                first_word.len()
            } else {
                body.find(|c: char| c.is_whitespace() || "([{.=".contains(c)).unwrap_or(body.len())
            };
            let (head, rest) = body.split_at(head_len);
            let b = line.as_bytes();
            let after_pipe = piece.start > 0 && b[piece.start - 1] == b'|' && (piece.start < 2 || b[piece.start - 2] != b'|');
            let head_style = match syntax::classify(body, &shared.names, !after_pipe) {
                Kind::Ruby => Color::Purple.normal(),
                Kind::Cmd if is_alias || syntax::BUILTINS.contains(&head) || shared.abbrs.contains_key(head) => Color::Cyan.bold(),
                Kind::Cmd => Color::Blue.bold(),
                Kind::Func => Color::Cyan.bold(),
                Kind::Unknown if rest.is_empty() && line.len() == piece.end => Color::Default.normal(),
                Kind::Unknown => Color::Red.normal(),
            };
            out.push((head_style, head.to_owned()));
            out.push((Color::Default.normal(), rest.to_owned()));
            at = piece.end;
        }
        out.push((Style::new(), line[at..].to_owned()));
        out
    }
}

struct Comp(Arc<Mutex<Shared>>);

impl Completer for Comp {
    fn complete(&mut self, line: &str, pos: usize) -> CompletionResult {
        let before = &line[..pos];
        let start = before.rfind(|c: char| c.is_whitespace() || c == '|').map_or(0, |i| i + 1);
        let word = &before[start..];
        let first = before[..start].trim_end().is_empty() || before[..start].trim_end().ends_with('|');
        let span = Span::new(start, pos);
        let mut items: Vec<(String, bool)> = vec![];
        if first && !word.contains('/') {
            let shared = self.0.lock().unwrap();
            let cmds: Vec<String> = shared
                .names
                .funcs
                .iter()
                .chain(shared.aliases.keys())
                .chain(shared.abbrs.keys())
                .cloned()
                .chain(syntax::BUILTINS.iter().map(|s| (*s).to_owned()))
                .collect();
            items.extend(cmds.into_iter().filter(|c| c.starts_with(word)).map(|c| (c, true)));
            items.extend(path_commands(word).into_iter().map(|c| (c, true)));
        } else {
            let (dir, file) = match word.rfind('/') {
                Some(i) => (&word[..=i], &word[i + 1..]),
                None => ("", word),
            };
            let real_dir = syntax::expand_tilde(if dir.is_empty() { "." } else { dir });
            if let Ok(rd) = std::fs::read_dir(&real_dir) {
                for e in rd.flatten() {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if name.starts_with(file) && (file.starts_with('.') || !name.starts_with('.')) {
                        let is_dir = e.path().is_dir();
                        items.push((format!("{dir}{name}{}", if is_dir { "/" } else { "" }), !is_dir));
                    }
                }
            }
        }
        items.sort();
        items.dedup();
        let sugg: Vec<Suggestion> = items
            .into_iter()
            .map(|(value, ws)| Suggestion { value, span, append_whitespace: ws, ..Default::default() })
            .collect();
        CompletionResult::fresh(sugg)
    }
}

fn path_commands(prefix: &str) -> Vec<String> {
    use std::os::unix::fs::PermissionsExt;
    let mut out = vec![];
    for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        let Ok(rd) = std::fs::read_dir(dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with(prefix) && e.metadata().is_ok_and(|m| m.permissions().mode() & 0o111 != 0) {
                out.push(name);
            }
        }
    }
    out
}

struct Val(Arc<Mutex<Shared>>);

impl Validator for Val {
    fn validate(&self, line: &str) -> ValidationResult {
        if syntax::incomplete(line, &self.0.lock().unwrap().names) {
            ValidationResult::Incomplete
        } else {
            ValidationResult::Complete
        }
    }
}

struct P {
    status: i32,
    /// Left and right prompt as printed by `$RUSH_PROMPT`. Run once per prompt, since reedline renders on every key.
    external: Option<(String, String)>,
}

/// `$RUSH_PROMPT = "starship"`: that program draws the prompt, called with starship's arguments.
fn external_prompt(status: i32, jobs: usize, took: Duration) -> Option<(String, String)> {
    let program = std::env::var("RUSH_PROMPT").ok().filter(|p| !p.is_empty())?;
    // SAFETY: TIOCGWINSZ only fills in `size`.
    let columns = unsafe {
        let mut size: libc::winsize = std::mem::zeroed();
        libc::ioctl(1, libc::TIOCGWINSZ, &mut size);
        if size.ws_col == 0 { 80 } else { size.ws_col }
    };
    let start = |right: bool| {
        Command::new(&program)
            .arg("prompt")
            .args(right.then_some("--right"))
            .arg(format!("--status={status}"))
            .arg(format!("--jobs={jobs}"))
            .arg(format!("--cmd-duration={}", took.as_millis()))
            .arg(format!("--terminal-width={columns}"))
            // Starship runs `custom` modules with this shell, and those are written for sh.
            .env("STARSHIP_SHELL", "sh")
            // Makes starship log each warning once per session instead of at every prompt.
            .env("STARSHIP_SESSION_KEY", std::process::id().to_string())
            .stdout(Stdio::piped())
            .spawn()
    };
    let finish = |child: io::Result<Child>| {
        let out = child?.wait_with_output()?;
        if !out.status.success() {
            return Err(io::Error::other(out.status.to_string()));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let (left, right) = (start(false), start(true));
    match (finish(left), finish(right)) {
        (Ok(left), Ok(right)) => Some((left, right)),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("rush: $RUSH_PROMPT: {program}: {e}");
            None
        }
    }
}

/// Compute the transient prompt left text when `$RUSH_TRANSIENT_PROMPT` is set.
fn transient_prompt_text(sh: &mut Interp, status: i32) -> Option<String> {
    let spec = std::env::var("RUSH_TRANSIENT_PROMPT").ok().filter(|p| !p.is_empty())?;
    if spec == "starship" {
        let module = |name: &str| {
            Command::new("starship")
                .args(["module", name])
                .arg(format!("--status={status}"))
                .env("STARSHIP_SHELL", "sh")
                .env("STARSHIP_SESSION_KEY", std::process::id().to_string())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default()
        };
        let lb = module("line_break");
        let dir = module("directory");
        let sh_mod = module("shell");
        let ch = module("character");
        return Some(format!("{lb} {dir}{sh_mod}{ch}"));
    }
    Some(sh.capture(&spec, None))
}

struct TransientP(Arc<Mutex<String>>);

impl Prompt for TransientP {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        Cow::Owned(self.0.lock().unwrap().clone())
    }
    fn render_prompt_right(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn render_prompt_indicator(&self, _: PromptEditMode) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn get_prompt_color(&self) -> Color {
        Color::Default
    }
    fn get_prompt_right_color(&self) -> Color {
        Color::Default
    }
    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn render_prompt_history_search_indicator(&self, _: PromptHistorySearch) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
}

/// Emit DECSCUSR escape sequence for `$RUSH_CURSOR` (`bar`, `block`, `underline`, etc.).
fn apply_cursor() {
    let seq = match std::env::var("RUSH_CURSOR").ok().as_deref() {
        Some("bar" | "line" | "steady-bar") => "\x1b[6 q",
        Some("blinking-bar" | "blinking-line") => "\x1b[5 q",
        Some("block" | "steady-block") => "\x1b[2 q",
        Some("blinking-block") => "\x1b[1 q",
        Some("underline" | "steady-underline") => "\x1b[4 q",
        Some("blinking-underline") => "\x1b[3 q",
        _ => return,
    };
    let mut out = io::stdout().lock();
    let _ = out.write_all(seq.as_bytes()).and_then(|_| out.flush());
}

fn reset_cursor() {
    if std::env::var("RUSH_CURSOR").is_ok_and(|c| !c.is_empty()) {
        let mut out = io::stdout().lock();
        let _ = out.write_all(b"\x1b[0 q").and_then(|_| out.flush());
    }
}

fn parse_key(spec: &str) -> Option<(KeyModifiers, KeyCode)> {
    let parts: Vec<&str> = spec.split('-').collect();
    let (key_part, mods) = parts.split_last()?;
    let mut m = KeyModifiers::NONE;
    for p in mods {
        match p.to_ascii_lowercase().as_str() {
            "ctrl" | "c" => m |= KeyModifiers::CONTROL,
            "alt" | "m" | "meta" => m |= KeyModifiers::ALT,
            "shift" | "s" => m |= KeyModifiers::SHIFT,
            _ => return None,
        }
    }
    let code = match key_part.to_ascii_lowercase().as_str() {
        "backspace" | "bs" => KeyCode::Backspace,
        "delete" | "del" => KeyCode::Delete,
        "enter" | "return" => KeyCode::Enter,
        "tab" => KeyCode::Tab,
        "backtab" | "btab" => KeyCode::BackTab,
        "esc" | "escape" => KeyCode::Esc,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" | "pgup" => KeyCode::PageUp,
        "pagedown" | "pgdn" => KeyCode::PageDown,
        "space" => KeyCode::Char(' '),
        s if s.starts_with('f') && s[1..].parse::<u8>().is_ok() => KeyCode::F(s[1..].parse().ok()?),
        s if s.chars().count() == 1 => KeyCode::Char(s.chars().next()?),
        _ => return None,
    };
    Some((m, code))
}

fn parse_action(action: &str) -> ReedlineEvent {
    match action.trim() {
        "backward-char" | "left" => ReedlineEvent::Left,
        "forward-char" | "right" => ReedlineEvent::Right,
        "up-or-search" | "up" => ReedlineEvent::Up,
        "down-or-search" | "down" => ReedlineEvent::Down,
        "history-search-backward" => ReedlineEvent::SearchHistory,
        "previous-history" => ReedlineEvent::PreviousHistory,
        "next-history" => ReedlineEvent::NextHistory,
        "backward-kill-word" => ReedlineEvent::Edit(vec![EditCommand::BackspaceWord]),
        "kill-word" => ReedlineEvent::Edit(vec![EditCommand::DeleteWord]),
        "backward-kill-line" => ReedlineEvent::Edit(vec![EditCommand::CutFromStart]),
        "kill-line" => ReedlineEvent::Edit(vec![EditCommand::KillLine]),
        "beginning-of-line" => ReedlineEvent::Edit(vec![EditCommand::MoveToLineStart { select: false }]),
        "end-of-line" => ReedlineEvent::Edit(vec![EditCommand::MoveToLineEnd { select: false }]),
        "clear-screen" => ReedlineEvent::ClearScreen,
        "toggle-comment" => ReedlineEvent::ExecuteHostCommand("__rush_toggle_comment".into()),
        "fzf-history" => ReedlineEvent::ExecuteHostCommand("__rush_fzf_history".into()),
        "fzf-file" => ReedlineEvent::ExecuteHostCommand("__rush_fzf_file".into()),
        "fzf-cd" => ReedlineEvent::ExecuteHostCommand("__rush_fzf_cd".into()),
        "complete" => ReedlineEvent::UntilFound(vec![ReedlineEvent::Menu("completion_menu".into()), ReedlineEvent::MenuNext]),
        "accept-autosuggestion" => ReedlineEvent::HistoryHintComplete,
        "accept-autosuggestion-word" => ReedlineEvent::HistoryHintWordComplete,
        other => ReedlineEvent::ExecuteHostCommand(other.to_owned()),
    }
}

fn build_keybindings(shared: &Arc<Mutex<Shared>>) -> Keybindings {
    let mut keys = default_emacs_keybindings();
    keys.add_binding(
        KeyModifiers::NONE,
        KeyCode::Tab,
        ReedlineEvent::UntilFound(vec![ReedlineEvent::Menu("completion_menu".into()), ReedlineEvent::MenuNext]),
    );
    let custom = {
        let mut s = shared.lock().unwrap();
        s.bindings_dirty = false;
        s.bindings.clone()
    };
    for (k, action) in custom {
        match parse_key(&k) {
            Some((mods, code)) => keys.add_binding(mods, code, parse_action(&action)),
            None => eprintln!("rush: bind: unknown key '{k}'"),
        }
    }
    keys
}

fn toggle_comment(buf: &str) -> String {
    let lines: Vec<&str> = buf.split('\n').collect();
    let non_empty: Vec<&&str> = lines.iter().filter(|l| !l.trim().is_empty()).collect();
    let uncomment = !non_empty.is_empty() && non_empty.iter().all(|l| l.trim_start().starts_with('#'));
    lines
        .into_iter()
        .map(|l| {
            if uncomment {
                let lead = l.len() - l.trim_start().len();
                let rest = &l[lead..];
                if let Some(after) = rest.strip_prefix("# ") {
                    format!("{}{after}", &l[..lead])
                } else if let Some(after) = rest.strip_prefix('#') {
                    format!("{}{after}", &l[..lead])
                } else {
                    l.to_owned()
                }
            } else {
                format!("# {l}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn quote_word(s: &str) -> String {
    if s.chars().all(|c| c.is_alphanumeric() || "-_./:@+=".contains(c)) {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn run_fzf(input: Option<&[u8]>, extra_args: &[&str]) -> Option<String> {
    let mut cmd = Command::new("fzf");
    cmd.args(extra_args).stdout(Stdio::piped()).stderr(Stdio::inherit());
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::inherit());
    }
    let mut child = cmd.spawn().ok()?;
    if let (Some(bytes), Some(mut stdin)) = (input, child.stdin.take()) {
        let _ = stdin.write_all(bytes);
    }
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let trimmed = text.trim_end_matches('\n');
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn fzf_list(cmd_line: &str) -> Option<Vec<u8>> {
    let out = Command::new("sh").args(["-c", cmd_line]).stdout(Stdio::piped()).stderr(Stdio::null()).output().ok()?;
    out.status.success().then_some(out.stdout)
}

impl Prompt for P {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        if let Some((left, _)) = &self.external {
            return left.into();
        }
        let cwd = std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default();
        let home = std::env::var("HOME").unwrap_or_default();
        let short = match cwd.strip_prefix(&home) {
            Some(rest) if !home.is_empty() => format!("~{rest}"),
            _ => cwd,
        };
        Cow::Owned(Color::Green.paint(short).to_string())
    }
    fn render_prompt_right(&self) -> Cow<'_, str> {
        if let Some((_, right)) = &self.external {
            return right.into();
        }
        Cow::Owned(if self.status == 0 { String::new() } else { Color::Red.paint(format!("[{}]", self.status)).to_string() })
    }
    fn render_prompt_indicator(&self, _: PromptEditMode) -> Cow<'_, str> {
        Cow::Borrowed(if self.external.is_some() { "" } else { " ❯ " })
    }
    fn get_prompt_color(&self) -> Color {
        Color::Default
    }
    fn get_prompt_right_color(&self) -> Color {
        Color::Default
    }
    fn right_prompt_on_last_line(&self) -> bool {
        true
    }
    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        Cow::Borrowed("  … ")
    }
    fn render_prompt_history_search_indicator(&self, s: PromptHistorySearch) -> Cow<'_, str> {
        Cow::Owned(format!("(search: {}) ", s.term))
    }
}

pub fn run(sh: &mut Interp) {
    sh.init_job_control();
    let data = std::env::var("XDG_DATA_HOME").unwrap_or_else(|_| format!("{}/.local/share", std::env::var("HOME").unwrap_or_default()));
    let dir = std::path::PathBuf::from(data).join("rush");
    let _ = std::fs::create_dir_all(&dir);
    let history = FileBackedHistory::with_file(10_000, dir.join("history")).ok();

    let transient_text = Arc::new(Mutex::new(String::new()));
    let use_transient = std::env::var("RUSH_TRANSIENT_PROMPT").is_ok_and(|s| !s.is_empty());

    let mut ed = Reedline::create()
        .with_highlighter(Box::new(Hl(sh.shell.shared.clone())))
        .with_hinter(Box::new(DefaultHinter::default().with_style(Style::new().fg(Color::DarkGray))))
        .with_completer(Box::new(Comp(sh.shell.shared.clone())))
        .with_validator(Box::new(Val(sh.shell.shared.clone())))
        .with_menu(ReedlineMenu::EngineCompleter(Box::new(ColumnarMenu::default().with_name("completion_menu"))))
        .with_edit_mode(Box::new(Emacs::new(build_keybindings(&sh.shell.shared))));
    if use_transient {
        ed = ed.with_transient_prompt(Box::new(TransientP(transient_text.clone())));
    }
    if let Some(h) = history {
        ed = ed.with_history(Box::new(h));
    }

    let mut took = Duration::ZERO;
    let mut resuming = false;
    let mut external = None;
    loop {
        if sh.shell.shared.lock().unwrap().bindings_dirty {
            ed = ed.with_edit_mode(Box::new(Emacs::new(build_keybindings(&sh.shell.shared))));
        }
        if !resuming {
            sh.reap_jobs();
            shell::apply_mise_env();
            external = external_prompt(sh.shell.status, sh.shell.jobs.len(), std::mem::take(&mut took));
            if use_transient && let Some(t) = transient_prompt_text(sh, sh.shell.status) {
                *transient_text.lock().unwrap() = t;
            }
        }
        resuming = false;
        apply_cursor();
        shell::clear_interrupt();
        match ed.read_line(&P { status: sh.shell.status, external: external.clone() }) {
            Ok(Signal::Success(line)) => {
                let start = Instant::now();
                sh.run_line(&sh.expand_abbr(&line));
                took = start.elapsed();
                if let Some(code) = sh.shell.exit {
                    reset_cursor();
                    sh.hangup_jobs();
                    std::process::exit(code);
                }
            }
            Ok(Signal::HostCommand(cmd)) => match cmd.as_str() {
                "__rush_toggle_comment" => {
                    let toggled = toggle_comment(ed.current_buffer_contents());
                    ed.run_edit_commands(&[EditCommand::Clear, EditCommand::InsertString(toggled)]);
                    resuming = true;
                }
                "__rush_fzf_history" => {
                    let query = ed.current_buffer_contents().to_owned();
                    let mut seen = HashSet::new();
                    let mut items = vec![];
                    if let Ok(found) = ed.history_mut().search(SearchQuery::everything(SearchDirection::Backward, None)) {
                        for item in found {
                            if seen.insert(item.command_line.clone()) {
                                items.push(item.command_line);
                            }
                        }
                    }
                    let joined = items.join("\n");
                    if let Some(choice) = run_fzf(Some(joined.as_bytes()), &["--scheme=history", "--tiebreak=index", &format!("--query={query}")]) {
                        ed.run_edit_commands(&[EditCommand::Clear, EditCommand::InsertString(choice)]);
                    }
                    resuming = true;
                }
                "__rush_fzf_file" => {
                    let list = std::env::var("FZF_DEFAULT_COMMAND")
                        .ok()
                        .filter(|c| !c.is_empty())
                        .and_then(|c| fzf_list(&c));
                    if let Some(picked) = run_fzf(list.as_deref(), &[]) {
                        let quoted = picked.lines().map(quote_word).collect::<Vec<_>>().join(" ");
                        ed.run_edit_commands(&[EditCommand::InsertString(quoted)]);
                    }
                    resuming = true;
                }
                "__rush_fzf_cd" => {
                    let fd_opts = std::env::var("FD_OPTIONS").unwrap_or_default();
                    let list = fzf_list(&format!("fd --type d {fd_opts}")).or_else(|| fzf_list("find . -mindepth 1 -type d"));
                    if let Some(dir) = run_fzf(list.as_deref(), &[])
                        && let Err(e) = shell::chdir(&dir) {
                            eprintln!("cd: {dir}: {e}");
                        }
                }
                other => {
                    let start = Instant::now();
                    sh.run_line(other);
                    took = start.elapsed();
                }
            },
            Ok(Signal::CtrlC(_)) => continue,
            Ok(Signal::CtrlD) => break,
            Ok(_) => continue,
            Err(e) => {
                eprintln!("rush: {e}");
                break;
            }
        }
    }
    reset_cursor();
    sh.hangup_jobs();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_parsing_and_toggle_comment() {
        assert_eq!(parse_key("alt-h"), Some((KeyModifiers::ALT, KeyCode::Char('h'))));
        assert_eq!(parse_key("ctrl-backspace"), Some((KeyModifiers::CONTROL, KeyCode::Backspace)));
        assert_eq!(parse_key("ctrl-delete"), Some((KeyModifiers::CONTROL, KeyCode::Delete)));
        assert_eq!(parse_key("ctrl-c"), Some((KeyModifiers::CONTROL, KeyCode::Char('c'))));
        assert_eq!(toggle_comment("echo hi"), "# echo hi");
        assert_eq!(toggle_comment("# echo hi"), "echo hi");
        assert_eq!(toggle_comment("a\n# b"), "# a\n# # b");
        assert_eq!(toggle_comment("# a\n# b"), "a\nb");
    }
}
