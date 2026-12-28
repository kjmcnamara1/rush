//! A long-lived CRuby process for Ruby that rush's own evaluator doesn't cover.
//! Classes, objects, gems and globals live on in it between lines. Each request
//! hands over the stage's stdin/stdout/stderr as real fds, so output streams and
//! `system("vim")` gets the terminal.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};

const SERVER: &str = r##"
require "socket"
$__s = UNIXSocket.for_fd(Integer(ENV.delete("RUSH_SOCK")))
$__rush = ENV.delete("RUSH_EXE")
def __rush_read = Array.new(Integer($__s.gets || exit)) { $__s.read(Integer($__s.gets)) }
def __rush_write(*f) = $__s.write("#{f.size}\n" + f.map { "#{_1.bytesize}\n#{_1}" }.join)
def __rush_lit?(v)
  case v
  when Integer, String, Symbol, nil, true, false then true
  when Float then v.finite?
  when Array then v.all? { __rush_lit?(_1) }
  else false
  end
end
def __rush_sh(line, &b)
  pre = b ? b.binding.local_variables.filter_map { |k| v = b.binding.local_variable_get(k); "#{k} = #{v.inspect}\n" if __rush_lit?(v) && !k.start_with?("__") }.join : ""
  system($__rush, "-c", pre + line)
  nil
end
__top = binding
loop do
  ios = begin
    Array.new(3) { $__s.recv_io }
  rescue SocketError, IOError, SystemCallError
    exit! # rush closed the socket
  end
  mode, input, argv, cwd, env, pre, code = __rush_read
  saved = [STDIN, STDOUT, STDERR].map(&:dup)
  [STDIN, STDOUT, STDERR].zip(ios) { |a, b| a.reopen(b) }
  ios.each(&:close)
  STDOUT.sync = true
  status = 0
  b = __top
  begin
    Dir.chdir(cwd)
    ENV.replace(env.split("\0").to_h { _1.split("=", 2) })
    ARGV.replace(eval(argv))
    if input == "1"
      b = STDIN.each_line(chomp: true).to_a.instance_eval { binding }
      __top.local_variables.each { |k| b.local_variable_set(k, __top.local_variable_get(k)) }
    end
    b.eval(pre)
    r = b.eval(code, "(rush)")
    status = 1 if r == false
    case mode
    when "echo" then puts "=> #{r.inspect}" unless r.nil?
    when "lines"
      r = nil if input == "1" && r.equal?(b.receiver) # `| each { ... }` returns its input; don't print it again
      (r.respond_to?(:each) && !r.is_a?(String) && !r.is_a?(Hash)) ? r.each { puts _1 } : (puts r unless r.nil?)
    end
  rescue SystemExit => e
    status = e.status
  rescue Interrupt
    status = 130
  rescue Errno::EPIPE
    status = 141
  rescue Exception => e
    STDERR.puts "rush: #{e.message} (#{e.class})"
    status = 1
  end
  b.local_variables.each { |k| __top.local_variable_set(k, b.local_variable_get(k)) } unless b.equal?(__top)
  (global_variables.grep(/\A\$[A-Z][A-Z0-9_]*\z/) - %i[$DEBUG $VERBOSE $FILENAME $PROGRAM_NAME $LOAD_PATH $LOADED_FEATURES]).each { |g| v = eval(g.to_s); ENV[g.to_s[1..]] = v.to_s unless v.nil? }
  begin; STDOUT.flush; STDERR.flush; rescue IOError, SystemCallError; end
  [STDIN, STDOUT, STDERR].zip(saved) { |a, s| a.reopen(s); s.close }
  vars = __top.local_variables.reject { _1.start_with?("__") }
  lit, foreign = vars.partition { __rush_lit?(__top.local_variable_get(_1)) }
  funcs = Object.private_instance_methods(false).reject { _1.start_with?("__rush") }.map { |m| "#{m} #{method(m).parameters.map { |k, n| "#{k}:#{n}" }.join(",")}" }
  __rush_write(status.to_s, lit.map { "#{_1} = #{__top.local_variable_get(_1).inspect}" }.join("\n"), foreign.join(" "), funcs.join("\n"), ENV.map { "#{_1}=#{_2}" }.join("\0"), Dir.pwd)
end
"##;

pub struct Server {
    child: Child,
    sock: UnixStream,
    reader: BufReader<UnixStream>,
}

pub struct Reply {
    pub status: i32,
    /// `x = 1` lines for every literal top-level local.
    pub sync: String,
    /// Top-level locals holding objects only CRuby can represent.
    pub foreign: Vec<String>,
    /// Top-level methods defined in CRuby: (name, `kind:name` parameter list).
    pub funcs: Vec<(String, Vec<(String, String)>)>,
}

pub struct Request<'a> {
    pub mode: &'a str,
    pub input: Option<&'a File>,
    pub out: Option<&'a File>,
    pub argv: &'a str,
    pub pre: &'a str,
    pub code: &'a str,
}

fn send_fd(sock: &UnixStream, fd: RawFd) -> io::Result<()> {
    let mut byte = [0u8; 1];
    let mut iov = libc::iovec { iov_base: byte.as_mut_ptr().cast(), iov_len: 1 };
    // SAFETY: plain sendmsg with one SCM_RIGHTS control message sized by CMSG_SPACE.
    unsafe {
        let space = libc::CMSG_SPACE(size_of::<RawFd>() as u32) as usize;
        let mut cbuf = vec![0u8; space];
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<RawFd>(), fd);
        if libc::sendmsg(sock.as_raw_fd(), &msg, 0) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn frame(fields: &[&[u8]]) -> Vec<u8> {
    let mut out = format!("{}\n", fields.len()).into_bytes();
    for f in fields {
        out.extend_from_slice(format!("{}\n", f.len()).as_bytes());
        out.extend_from_slice(f);
    }
    out
}

fn read_fields(r: &mut impl BufRead) -> io::Result<Vec<String>> {
    let num = |r: &mut dyn BufRead| -> io::Result<usize> {
        let mut line = String::new();
        if r.read_line(&mut line)? == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the CRuby process exited"));
        }
        line.trim().parse().map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad reply from CRuby"))
    };
    let n = num(r)?;
    (0..n)
        .map(|_| {
            let len = num(r)?;
            let mut buf = vec![0; len];
            r.read_exact(&mut buf)?;
            Ok(String::from_utf8_lossy(&buf).into_owned())
        })
        .collect()
}

impl Server {
    pub fn start() -> io::Result<Server> {
        let (sock, theirs) = UnixStream::pair()?;
        let fd = theirs.as_raw_fd();
        let mut cmd = Command::new("ruby");
        cmd.arg("-e").arg(SERVER).env("RUSH_SOCK", fd.to_string());
        if let Ok(exe) = std::env::current_exe() {
            cmd.env("RUSH_EXE", exe);
        }
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                libc::fcntl(fd, libc::F_SETFD, 0);
                crate::shell::reset_signals();
                Ok(())
            });
        }
        let child = cmd.spawn()?;
        drop(theirs);
        let reader = BufReader::new(sock.try_clone()?);
        Ok(Server { child, sock, reader })
    }

    pub fn eval(&mut self, req: Request) -> io::Result<Reply> {
        let fd = |f: Option<&File>, default: RawFd| f.map_or(default, |f| f.as_raw_fd());
        send_fd(&self.sock, fd(req.input, 0))?;
        send_fd(&self.sock, fd(req.out, 1))?;
        send_fd(&self.sock, 2)?;
        let cwd = std::env::current_dir()?;
        let env: Vec<String> = std::env::vars().map(|(k, v)| format!("{k}={v}")).collect();
        let input = if req.input.is_some() { "1" } else { "0" };
        let msg = frame(&[
            req.mode.as_bytes(),
            input.as_bytes(),
            req.argv.as_bytes(),
            cwd.as_os_str().as_encoded_bytes(),
            env.join("\0").as_bytes(),
            req.pre.as_bytes(),
            req.code.as_bytes(),
        ]);
        self.sock.write_all(&msg)?;
        let f = read_fields(&mut self.reader)?;
        let [status, sync, foreign, funcs, env, cwd] = <[String; 6]>::try_from(f)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad reply from CRuby"))?;
        apply_env(&env);
        if std::env::current_dir().ok().as_deref() != Some(std::path::Path::new(&cwd)) {
            let _ = crate::shell::chdir(&cwd);
        }
        let funcs = funcs
            .lines()
            .filter_map(|l| {
                let (name, params) = l.split_once(' ')?;
                let params = params.split(',').filter_map(|p| p.split_once(':')).map(|(k, n)| (k.into(), n.into())).collect();
                Some((name.to_owned(), params))
            })
            .collect();
        Ok(Reply {
            status: status.parse().unwrap_or(1),
            sync,
            foreign: foreign.split_whitespace().map(str::to_owned).collect(),
            funcs,
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Make rush's environment match what CRuby left behind (`ENV["X"] = ...`, `$X = ...`).
fn apply_env(dump: &str) {
    let new: std::collections::HashMap<&str, &str> = dump.split('\0').filter_map(|kv| kv.split_once('=')).collect();
    // SAFETY: rush is single-threaded while running Ruby.
    unsafe {
        for (k, _) in std::env::vars_os() {
            if let Some(k) = k.to_str().filter(|k| !new.contains_key(k)) {
                std::env::remove_var(k);
            }
        }
        for (k, v) in new {
            if std::env::var(k).ok().as_deref() != Some(v) {
                std::env::set_var(k, v);
            }
        }
    }
}
