//! Turns text into statements, `&&`/`||` lists and pipelines, and decides which stages are commands and which are Ruby.

use crate::ruby::{self, Names};
use std::ops::Range;

#[derive(Debug, PartialEq)]
pub enum Stage {
    Cmd(Vec<String>),
    Ruby(String),
    /// A Ruby method called shell-style: `deploy prod --force`.
    Func(String, Vec<String>),
    Unknown(String),
}

/// Applied in order, like POSIX shells: `> f 2>&1` sends both to `f`.
#[derive(Debug, PartialEq, Clone)]
pub enum Redir {
    In(String),
    Out { fd: i32, path: String, append: bool },
    /// `2>&1`: make `fd` a copy of `to`.
    Dup { fd: i32, to: i32 },
}

#[derive(Debug)]
pub struct Pipeline {
    pub stages: Vec<(Stage, Vec<Redir>)>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Op {
    And,
    Or,
}

/// `a && b || c &`. Parts stay unparsed text: each is parsed right before it runs, after earlier parts' effects.
#[derive(Debug, PartialEq)]
pub struct AndOr<'a> {
    pub parts: Vec<(Option<Op>, &'a str)>,
    pub background: bool,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Cmd,
    Ruby,
    Func,
    Unknown,
}

/// `$?` in shell words.
pub static LAST_STATUS: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

pub const BUILTINS: &[&str] = &["cd", "exit", "abbr", "alias", "unalias", "bind", "source", "command", "jobs", "fg", "bg", "wait"];
const KEYWORDS: &[&str] = &[
    "def", "if", "unless", "while", "until", "case", "class", "module", "begin", "return", "yield", "nil", "self",
    "not", "for", "loop", "lambda", "proc", "defined?", "end", "else", "elsif", "do", "then", "when", "in", "rescue",
    "ensure", "break", "next", "redo", "retry", "super", "alias", "undef", "and", "or", "true", "false", "__method__",
];
/// Kernel methods that should never resolve to a same-named binary (`print`, `p`).
const KERNEL: &[&str] = &[
    "puts", "print", "p", "pp", "require", "require_relative", "load", "raise", "sleep", "rand", "format", "sprintf",
    "printf", "gets", "warn", "abort", "at_exit", "srand", "Integer", "Float", "String", "Array",
];

/// Byte offsets of everything outside quotes, brackets and comments.
fn top_level(line: &str) -> Vec<usize> {
    let b = line.as_bytes();
    let (mut depth, mut quote, mut i) = (0i32, None, 0);
    let mut out = vec![];
    while i < b.len() {
        let c = b[i];
        match quote {
            Some(q) if c == b'\\' && q != b'\'' => i += 1,
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None => match c {
                b'\\' => i += 1,
                b'#' if i == 0 || b[i - 1].is_ascii_whitespace() => {
                    while i + 1 < b.len() && b[i + 1] != b'\n' {
                        i += 1;
                    }
                }
                b'"' | b'\'' | b'`' => quote = Some(c),
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth -= 1,
                _ if depth == 0 => out.push(i),
                _ => {}
            },
        }
        i += 1;
    }
    out
}

/// The ranges between `(offset, len)` cuts.
fn split_cuts(line: &str, cuts: &[(usize, usize)]) -> Vec<Range<usize>> {
    let mut out = vec![];
    let mut start = 0;
    for &(at, len) in cuts {
        out.push(start..at);
        start = at + len;
    }
    out.push(start..line.len());
    out
}

/// Byte ranges of the `|`-separated pieces of `line`, ignoring `|` inside quotes, brackets and `||`.
pub fn split_pipes(line: &str) -> Vec<Range<usize>> {
    let b = line.as_bytes();
    let cuts: Vec<_> = top_level(line)
        .into_iter()
        .filter(|&i| b[i] == b'|' && b.get(i + 1) != Some(&b'|') && (i == 0 || b[i - 1] != b'|'))
        .map(|i| (i, 1))
        .collect();
    split_cuts(line, &cuts)
}

/// Where each command could start, for highlighting: split at top-level `|`, `||`, `&&`, `&`, `;` and newlines.
pub fn split_stages(line: &str) -> Vec<Range<usize>> {
    let b = line.as_bytes();
    let mut cuts = vec![];
    let mut skip = false;
    for i in top_level(line) {
        if std::mem::take(&mut skip) {
            continue;
        }
        match (b[i], b.get(i + 1)) {
            (b'|', Some(b'|')) | (b'&', Some(b'&')) => {
                cuts.push((i, 2));
                skip = true;
            }
            (b'&', Some(b'>')) => {}
            (b'&', _) if i > 0 && b[i - 1] == b'>' => {} // `2>&1`
            (b'|' | b'&' | b';' | b'\n', _) => cuts.push((i, 1)),
            _ => {}
        }
    }
    split_cuts(line, &cuts)
}

pub fn which(cmd: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let executable = |p: &std::path::Path| p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    if cmd.contains('/') {
        return executable(std::path::Path::new(cmd));
    }
    std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|d| executable(&d.join(cmd))))
}

pub fn expand_tilde(p: &str) -> String {
    match p.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{}{rest}", std::env::var("HOME").unwrap_or_default()),
        _ => p.to_owned(),
    }
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `KEY=value` where `KEY` is a shell env var name (used for `NVIM_APPNAME=nvim-lazyvim nvim`).
pub fn split_env_assign(word: &str) -> Option<(&str, &str)> {
    let (k, v) = word.split_once('=')?;
    let mut cs = k.chars();
    let first = cs.next()?;
    ((first.is_ascii_alphabetic() || first == '_') && cs.all(|c| c.is_ascii_alphanumeric() || c == '_')).then_some((k, v))
}

/// Decide whether one pipeline piece is a command or Ruby (xonsh-style: Ruby names win).
pub fn classify(text: &str, names: &Names, first_stage: bool) -> Kind {
    let t = text.trim();
    let mut toks = t.split_whitespace();
    let Some(word) = toks.next() else { return Kind::Ruby };
    if BUILTINS.contains(&word) || names.aliases.contains(word) {
        return Kind::Cmd;
    }
    if split_env_assign(word).is_some() && toks.clone().any(|w| split_env_assign(w).is_none()) {
        return Kind::Cmd;
    }
    let c = word.chars().next().unwrap_or(' ');
    if !(c.is_alphabetic() || c == '_' || c == '/' || c == '~' || (c == '.' && word.contains('/'))) {
        return Kind::Ruby;
    }
    let path_like = word.find('/').is_some_and(|i| !word[..i].contains(['[', '(', '"', '\'', '{']));
    if path_like || c == '~' {
        return Kind::Cmd;
    }
    let len = word.find(|c: char| !(is_ident(c) || c == '?' || c == '!')).unwrap_or(word.len());
    let (name, attached) = word.split_at(len);
    if KEYWORDS.contains(&name) || names.locals.contains(name) {
        return Kind::Ruby;
    }
    // `test = 1`, `x += 2`: assignment wins even when a same-named binary exists.
    let next = toks.next();
    if next.is_some_and(|n| n.contains('=') && n.chars().all(|c| "=+-*/%<>&|^!~".contains(c))) {
        return Kind::Ruby;
    }
    if names.funcs.contains(name) {
        let rest = t[word.len()..].trim();
        let commas: Vec<_> = top_level(rest).into_iter().filter(|&i| rest.as_bytes()[i] == b',').collect();
        let ruby_args = !attached.is_empty()
            || rest.starts_with('(')
            || !commas.is_empty()
            || rest.split_whitespace().any(|w| names.locals.contains(w));
        return if ruby_args { Kind::Ruby } else { Kind::Func };
    }
    if attached.is_empty() && KERNEL.contains(&name) {
        return Kind::Ruby;
    }
    if which(word) {
        return Kind::Cmd;
    }
    let next_is_op = next.is_some_and(|n| n.chars().all(|c| "=+-*/%<>&|^!?.{".contains(c)));
    if !first_stage || (!attached.is_empty() && !attached.starts_with('-')) || next_is_op {
        return Kind::Ruby;
    }
    Kind::Unknown
}

/// Shell tokens: words (already expanded) and redirection operators.
#[derive(Debug, PartialEq)]
pub enum Tok {
    Word(String),
    Out { fd: i32, append: bool },
    /// `&>` / `&>>`
    Both(bool),
    In,
    Dup { fd: i32, to: i32 },
}

/// Resolves `$name` to zero or more words. Shells pass Ruby locals first, then the environment.
pub type Lookup<'a> = &'a dyn Fn(&str) -> Option<Vec<String>>;
/// Runs a `$(...)` command substitution and returns its captured stdout.
pub type Capture<'a> = &'a mut dyn FnMut(&str) -> String;

pub fn env_lookup(name: &str) -> Option<Vec<String>> {
    std::env::var(name).ok().map(|v| vec![v])
}

/// Extract the body inside `$(...)` starting right after `$(`, respecting nested parens and quotes.
fn read_subst(chars: &mut std::iter::Peekable<std::str::Chars>) -> Result<String, String> {
    let mut cmd = String::new();
    let mut depth = 1usize;
    let mut quote = None;
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), '\\') if q != '\'' => {
                cmd.push(c);
                if let Some(e) = chars.next() {
                    cmd.push(e);
                }
            }
            (Some(q), c) if c == q => {
                quote = None;
                cmd.push(c);
            }
            (Some(_), c) => cmd.push(c),
            (None, '\\') => {
                cmd.push(c);
                if let Some(e) = chars.next() {
                    cmd.push(e);
                }
            }
            (None, c @ ('\'' | '"')) => {
                quote = Some(c);
                cmd.push(c);
            }
            (None, '(') => {
                depth += 1;
                cmd.push(c);
            }
            (None, ')') => {
                depth -= 1;
                if depth == 0 {
                    return Ok(cmd);
                }
                cmd.push(c);
            }
            (None, c) => cmd.push(c),
        }
    }
    Err("unterminated $(...) command substitution".into())
}

#[derive(Default)]
struct Word {
    text: String,
    pat: String,
    have: bool,
    glob: bool,
    quoted: bool,
}

impl Word {
    fn lit(&mut self, t: &str) {
        self.have = true;
        self.text.push_str(t);
        self.pat.push_str(&glob::Pattern::escape(t));
    }

    fn finish(&mut self, toks: &mut Vec<Tok>) -> Result<(), String> {
        let w = std::mem::take(self);
        if w.glob {
            let mut hits: Vec<String> =
                glob::glob(&w.pat).map_err(|e| e.to_string())?.filter_map(Result::ok).map(|p| p.display().to_string()).collect();
            if hits.is_empty() {
                return Err(format!("no matches for wildcard '{}'", w.text));
            }
            hits.sort();
            toks.extend(hits.into_iter().map(Tok::Word));
        } else if w.have {
            toks.push(Tok::Word(w.text));
        }
        Ok(())
    }
}

fn var(chars: &mut std::iter::Peekable<std::str::Chars>, lookup: Lookup) -> Vec<String> {
    if chars.next_if_eq(&'?').is_some() {
        return vec![LAST_STATUS.load(std::sync::atomic::Ordering::Relaxed).to_string()];
    }
    let braced = chars.next_if_eq(&'{').is_some();
    let mut name = String::new();
    while let Some(c) = chars.next_if(|c| is_ident(*c)) {
        name.push(c);
    }
    if braced {
        chars.next_if_eq(&'}');
    }
    if name.is_empty() {
        return vec!["$".into()];
    }
    lookup(&name).unwrap_or_default()
}

/// fish-like word lexing: quotes, `$VAR`, `$(...)`, `~`, `*` globs, redirections. No word splitting;
/// a bare `$list` or unquoted `$(...)` expands to one word per element/line.
pub fn shell_words(s: &str, lookup: Lookup) -> Result<Vec<Tok>, String> {
    shell_words_with(s, lookup, &mut |_| String::new())
}

pub fn shell_words_with(s: &str, lookup: Lookup, capture: Capture) -> Result<Vec<Tok>, String> {
    let mut toks = vec![];
    let mut w = Word::default();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' => w.finish(&mut toks)?,
            '\\' => match chars.next() {
                Some('\n') | None => {}
                Some(e) => w.lit(&e.to_string()),
            },
            '\'' => {
                w.quoted = true;
                w.lit("");
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(e) => w.lit(&e.to_string()),
                        None => return Err("unterminated quote".into()),
                    }
                }
            }
            '"' => {
                w.quoted = true;
                w.lit("");
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(e @ ('"' | '\\' | '$')) => w.lit(&e.to_string()),
                            Some('\n') => {}
                            Some(e) => w.lit(&format!("\\{e}")),
                            None => return Err("unterminated quote".into()),
                        },
                        Some('$') if chars.peek() == Some(&'(') => {
                            chars.next();
                            let cmd = read_subst(&mut chars)?;
                            let out = capture(&cmd);
                            w.lit(out.trim_end_matches('\n'));
                        }
                        Some('$') => w.lit(&var(&mut chars, lookup).join(" ")),
                        Some(e) => w.lit(&e.to_string()),
                        None => return Err("unterminated quote".into()),
                    }
                }
            }
            '$' if chars.peek() == Some(&'(') => {
                chars.next();
                let cmd = read_subst(&mut chars)?;
                let out = capture(&cmd);
                let lines: Vec<&str> = out.trim_end_matches('\n').split('\n').filter(|l| !l.is_empty()).collect();
                if !w.have && chars.peek().is_none_or(|c| c.is_whitespace()) {
                    toks.extend(lines.into_iter().map(|l| Tok::Word(l.to_owned())));
                } else {
                    w.lit(&lines.join(" "));
                }
            }
            '$' => {
                let vals = var(&mut chars, lookup);
                if !w.have && vals.len() != 1 && chars.peek().is_none_or(|c| c.is_whitespace()) {
                    toks.extend(vals.into_iter().map(Tok::Word));
                } else {
                    w.lit(&vals.join(" "));
                }
            }
            '~' if !w.have && matches!(chars.peek(), None | Some('/' | ' ')) => w.lit(&std::env::var("HOME").unwrap_or_default()),
            '*' => {
                (w.have, w.glob) = (true, true);
                w.text.push('*');
                w.pat.push('*');
            }
            '&' if chars.peek() == Some(&'>') => {
                chars.next();
                w.finish(&mut toks)?;
                toks.push(Tok::Both(chars.next_if_eq(&'>').is_some()));
            }
            '<' => {
                w.finish(&mut toks)?;
                toks.push(Tok::In);
            }
            '>' => {
                let fd = if !w.glob && !w.quoted && (w.text == "1" || w.text == "2") {
                    let fd = w.text.parse().unwrap_or(1);
                    w = Word::default();
                    fd
                } else {
                    w.finish(&mut toks)?;
                    1
                };
                if chars.next_if_eq(&'&').is_some() {
                    let to = chars.next().and_then(|c| c.to_digit(10)).ok_or("expected a file descriptor after >&")?;
                    toks.push(Tok::Dup { fd, to: to as i32 });
                } else {
                    toks.push(Tok::Out { fd, append: chars.next_if_eq(&'>').is_some() });
                }
            }
            c => w.lit(&c.to_string()),
        }
    }
    w.finish(&mut toks)?;
    Ok(toks)
}

/// Split trailing `> file`, `>> file`, `2> file` or `&> file` off Ruby code. `x > y` stays a comparison
/// when `y` is a local or a number.
fn ruby_redirect<'a>(code: &'a str, names: &Names) -> Result<(&'a str, Vec<Redir>), String> {
    let b = code.as_bytes();
    let mut found = None;
    let mut skip = false;
    for i in top_level(code) {
        if std::mem::take(&mut skip) || b[i] != b'>' {
            continue;
        }
        let prev = if i > 0 { b[i - 1] } else { b' ' };
        let append = b.get(i + 1) == Some(&b'>');
        let after = b.get(i + 1 + usize::from(append)).copied().unwrap_or(b' ');
        if !matches!(prev, b'=' | b'-' | b'<' | b'>') && after != b'=' {
            found = Some((i, append));
        }
        skip = append;
    }
    let Some((at, append)) = found else { return Ok((code, vec![])) };
    let target = code[at + 1 + usize::from(append)..].trim();
    let is_operand = target.is_empty()
        || target.starts_with(|c: char| c.is_ascii_digit() || "([{:".contains(c))
        || names.locals.contains(target)
        || target.contains(char::is_whitespace) && !target.starts_with(['"', '\'']);
    if is_operand {
        return Ok((code, vec![]));
    }
    let toks = shell_words(target, &env_lookup)?;
    let [Tok::Word(path)] = toks.as_slice() else { return Ok((code, vec![])) };
    let path = path.clone();
    let prefixed = |c: u8| at >= 1 && b[at - 1] == c && (at == 1 || b[at - 2].is_ascii_whitespace());
    Ok(if prefixed(b'2') {
        (code[..at - 1].trim_end(), vec![Redir::Out { fd: 2, path, append }])
    } else if prefixed(b'&') {
        (code[..at - 1].trim_end(), vec![Redir::Out { fd: 1, path, append }, Redir::Dup { fd: 2, to: 1 }])
    } else {
        (code[..at].trim_end(), vec![Redir::Out { fd: 1, path, append }])
    })
}

/// Words and redirections from a command piece.
fn command_words(text: &str, lookup: Lookup, capture: Capture) -> Result<(Vec<String>, Vec<Redir>), String> {
    let mut words = vec![];
    let mut redirs = vec![];
    let mut toks = shell_words_with(text, lookup, capture)?.into_iter();
    let path = |toks: &mut std::vec::IntoIter<Tok>, op: &str| match toks.next() {
        Some(Tok::Word(p)) => Ok(p),
        _ => Err(format!("expected a file name after {op}")),
    };
    while let Some(t) = toks.next() {
        match t {
            Tok::Word(w) => words.push(w),
            Tok::Out { fd, append } => redirs.push(Redir::Out { fd, path: path(&mut toks, ">")?, append }),
            Tok::Both(append) => {
                redirs.push(Redir::Out { fd: 1, path: path(&mut toks, "&>")?, append });
                redirs.push(Redir::Dup { fd: 2, to: 1 });
            }
            Tok::In => redirs.push(Redir::In(path(&mut toks, "<")?)),
            Tok::Dup { fd, to } => redirs.push(Redir::Dup { fd, to }),
        }
    }
    Ok((words, redirs))
}

/// `| map { ... }`, `| sum`: a call that only makes sense on piped input, unlike the operand in `a | b`.
fn is_method_stage(text: &str, names: &Names) -> bool {
    let t = text.trim();
    let name = &t[..t.find(|c| !is_ident(c)).unwrap_or(t.len())];
    name.starts_with(|c: char| c.is_lowercase() || c == '_')
        && (name == "then" || !KEYWORDS.contains(&name))
        && !KERNEL.contains(&name)
        && !names.locals.contains(name)
        && !names.funcs.contains(name)
}

pub fn classify_pieces(line: &str, names: &Names) -> Vec<(Range<usize>, Kind)> {
    let mut out: Vec<(Range<usize>, Kind)> = vec![];
    let mut pieces = split_pipes(line).into_iter();
    while let Some(mut r) = pieces.next() {
        let kind = classify(&line[r.clone()], names, out.is_empty());
        // `each do |l| ... end`: a `|` inside unfinished Ruby isn't a pipe.
        while kind == Kind::Ruby
            && ruby::syntax_error(&line[r.clone()]).is_some()
            && let Some(next) = pieces.next()
        {
            r.end = next.end;
        }
        out.push((r, kind));
    }
    if out.iter().all(|(_, k)| *k == Kind::Ruby) {
        // All Ruby: `|` is Ruby's own operator unless a method stage follows. In `def f(a, b) = a | b`, b is a parameter.
        let has_def = line.split_whitespace().any(|w| w == "def");
        out.dedup_by(|(r, _), (prev, _)| {
            let operand = has_def || !is_method_stage(&line[r.clone()], names);
            if operand {
                prev.end = r.end;
            }
            operand
        });
    }
    out
}

pub fn parse_pipeline(line: &str, names: &Names, lookup: Lookup) -> Result<Pipeline, String> {
    parse_pipeline_with(line, names, lookup, &mut |_| String::new())
}

pub fn parse_pipeline_with(line: &str, names: &Names, lookup: Lookup, capture: Capture) -> Result<Pipeline, String> {
    let pieces = classify_pieces(line, names);
    let n = pieces.len();
    let mut stages = vec![];
    for (i, (range, kind)) in pieces.into_iter().enumerate() {
        let text = line[range].trim();
        if text.is_empty() {
            return Err("empty pipeline stage".into());
        }
        stages.push(match kind {
            Kind::Ruby => {
                let (code, r) = if i + 1 == n { ruby_redirect(text, names)? } else { (text, vec![]) };
                (Stage::Ruby(code.to_owned()), r)
            }
            Kind::Cmd | Kind::Func | Kind::Unknown => {
                let (mut words, redirs) = command_words(text, lookup, capture)?;
                if words.is_empty() {
                    return Err("missing command".into());
                }
                let head = words.remove(0);
                let stage = match kind {
                    Kind::Func => Stage::Func(head, words),
                    Kind::Unknown => Stage::Unknown(head),
                    _ => Stage::Cmd(std::iter::once(head).chain(words).collect()),
                };
                (stage, redirs)
            }
        });
    }
    Ok(Pipeline { stages })
}

/// Split a statement into its `&&`/`||` parts and a trailing `&`. All-Ruby text (`a && b`) stays one part.
pub fn and_or<'a>(stmt: &'a str, names: &Names) -> AndOr<'a> {
    let mut text = stmt.trim();
    let b = text.as_bytes();
    let n = b.len();
    let background = n >= 2 && b[n - 1] == b'&' && b[n - 2] != b'&' && top_level(text).last() == Some(&(n - 1));
    if background {
        text = text[..n - 1].trim_end();
    }
    let b = text.as_bytes();
    let mut cuts = vec![];
    let mut ops = vec![None];
    let mut last_cut_end = None;
    for i in top_level(text) {
        let doubled = matches!(b[i], b'&' | b'|') && b.get(i + 1) == Some(&b[i]) && b.get(i + 2) != Some(&b[i]);
        if doubled && last_cut_end != Some(i) && (i == 0 || b[i - 1] != b[i]) {
            cuts.push((i, 2));
            ops.push(Some(if b[i] == b'&' { Op::And } else { Op::Or }));
            last_cut_end = Some(i + 1);
        }
    }
    let pieces = split_cuts(text, &cuts);
    let kinds: Vec<Kind> = pieces.iter().map(|r| classify(&text[r.clone()], names, true)).collect();
    let all_ruby = kinds.iter().all(|k| *k == Kind::Ruby);
    let broken_ruby = pieces.iter().zip(&kinds).any(|(r, k)| *k == Kind::Ruby && ruby::syntax_error(&text[r.clone()]).is_some());
    let parts = if pieces.len() > 1 && (all_ruby || broken_ruby) {
        vec![(None, text)]
    } else {
        ops.into_iter().zip(pieces).map(|(op, r)| (op, text[r].trim())).collect()
    };
    AndOr { parts, background }
}

/// End of a Ruby string literal starting at `i` (a quote), skipping `#{...}` with nested strings.
fn skip_ruby_string(b: &[u8], mut i: usize) -> usize {
    let q = b[i];
    i += 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            c if c == q => return i + 1,
            b'#' if q != b'\'' && b.get(i + 1) == Some(&b'{') => {
                i += 2;
                let mut depth = 1;
                while i < b.len() && depth > 0 {
                    match b[i] {
                        b'{' => depth += 1,
                        b'}' => depth -= 1,
                        b'"' | b'\'' | b'`' => {
                            i = skip_ruby_string(b, i);
                            continue;
                        }
                        _ => {}
                    }
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    b.len()
}

/// Where a command line starting at `i` ends: `;`, newline, a comment, or a closing bracket it didn't open.
fn command_end(b: &[u8], mut i: usize) -> usize {
    let mut depth = 0;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 1,
            b'\'' => i = b[i + 1..].iter().position(|&c| c == b'\'').map_or(b.len(), |p| i + 1 + p),
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
            }
            b'$' if b.get(i + 1) == Some(&b'{') => i = b[i..].iter().position(|&c| c == b'}').map_or(b.len(), |p| i + p),
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' if depth == 0 => return i,
            b')' | b']' | b'}' => depth -= 1,
            b';' | b'\n' if depth == 0 => return i,
            b'#' if i > 0 && b[i - 1].is_ascii_whitespace() => return i,
            _ => {}
        }
        i += 1;
    }
    b.len()
}

/// `echo hi if ok` → (`echo hi`, `if ok`): Ruby modifiers stay Ruby.
fn split_modifier(seg: &str) -> (&str, &str) {
    let b = seg.as_bytes();
    let (mut i, mut start, mut quote) = (0, None, None);
    while i <= b.len() {
        match (quote, b.get(i).copied()) {
            (Some(q), Some(c)) if c == q => quote = None,
            (Some(_), _) => {}
            (None, Some(c @ (b'\'' | b'"'))) => {
                quote = Some(c);
                start.get_or_insert(i);
            }
            (None, Some(b'\\')) => {
                start.get_or_insert(i);
                i += 1;
            }
            (None, Some(c)) if !c.is_ascii_whitespace() => drop(start.get_or_insert(i)),
            (None, _) => {
                if let Some(st) = start.take()
                    && st > 0 && matches!(&seg[st..i], "if" | "unless" | "while" | "until") {
                        return (&seg[..st], &seg[st..]);
                    }
            }
        }
        i += 1;
    }
    (seg, "")
}

/// xonsh-style subprocess mode inside Ruby code: each statement whose first word is a command
/// (`echo $f` in `for f in ARGV ... end`) becomes `__rush_sh('echo $f') {}`. The empty block
/// hands CRuby the caller's binding, so `$f` works there too. The first statement is Ruby already.
pub fn embed_commands<'a>(src: &'a str, names: &Names) -> std::borrow::Cow<'a, str> {
    let b = src.as_bytes();
    let mut out = String::new();
    let (mut copied, mut i) = (0, 0);
    let (mut at_start, mut first, mut block_params) = (true, true, false);
    let mut stack = vec![];
    while i < b.len() {
        if at_start {
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            if block_params && b.get(i) == Some(&b'|') {
                i += 1 + b[i + 1..].iter().position(|&c| c == b'|').map_or(b.len() - i - 1, |p| p + 1);
                continue;
            }
            at_start = false;
            let end = command_end(b, i);
            let seg = &src[i..end];
            let head = seg.split_whitespace().next().unwrap_or("");
            let wrap = !first && head != "exit" && matches!(classify(seg, names, true), Kind::Cmd | Kind::Func);
            first = false;
            if wrap {
                let (cmd, modifier) = split_modifier(seg);
                let gap = &cmd[cmd.trim_end().len()..];
                out.push_str(&src[copied..i]);
                out.push_str(&format!("__rush_sh({}) {{}}{gap}{modifier}", ruby::str_literal(cmd.trim_end())));
                (copied, i) = (end, end);
                continue;
            }
        }
        match b[i] {
            b'\'' | b'"' | b'`' => i = skip_ruby_string(b, i),
            b'#' => i = b[i..].iter().position(|&c| c == b'\n').map_or(b.len(), |p| i + p),
            b'%' if b.get(i + 1).is_some_and(|c| b"wWiIqQ".contains(c)) => {
                let open = b.get(i + 2).copied().unwrap_or(b' ');
                let close = match open {
                    b'(' => b')',
                    b'[' => b']',
                    b'{' => b'}',
                    b'<' => b'>',
                    c => c,
                };
                i = b[i + 3.min(b.len() - i)..].iter().position(|&c| c == close).map_or(b.len(), |p| i + 4 + p);
            }
            c @ b'{' => {
                stack.push(c);
                (at_start, block_params) = (true, true);
                i += 1;
            }
            c @ (b'(' | b'[') => {
                stack.push(c);
                i += 1;
            }
            b'}' | b')' | b']' => {
                stack.pop();
                i += 1;
            }
            b';' | b'\n' if matches!(stack.last(), None | Some(b'{')) => {
                (at_start, block_params) = (true, false);
                i += 1;
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let st = i;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || matches!(b[i], b'_' | b'?' | b'!')) {
                    i += 1;
                }
                let after_dot = st > 0 && matches!(b[st - 1], b'.' | b':');
                let word = &src[st..i];
                if !after_dot && matches!(word, "do" | "then" | "else" | "begin" | "ensure") {
                    (at_start, block_params) = (true, word == "do");
                }
            }
            _ => i += 1,
        }
    }
    if copied == 0 {
        return std::borrow::Cow::Borrowed(src);
    }
    out.push_str(&src[copied..]);
    std::borrow::Cow::Owned(out)
}

/// One statement still needs more input: a trailing `\`, `|`, `&&`/`||`, or Ruby that isn't closed yet.
fn stmt_incomplete(text: &str, names: &Names) -> bool {
    if let Some(job) = text.strip_suffix('&').filter(|t| !t.ends_with('&')) {
        return stmt_incomplete(job.trim_end(), names); // `cmd &` runs in the background
    }
    text.ends_with('\\')
        || text.ends_with('|')
        || text.ends_with("&&")
        || and_or(text, names).parts.iter().any(|&(_, part)| {
            classify_pieces(part, names).iter().any(|(r, k)| *k == Kind::Ruby && ruby::needs_more(&part[r.clone()]))
        })
}

/// Take the first complete statement from `text`, returning `(stmt, rest)`.
pub fn next_statement<'a>(text: &'a str, names: &Names) -> Option<(&'a str, &'a str)> {
    if text.is_empty() {
        return None;
    }
    let b = text.as_bytes();
    for end in top_level(text).into_iter().filter(|&i| matches!(b[i], b';' | b'\n')) {
        if !stmt_incomplete(text[..end].trim(), names) {
            return Some((&text[..end], &text[end + 1..]));
        }
    }
    Some((text, ""))
}

/// Split on top-level `;` and newlines, but never inside an open Ruby construct (`def f; 1; end` stays whole).
pub fn statements<'a>(text: &'a str, names: &Names) -> Vec<&'a str> {
    let mut out = vec![];
    let mut rest = text;
    while let Some((stmt, tail)) = next_statement(rest, names) {
        out.push(stmt);
        rest = tail;
    }
    out
}

/// The editor should keep reading lines.
pub fn incomplete(text: &str, names: &Names) -> bool {
    statements(text, names).last().is_some_and(|s| stmt_incomplete(s.trim(), names))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(line: &str, names: &Names) -> Vec<Kind> {
        classify_pieces(line, names).into_iter().map(|(_, k)| k).collect()
    }

    fn parse(line: &str, names: &Names) -> Pipeline {
        parse_pipeline(line, names, &env_lookup).unwrap()
    }

    fn out(fd: i32, path: &str, append: bool) -> Redir {
        Redir::Out { fd, path: path.into(), append }
    }

    #[test]
    fn classifies_like_xonsh() {
        let mut names = Names::default();
        names.locals.insert("x".into());
        names.funcs.insert("deploy".into());
        assert_eq!(kinds("ls -la", &names), [Kind::Cmd]);
        assert_eq!(kinds("x + 1", &names), [Kind::Ruby]);
        assert_eq!(kinds("y = 1", &names), [Kind::Ruby]);
        assert_eq!(kinds("test = 1", &names), [Kind::Ruby]);
        assert_eq!(kinds("ls *", &names), [Kind::Cmd]);
        assert_eq!(kinds("$FOO = \"bar\"", &names), [Kind::Ruby]);
        assert_eq!(kinds("puts 'hi'", &names), [Kind::Ruby]);
        assert_eq!(kinds("[1].map { |v| v | 1 }", &names), [Kind::Ruby]);
        assert_eq!(kinds("ls | select { it.end_with?(\".rs\") } | wc -l", &names), [Kind::Cmd, Kind::Ruby, Kind::Cmd]);
        assert_eq!(kinds("[1].each do |v| puts v end", &names), [Kind::Ruby]);
        assert_eq!(kinds("x | x", &names), [Kind::Ruby]);
        assert_eq!(kinds("deploy prod --force", &names), [Kind::Func]);
        assert_eq!(kinds("deploy(\"prod\")", &names), [Kind::Ruby]);
        assert_eq!(kinds("deploy x", &names), [Kind::Ruby]);
        assert_eq!(kinds("nosuchcmd -v", &names), [Kind::Unknown]);
        assert_eq!(kinds("./build.sh", &names), [Kind::Cmd]);
        assert_eq!(kinds("Dir[\"/etc/*\"].each { p it }", &names), [Kind::Ruby]);
        assert_eq!(kinds("src/build.sh --x", &names), [Kind::Cmd]);
        assert_eq!(kinds(".map { it }", &names), [Kind::Ruby]);
        assert_eq!(kinds("end", &names), [Kind::Ruby]);
    }

    #[test]
    fn pipes_or_bitwise_or() {
        use Kind::{Cmd, Ruby};
        let mut names = Names::default();
        names.locals.insert("x".into());
        for piped in ["printf \"a\\n\" | each_slice(1) { p it }", "x | x | map { it }", "puts 1 | then { it }", "[1].each do |v| puts v end | tally"] {
            assert_eq!(kinds(piped, &names), [Ruby, Ruby], "{piped}");
        }
        for whole in ["p [1] | [2]", "File::RDWR | File::CREAT", "def f(a, b) = a | b", "[1].each do |v| puts v | 2 end", "x | nil"] {
            assert_eq!(kinds(whole, &names), [Ruby], "{whole}");
        }
        for after_cmd in ["ls | then { it.first }", "ls | then(&:first)", "ls | each do |l| puts l end"] {
            assert_eq!(kinds(after_cmd, &names), [Cmd, Ruby], "{after_cmd}");
        }
        assert!(incomplete("ls | then {", &names));
        assert!(incomplete("ls | each do |l|", &names));
        assert!(!incomplete("ls | each do |l|\n  puts l | 2\nend", &names));
    }

    #[test]
    fn words_expand_like_fish() {
        unsafe { std::env::set_var("RUSH_W", "a b") };
        let w = shell_words(r#"echo $RUSH_W "q $RUSH_W" 'no $RUSH_W' x\ y >> out"#, &env_lookup).unwrap();
        assert_eq!(
            w,
            [
                Tok::Word("echo".into()),
                Tok::Word("a b".into()),
                Tok::Word("q a b".into()),
                Tok::Word("no $RUSH_W".into()),
                Tok::Word("x y".into()),
                Tok::Out { fd: 1, append: true },
                Tok::Word("out".into())
            ]
        );
        assert_eq!(shell_words(r#""""#, &env_lookup).unwrap(), [Tok::Word(String::new())]);
        let list = |n: &str| (n == "fs").then(|| vec!["a".to_owned(), "b c".to_owned()]);
        let words: Vec<_> = shell_words(r#"echo $fs "$fs" x$fs $nope"#, &list)
            .unwrap()
            .into_iter()
            .map(|t| match t {
                Tok::Word(w) => w,
                t => panic!("{t:?}"),
            })
            .collect();
        assert_eq!(words, ["echo", "a", "b c", "a b c", "xa b c"]);
    }

    #[test]
    fn redirections() {
        let names = Names::default();
        let p = parse("sort < in.txt 2> err.txt > out.txt", &names);
        assert_eq!(p.stages[0].1, [Redir::In("in.txt".into()), out(2, "err.txt", false), out(1, "out.txt", false)]);
        assert_eq!(parse("make &>> log", &names).stages[0].1, [out(1, "log", true), Redir::Dup { fd: 2, to: 1 }]);
        assert_eq!(parse("make 2>&1 | less", &names).stages[0].1, [Redir::Dup { fd: 2, to: 1 }]);
        assert_eq!(parse("echo 2 > x", &names).stages[0], (Stage::Cmd(vec!["echo".into(), "2".into()]), vec![out(1, "x", false)]));
    }

    #[test]
    fn and_or_lists() {
        let mut names = Names::default();
        names.locals.insert("x".into());
        let parts = |s| and_or(s, &names).parts;
        assert_eq!(parts("make && ./run || echo failed"), [(None, "make"), (Some(Op::And), "./run"), (Some(Op::Or), "echo failed")]);
        assert_eq!(parts("x > 1 && x < 5"), [(None, "x > 1 && x < 5")]);
        assert_eq!(parts("x > 1 && echo big"), [(None, "x > 1"), (Some(Op::And), "echo big")]);
        assert_eq!(and_or("sleep 5 &", &names), AndOr { parts: vec![(None, "sleep 5")], background: true });
        assert!(!and_or("[1].map(&:to_s)", &names).background);
    }

    #[test]
    fn stages_split_for_highlighting() {
        let line = "ls 2>&1 | grep x && [1].map { |v| v | 1 } || echo y; cat &";
        let parts: Vec<_> = split_stages(line).into_iter().map(|r| line[r].trim()).collect();
        assert_eq!(parts, ["ls 2>&1", "grep x", "[1].map { |v| v | 1 }", "echo y", "cat", ""]);
    }

    #[test]
    fn embeds_commands_in_ruby_code() {
        let mut names = Names::default();
        names.locals.insert("files".into());
        let e = |s: &str| embed_commands(s, &names).into_owned();
        assert_eq!(e("for f in files\n  echo $f\nend"), "for f in files\n  __rush_sh('echo $f') {}\nend");
        assert_eq!(e("files.each do |f|\n  ls -la $f | wc -l\nend"), "files.each do |f|\n  __rush_sh('ls -la $f | wc -l') {}\nend");
        assert_eq!(e("files.each { |f| echo \"it's $f\" }"), "files.each { |f| __rush_sh('echo \"it\\'s $f\"') {} }");
        assert_eq!(e("x = 1; mkdir out unless x > 2"), "x = 1; __rush_sh('mkdir out') {} unless x > 2");
        for same in ["x = 1\nputs x", "files.map { it.size }", "%w{ls cat}.each { p it }", "puts \"#{ls}\"", "def f; exit 1; end"] {
            assert_eq!(e(same), same);
        }
    }

    #[test]
    fn statements_split_but_keep_ruby_blocks_whole() {
        let names = Names::default();
        fn trim(v: Vec<&str>) -> Vec<&str> {
            v.into_iter().map(str::trim).collect()
        }
        assert_eq!(trim(statements("cd /tmp; pwd", &names)), ["cd /tmp", "pwd"]);
        assert_eq!(trim(statements("def f; 1; end; f\necho 'a;b'", &names)), ["def f; 1; end", "f", "echo 'a;b'"]);
        assert_eq!(trim(statements("echo a # don't; split\necho b", &names)), ["echo a # don't; split", "echo b"]);
        assert_eq!(trim(statements("make &&\n  echo ok", &names)), ["make &&\n  echo ok"]);
        assert_eq!(trim(statements("sleep 0.3 &\njobs", &names)), ["sleep 0.3 &", "jobs"]);
        assert_eq!(trim(statements("true && echo and; echo two", &names)), ["true && echo and", "echo two"]);
        assert!(incomplete("echo hi; def f", &names));
        assert!(!incomplete("echo hi; def f; end", &names));
    }

    #[test]
    fn ruby_redirects() {
        let mut names = Names::default();
        names.locals.insert("y".into());
        assert_eq!(parse("puts 'hi' > out.txt", &names).stages[0], (Stage::Ruby("puts 'hi'".into()), vec![out(1, "out.txt", false)]));
        for cmp in ["1 > 0", "x > y", "a >= b", "h => e", "x >> 2"] {
            assert!(parse(cmp, &names).stages[0].1.is_empty(), "{cmp}");
        }
        assert_eq!(parse("[1] >> log.txt", &names).stages[0].1, [out(1, "log.txt", true)]);
        assert_eq!(parse("warn 'x' 2> e.txt", &names).stages[0], (Stage::Ruby("warn 'x'".into()), vec![out(2, "e.txt", false)]));
    }

    #[test]
    fn command_substitution_aliases_and_env_prefix() {
        let mut names = Names::default();
        names.aliases.insert("...".into());
        names.aliases.insert("l.".into());
        assert_eq!(kinds("... ", &names), [Kind::Cmd]);
        assert_eq!(kinds("l.", &names), [Kind::Cmd]);
        assert_eq!(kinds("NVIM_APPNAME=nvim-lazyvim nvim foo", &names), [Kind::Cmd]);
        assert_eq!(kinds("x = 1", &names), [Kind::Ruby]);
        let mut captured = vec![];
        let words = shell_words_with(r#"la -d $(eza -a | grep -e "^[.]") "hi $(echo ok)""#, &env_lookup, &mut |cmd| {
            captured.push(cmd.to_owned());
            if cmd.starts_with("eza") { ".a\n.b\n".into() } else { "ok\n".into() }
        })
        .unwrap();
        assert_eq!(captured, ["eza -a | grep -e \"^[.]\"", "echo ok"]);
        assert_eq!(
            words,
            [
                Tok::Word("la".into()),
                Tok::Word("-d".into()),
                Tok::Word(".a".into()),
                Tok::Word(".b".into()),
                Tok::Word("hi ok".into()),
            ]
        );
    }
}
