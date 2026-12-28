//! rush's own Ruby: prism parses, this module evaluates a core subset.
//! Anything outside the subset reruns in CRuby (see `Interp::cruby`).

use ruby_prism::{BlockNode, DefNode, Node, Visit};
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::cell::Cell;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::rc::Rc;

#[derive(Clone)]
pub enum Value {
    Nil,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Rc<str>),
    Sym(Rc<str>),
    Array(Rc<RefCell<Vec<Value>>>),
    Proc(Rc<Proc>),
    /// Piped-in lines, read on demand so `yes | first(3)` ends.
    Stream(Rc<Stream>),
    /// A local whose value only exists in the CRuby process.
    Foreign,
    /// Built-in namespaces handled natively (`ENV`, `File`, `Dir`).
    Env,
    FileClass,
    DirClass,
    Main,
}

#[derive(Clone, Copy)]
enum StreamOp {
    Map,
    Select,
    Reject,
    FilterMap,
    TakeWhile,
}

pub struct Stream {
    reader: Rc<RefCell<BufReader<File>>>,
    /// Every byte read so far, so a CRuby fallback can still see the whole input.
    seen: Rc<RefCell<Vec<u8>>>,
    ops: Vec<(StreamOp, Rc<Proc>)>,
    done: Rc<Cell<bool>>,
}

pub enum Proc {
    Block { node: BlockNode<'static>, vars: Rc<Vars>, this: Value, src: Rc<Source> },
    Sym(Rc<str>),
}

use Value::*;

fn s(v: impl Into<Rc<str>>) -> Value {
    Str(v.into())
}
fn arr(v: Vec<Value>) -> Value {
    Array(Rc::new(RefCell::new(v)))
}

#[derive(Default)]
pub struct Vars {
    map: RefCell<HashMap<String, Value>>,
    parent: Option<Rc<Vars>>,
}

impl Vars {
    fn child(parent: Rc<Vars>) -> Rc<Vars> {
        Rc::new(Vars { map: RefCell::default(), parent: Some(parent) })
    }
    fn get(&self, k: &str) -> Option<Value> {
        match self.map.borrow().get(k) {
            Some(v) => Some(v.clone()),
            None => self.parent.as_ref()?.get(k),
        }
    }
    fn has(&self, k: &str) -> bool {
        self.map.borrow().contains_key(k) || self.parent.as_ref().is_some_and(|p| p.has(k))
    }
    /// Ruby blocks write to the enclosing local if it exists, else define a new one.
    fn set(&self, k: &str, v: Value) {
        if !self.map.borrow().contains_key(k)
            && let Some(p) = &self.parent
                && p.has(k) {
                    return p.set(k, v);
                }
        self.map.borrow_mut().insert(k.to_owned(), v);
    }
    fn define(&self, k: &str, v: Value) {
        self.map.borrow_mut().insert(k.to_owned(), v);
    }
    fn all_keys(&self, out: &mut HashSet<String>) {
        out.extend(self.map.borrow().keys().cloned());
        if let Some(p) = &self.parent {
            p.all_keys(out);
        }
    }
}

pub enum Flow {
    Error(String),
    /// Valid Ruby that rush's evaluator doesn't implement; CRuby can run it.
    Unimplemented(String),
    Return(Value),
    /// Stop the stage quietly with this status: `exit`, Ctrl-C, or a closed pipe.
    Exit(i32),
}
type R<T> = Result<T, Flow>;

fn error(class: &str, msg: impl std::fmt::Display) -> Flow {
    Flow::Error(format!("{msg} ({class})"))
}
fn unimpl(what: impl Into<String>) -> Flow {
    Flow::Unimplemented(what.into())
}

struct Ctx {
    vars: Rc<Vars>,
    this: Value,
    /// Keeps the nodes being evaluated alive; blocks and defs created here clone it.
    src: Rc<Source>,
}

struct Func {
    node: Rc<DefNode<'static>>,
    native: bool,
    src: Rc<Source>,
}

/// One parsed chunk of Ruby. Nodes point into it, so anything holding a node also holds this Rc.
pub struct Source {
    // Field order is drop order: the parse result goes before the bytes and options it points into.
    result: ruby_prism::ParseResult<'static>,
    _options: Box<ruby_prism::ParseOptions>,
    _text: Box<str>,
}

impl Source {
    fn new(text: &str, locals: Vec<Vec<u8>>) -> Rc<Source> {
        let text: Box<str> = text.into();
        let options = Box::new(ruby_prism::Options::default().scope(ruby_prism::Scope::default().locals(locals)).build());
        let result = ruby_prism::parse_with_options(text.as_bytes(), &options);
        // SAFETY: `text` and `options` are heap allocations owned by the Source, never mutated,
        // and dropped after `result`; every 'static node handed out keeps an Rc<Source>.
        let result = unsafe { std::mem::transmute::<ruby_prism::ParseResult<'_>, ruby_prism::ParseResult<'static>>(result) };
        Rc::new(Source { result, _options: options, _text: text })
    }

    fn program(&self) -> Node<'static> {
        // SAFETY: see `new`; callers keep the Rc<Source> alongside the node.
        unsafe { std::mem::transmute::<Node<'_>, Node<'static>>(self.result.node()) }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Emit {
    /// Interactive top level: show `=> value.inspect`.
    Echo,
    /// Pipeline/redirect: the value becomes output lines.
    Lines,
    Quiet,
    /// The next pipeline stage is Ruby too: hand it the value itself (lazily), not text.
    Carry,
}

/// What classification needs to know about Ruby state.
#[derive(Default, Clone)]
pub struct Names {
    pub locals: HashSet<String>,
    pub funcs: HashSet<String>,
    pub aliases: HashSet<String>,
}

#[derive(Default)]
pub struct Interp {
    top: Rc<Vars>,
    funcs: HashMap<String, Func>,
    globals: HashMap<String, Value>,
    /// Where each running stage writes; `None` is rush's own stdout.
    out: Vec<Option<File>>,
    /// Locals visible to commands run from inside a Ruby block (`each { |f| echo $f }`).
    scope: Option<Rc<Vars>>,
    argv: Vec<String>,
    cruby: Option<crate::cruby::Server>,
    /// Methods defined in CRuby, with their `kind:name` parameters.
    foreign_funcs: HashMap<String, Vec<(String, String)>>,
    pub shell: crate::shell::State,
    /// A Ruby stage's value on its way to the next Ruby stage.
    carry: Option<Value>,
    /// Bumped on every observable side effect; a failed line with no effects can safely rerun in CRuby.
    effects: u64,
}

struct Parsed {
    /// The source with command lines wrapped in `__rush_sh`; CRuby fallbacks run this too.
    text: String,
    program: Node<'static>,
    src: Rc<Source>,
    supported: bool,
    global_write: bool,
    last_is_write: bool,
}

fn same_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Array(x), Array(y)) => Rc::ptr_eq(x, y),
        (Stream(x), Stream(y)) => Rc::ptr_eq(x, y),
        _ => false,
    }
}

/// A pipe that yields the bytes a stream already read, then the rest of its input.
fn replay(st: &Stream) -> std::io::Result<File> {
    let reader = st.reader.borrow();
    let mut head = std::mem::take(&mut *st.seen.borrow_mut());
    head.extend_from_slice(reader.buffer());
    let mut rest = reader.get_ref().try_clone()?;
    let done = st.done.get();
    let (r, mut w) = crate::shell::pipe()?;
    std::thread::spawn(move || {
        let _ = w.write_all(&head).and_then(|_| if done { Ok(0) } else { std::io::copy(&mut rest, &mut w) });
    });
    Ok(r)
}

/// `$HOME = ENV["HOME"]` lines for every env-style global `src` mentions, so CRuby sees the environment.
fn env_globals(src: &str) -> String {
    let mut seen = HashSet::new();
    let mut out = String::new();
    for (i, _) in src.match_indices('$') {
        let len = src[i + 1..].find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(src.len() - i - 1);
        let g = &src[i..i + 1 + len];
        if len > 0 && is_env_global(g) && seen.insert(g) {
            out.push_str(&format!("{g} = ENV[{:?}]\n", &g[1..]));
        }
    }
    out
}

/// A shell word as a Ruby literal. Single quotes, so `#{...}` in a word never runs.
pub fn str_literal(w: &str) -> String {
    format!("'{}'", w.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// Positional words that are canonical numbers (`4`, `-2`, `1.5`) arrive as numbers, like Ruby callers expect.
fn word_literal(w: &str) -> String {
    let canonical = w.parse::<i64>().is_ok_and(|i| i.to_string() == w) || w.parse::<f64>().is_ok_and(|f| f.is_finite() && f.to_string() == w);
    if canonical { w.to_owned() } else { str_literal(w) }
}

/// Ruby's English-named globals that must stay Ruby globals, not env vars.
const RUBY_GLOBALS: &[&str] = &["$LOAD_PATH", "$LOADED_FEATURES", "$PROGRAM_NAME", "$DEBUG", "$VERBOSE", "$FILENAME"];

fn is_env_global(name: &str) -> bool {
    let rest = &name[1..];
    rest.starts_with(|c: char| c.is_ascii_uppercase())
        && rest.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && !RUBY_GLOBALS.contains(&name)
}

/// `| then { ... }`: `then` is a keyword, so Ruby only accepts the method with its receiver written out.
fn explicit_then(src: &str) -> std::borrow::Cow<'_, str> {
    match src.trim_start().strip_prefix("then") {
        Some(rest) if rest.trim_start().starts_with(['{', '(']) || rest.trim_start().starts_with("do") => format!("self.then{rest}").into(),
        _ => src.into(),
    }
}

pub fn syntax_error(src: &str) -> Option<String> {
    let src = explicit_then(src);
    let result = ruby_prism::parse(src.as_bytes());
    result.errors().next().map(|e| String::from_utf8_lossy(e.message()).into_owned())
}

/// True when `src` is Ruby that only lacks its closing part (`def` without `end`, open bracket, ...).
pub fn needs_more(src: &str) -> bool {
    let src = explicit_then(src);
    let result = ruby_prism::parse(src.as_bytes());
    result.errors().any(|e| {
        let m = String::from_utf8_lossy(e.message());
        m.starts_with("unexpected end-of-input") || m.contains("meets end of file")
    })
}

struct Check {
    /// Locals that only exist in CRuby; reading one means the line must run there.
    foreign: HashSet<String>,
    supported: bool,
    global_write: bool,
    skip_defs: bool,
}

impl<'pr> Visit<'pr> for Check {
    fn visit_branch_node_enter(&mut self, n: Node<'pr>) {
        self.note(&n);
    }
    fn visit_leaf_node_enter(&mut self, n: Node<'pr>) {
        self.note(&n);
    }
    fn visit_def_node(&mut self, n: &DefNode<'pr>) {
        // A def is always registrable; its body's support is checked separately.
        if !self.skip_defs {
            ruby_prism::visit_def_node(self, n);
        }
    }
}

impl Check {
    fn note(&mut self, n: &Node) {
        use Node::*;
        let ok = matches!(
            n,
            ProgramNode { .. } | StatementsNode { .. } | IntegerNode { .. } | FloatNode { .. } | StringNode { .. }
                | InterpolatedStringNode { .. } | EmbeddedStatementsNode { .. } | SymbolNode { .. } | ArrayNode { .. }
                | NilNode { .. } | TrueNode { .. } | FalseNode { .. } | SelfNode { .. } | LocalVariableReadNode { .. }
                | LocalVariableWriteNode { .. } | LocalVariableOperatorWriteNode { .. } | ItLocalVariableReadNode { .. }
                | GlobalVariableReadNode { .. } | GlobalVariableWriteNode { .. } | IfNode { .. } | UnlessNode { .. }
                | ElseNode { .. } | WhileNode { .. } | AndNode { .. } | OrNode { .. } | ParenthesesNode { .. }
                | ReturnNode { .. } | DefNode { .. } | CallNode { .. } | ArgumentsNode { .. } | BlockNode { .. }
                | BlockParametersNode { .. } | ParametersNode { .. } | RequiredParameterNode { .. }
                | OptionalParameterNode { .. } | RestParameterNode { .. }
                | RequiredKeywordParameterNode { .. } | OptionalKeywordParameterNode { .. }
                | NumberedParametersNode { .. } | ItParametersNode { .. } | KeywordHashNode { .. } | AssocNode { .. }
                | BlockArgumentNode { .. } | ForNode { .. } | LocalVariableTargetNode { .. }
                | ConstantReadNode { .. } | XStringNode { .. } | InterpolatedXStringNode { .. }
        );
        let foreign_const = n.as_constant_read_node().is_some_and(|c| {
            !matches!(c.name().as_slice(), b"ENV" | b"File" | b"Dir")
        });
        let foreign_read = n.as_local_variable_read_node().is_some_and(|r| self.foreign.contains(&name(r.name())));
        let foreign_call = n.as_call_node().is_some_and(|c| {
            matches!(c.name().as_slice(), b"require" | b"require_relative" | b"load" | b"eval" | b"binding")
        });
        if !ok || foreign_const || foreign_call || foreign_read {
            self.supported = false;
        }
        if matches!(n, GlobalVariableWriteNode { .. }) {
            self.global_write = true;
        }
    }
}

/// Locals and defs a chunk will create, so commands inside it classify correctly before it runs.
struct ChunkNames<'a>(&'a mut Names);

impl<'pr> Visit<'pr> for ChunkNames<'_> {
    fn visit_branch_node_enter(&mut self, n: Node<'pr>) {
        let locals = match &n {
            Node::ProgramNode { .. } => n.as_program_node().map(|p| p.locals()),
            Node::BlockNode { .. } => n.as_block_node().map(|b| b.locals()),
            Node::LambdaNode { .. } => n.as_lambda_node().map(|l| l.locals()),
            Node::DefNode { .. } => {
                let d = n.as_def_node().unwrap();
                self.0.funcs.insert(name(d.name()));
                Some(d.locals())
            }
            _ => None,
        };
        if let Some(l) = locals {
            self.0.locals.extend(l.iter().map(name));
        }
    }
}

fn name(id: ruby_prism::ConstantId) -> String {
    String::from_utf8_lossy(id.as_slice()).into_owned()
}

fn truthy(v: &Value) -> bool {
    !matches!(v, Nil | Bool(false))
}

pub fn to_s(v: &Value) -> String {
    match v {
        Nil => String::new(),
        Str(x) | Sym(x) => x.to_string(),
        Main => "main".into(),
        _ => inspect(v),
    }
}

pub fn inspect(v: &Value) -> String {
    match v {
        Nil => "nil".into(),
        Bool(b) => b.to_string(),
        Int(i) => i.to_string(),
        Float(f) => format!("{f:?}"),
        Str(x) => format!("{x:?}"),
        Sym(x) => format!(":{x}"),
        Array(a) => format!("[{}]", a.borrow().iter().map(inspect).collect::<Vec<_>>().join(", ")),
        Proc(_) => "#<Proc>".into(),
        Stream(_) => "#<Enumerator::Lazy: lines>".into(),
        Foreign => "#<object in CRuby>".into(),
        Env => "ENV".into(),
        FileClass => "File".into(),
        DirClass => "Dir".into(),
        Main => "main".into(),
    }
}

fn class_name(v: &Value) -> &'static str {
    match v {
        Nil => "NilClass",
        Bool(true) => "TrueClass",
        Bool(false) => "FalseClass",
        Int(_) => "Integer",
        Float(_) => "Float",
        Str(_) => "String",
        Sym(_) => "Symbol",
        Array(_) => "Array",
        Proc(_) => "Proc",
        Stream(_) => "Enumerator::Lazy",
        Env | FileClass | DirClass => "Class",
        Foreign | Main => "Object",
    }
}

/// Only values whose `inspect` is valid Ruby can cross into CRuby.
fn is_literal(v: &Value) -> bool {
    match v {
        Array(a) => a.borrow().iter().all(is_literal),
        Proc(_) | Stream(_) | Foreign | Env | FileClass | DirClass | Main => false,
        Float(f) => f.is_finite(),
        _ => true,
    }
}

fn eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Nil, Nil) => true,
        (Bool(x), Bool(y)) => x == y,
        (Int(x), Int(y)) => x == y,
        (Float(x), Float(y)) => x == y,
        (Int(x), Float(y)) | (Float(y), Int(x)) => (*x as f64) == *y,
        (Str(x), Str(y)) | (Sym(x), Sym(y)) => x == y,
        (Array(x), Array(y)) => {
            let (x, y) = (x.borrow(), y.borrow());
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(a, b)| eq(a, b))
        }
        (Main, Main) => true,
        _ => false,
    }
}

fn cmp(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Int(x), Int(y)) => Some(x.cmp(y)),
        (Float(x), Float(y)) => x.partial_cmp(y),
        (Int(x), Float(y)) => (*x as f64).partial_cmp(y),
        (Float(x), Int(y)) => x.partial_cmp(&(*y as f64)),
        (Str(x), Str(y)) => Some(x.cmp(y)),
        _ => None,
    }
}

fn cmp_or_err(a: &Value, b: &Value) -> R<Ordering> {
    cmp(a, b).ok_or_else(|| error("ArgumentError", format!("comparison of {} with {} failed", class_name(a), class_name(b))))
}

/// The text a value contributes to a pipe: arrays are one element per line.
pub fn to_lines(v: &Value) -> Vec<u8> {
    let mut out = String::new();
    let mut push = |x: &Value| {
        let t = to_s(x);
        out.push_str(&t);
        if !t.ends_with('\n') {
            out.push('\n');
        }
    };
    match v {
        Nil => {}
        Array(a) => a.borrow().iter().for_each(&mut push),
        _ => push(v),
    }
    out.into_bytes()
}

fn int_of(i: ruby_prism::Integer) -> R<i64> {
    let (neg, digits) = i.to_u32_digits();
    if digits.len() > 2 {
        return Err(unimpl("Integer literal larger than 64 bits"));
    }
    let mag = digits.iter().rev().fold(0u64, |acc, d| (acc << 32) | u64::from(*d));
    let v = i64::try_from(mag).map_err(|_| unimpl("Integer literal larger than 64 bits"))?;
    Ok(if neg { -v } else { v })
}

fn floor_div(a: i64, b: i64) -> R<(i64, i64)> {
    if b == 0 {
        return Err(error("ZeroDivisionError", "divided by 0"));
    }
    let q = a.checked_div(b).ok_or_else(|| unimpl("Integer overflow (bignums)"))?;
    let q = if a % b != 0 && ((a < 0) != (b < 0)) { q - 1 } else { q };
    Ok((q, a - b * q))
}

fn arg<'a>(args: &'a [Value], i: usize, method: &str) -> R<&'a Value> {
    args.get(i).ok_or_else(|| error("ArgumentError", format!("wrong number of arguments for {method}")))
}
fn int_arg(args: &[Value], i: usize, method: &str) -> R<i64> {
    match arg(args, i, method)? {
        Int(n) => Ok(*n),
        v => Err(error("TypeError", format!("no implicit conversion of {} into Integer", class_name(v)))),
    }
}
fn str_arg(args: &[Value], i: usize, method: &str) -> R<Rc<str>> {
    match arg(args, i, method)? {
        Str(x) => Ok(x.clone()),
        v => Err(error("TypeError", format!("no implicit conversion of {} into String", class_name(v)))),
    }
}

fn leading_number(t: &str, float: bool) -> &str {
    let t = t.trim_start();
    let mut end = 0;
    let mut seen_dot = false;
    for (i, c) in t.char_indices() {
        let ok = c.is_ascii_digit() || (i == 0 && (c == '-' || c == '+')) || (float && c == '.' && !seen_dot);
        if !ok {
            break;
        }
        seen_dot |= c == '.';
        end = i + c.len_utf8();
    }
    &t[..end]
}

fn index(len: usize, i: i64) -> Option<usize> {
    let i = if i < 0 { len as i64 + i } else { i };
    (0..len as i64).contains(&i).then_some(i as usize)
}


impl Interp {
    pub fn set_argv(&mut self, argv: &[String]) {
        self.argv = argv.to_vec();
    }

    pub fn names(&self) -> Names {
        let mut locals = HashSet::new();
        self.scope.as_ref().unwrap_or(&self.top).all_keys(&mut locals);
        let aliases = self.shell.shared.lock().unwrap().aliases.keys().cloned().collect();
        Names { locals, funcs: self.funcs.keys().chain(self.foreign_funcs.keys()).cloned().collect(), aliases }
    }

    fn emit(&mut self, bytes: &[u8]) -> R<()> {
        self.effects += 1;
        let r = match self.out.last_mut() {
            Some(Some(f)) => f.write_all(bytes),
            _ => {
                let mut out = std::io::stdout().lock();
                out.write_all(bytes).and_then(|_| out.flush())
            }
        };
        match r {
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Err(Flow::Exit(141)),
            Err(e) => Err(error("IOError", e)),
            Ok(()) => Ok(()),
        }
    }

    /// `$name` in a command word: the Ruby local in scope, one word per Array element.
    pub fn var_words(&self, name: &str) -> Option<Vec<String>> {
        let v = self.scope.as_ref().unwrap_or(&self.top).get(name)?;
        Some(match v {
            Array(a) => a.borrow().iter().map(to_s).collect(),
            Nil => vec![],
            v => vec![to_s(&v)],
        })
    }

    /// Snapshot of visible Ruby locals for command substitution (avoids borrowing `self` during `capture`).
    pub fn var_snapshot(&self) -> HashMap<String, Vec<String>> {
        let scope = self.scope.as_ref().unwrap_or(&self.top);
        let mut keys = HashSet::new();
        scope.all_keys(&mut keys);
        let mut out = HashMap::with_capacity(keys.len());
        for k in keys {
            if let Some(words) = self.var_words(&k) {
                out.insert(k, words);
            }
        }
        out
    }

    pub fn carry_clear(&mut self) {
        self.carry = None;
    }

    /// True while a Ruby stage runs, i.e. for command lines inside Ruby code.
    pub fn nested(&self) -> bool {
        !self.out.is_empty()
    }

    /// A command line from inside Ruby code; `$x` sees the block's locals.
    fn run_embedded(&mut self, line: &str, scope: Rc<Vars>) -> i32 {
        let saved = self.scope.replace(scope);
        self.run_line(line);
        self.scope = saved;
        self.shell.status
    }

    /// Run a command line and capture its stdout (used for `$(...)` and Ruby backticks).
    pub fn capture(&mut self, line: &str, scope: Option<Rc<Vars>>) -> String {
        let Ok(mut buf) = crate::shell::memfd() else { return String::new() };
        let Ok(writer) = buf.try_clone() else { return String::new() };
        let saved_scope = scope.and_then(|sc| self.scope.replace(sc));
        let saved_interactive = std::mem::replace(&mut self.shell.interactive, false);
        self.out.push(Some(writer));
        self.run_line(line);
        self.out.pop();
        self.shell.interactive = saved_interactive;
        if saved_scope.is_some() {
            self.scope = saved_scope;
        }
        let mut text = String::new();
        let _ = std::io::Seek::rewind(&mut buf);
        let _ = std::io::Read::read_to_string(&mut buf, &mut text);
        text
    }

    /// A handle on the current stage's output, for commands run from inside it.
    pub fn current_out(&self) -> Option<File> {
        self.out.last()?.as_ref()?.try_clone().ok()
    }

    /// The stage wrote to its buffer, so the next Ruby stage must read that text instead of a carried value.
    fn printed(&self) -> bool {
        self.out.last().and_then(Option::as_ref).is_some_and(|mut f| std::io::Seek::stream_position(&mut f).is_ok_and(|n| n > 0))
    }

    fn check_interrupt() -> R<()> {
        if crate::shell::interrupted() { Err(Flow::Exit(130)) } else { Ok(()) }
    }

    fn foreign_locals(&self) -> HashSet<String> {
        self.top.map.borrow().iter().filter(|(_, v)| matches!(v, Foreign)).map(|(k, _)| k.clone()).collect()
    }

    fn parse(&self, src: &str) -> Result<Parsed, String> {
        let src = &*explicit_then(src);
        let mut names = self.names();
        let scope: Vec<Vec<u8>> = names.locals.iter().map(|k| k.as_bytes().to_vec()).collect();
        ChunkNames(&mut names).visit(&ruby_prism::parse(src.as_bytes()).node());
        let text = crate::syntax::embed_commands(src, &names).into_owned();
        let source = Source::new(&text, scope);
        if let Some(e) = source.result.errors().next() {
            return Err(String::from_utf8_lossy(e.message()).into_owned());
        }
        let program = source.program();
        let mut check = Check { foreign: self.foreign_locals(), supported: true, global_write: false, skip_defs: true };
        check.visit(&program);
        let last_is_write = program.as_program_node().and_then(|p| p.statements().body().iter().last()).is_some_and(|n| {
            matches!(
                n,
                Node::LocalVariableWriteNode { .. } | Node::LocalVariableOperatorWriteNode { .. }
                    | Node::GlobalVariableWriteNode { .. } | Node::DefNode { .. }
            )
        });
        Ok(Parsed { text, program, src: source, supported: check.supported, global_write: check.global_write, last_is_write })
    }

    /// Run one Ruby stage. Piped-in `input` becomes `self`, a lazy stream of lines.
    /// `out: None` writes wherever the enclosing stage writes (rush's stdout at top level).
    pub fn run(&mut self, src: &str, input: Option<File>, out: Option<File>, emit: Emit) -> i32 {
        let parsed = match self.parse(src) {
            Ok(p) => p,
            Err(msg) => {
                eprintln!("rush: syntax error: {msg}");
                return 2;
            }
        };
        let emit = if emit == Emit::Echo && parsed.last_is_write { Emit::Quiet } else { emit };
        let out = out.or_else(|| self.current_out());
        self.out.push(out);
        let status = self.run_parsed(parsed, input, emit);
        self.out.pop();
        status
    }

    fn run_parsed(&mut self, parsed: Parsed, input: Option<File>, emit: Emit) -> i32 {
        let src = parsed.text.clone();
        let src = src.as_str();
        let carried = self.carry.take().map(|v| self.line_stream(v));
        if !parsed.supported {
            return self.cruby_with(src, carried, input, emit);
        }
        let this = match (&carried, input.as_ref().map(File::try_clone)) {
            (Some(v), _) => v.clone(),
            (None, Some(Ok(f))) => Stream(Rc::new(Stream { reader: Rc::new(RefCell::new(BufReader::new(f))), seen: Rc::default(), ops: vec![], done: Rc::default() })),
            _ => Main,
        };
        let before = self.effects;
        let piped = match &this {
            Stream(st) if carried.is_none() => Some(st.clone()),
            _ => None,
        };
        let cx = Ctx { vars: self.scope.clone().unwrap_or_else(|| self.top.clone()), this, src: parsed.src.clone() };
        let result = match self.eval(&parsed.program, &cx) {
            Err(Flow::Return(v)) => Ok(v),
            r => r,
        };
        let result = result.and_then(|v| {
            let status = if matches!(v, Bool(false)) { 1 } else { 0 }; // `x > 3 && echo big`
            match emit {
                Emit::Echo if !matches!(v, Nil) => {
                    let v = self.force(v)?;
                    self.emit(format!("=> {}\n", inspect(&v)).as_bytes())?;
                }
                Emit::Carry if !self.printed() => self.carry = Some(v),
                Emit::Lines | Emit::Carry if same_value(&v, &cx.this) => {} // `| each { ... }` returns its input
                Emit::Lines | Emit::Carry => self.emit_lines(v)?,
                _ => {}
            }
            Ok(status)
        });
        match result {
            Ok(status) => status,
            Err(Flow::Unimplemented(_)) if self.effects == before && !parsed.global_write => {
                let input = match piped {
                    Some(st) => match replay(&st) {
                        Ok(f) => Some(f),
                        Err(e) => {
                            eprintln!("rush: {e}");
                            return 1;
                        }
                    },
                    None => input,
                };
                self.cruby_with(src, carried, input, emit)
            }
            Err(Flow::Unimplemented(what)) => {
                eprintln!("rush: {what} isn't built into rush's Ruby yet, and this line already had side effects, so it wasn't retried in CRuby");
                1
            }
            Err(Flow::Error(msg)) => {
                eprintln!("rush: {msg}");
                1
            }
            Err(Flow::Exit(st)) => st,
            Err(Flow::Return(_)) => unreachable!(),
        }
    }

    /// What the next Ruby stage sees as `self`: the lines this value would have printed.
    fn line_stream(&mut self, v: Value) -> Value {
        match v {
            Stream(st) => {
                let ops = st.ops.iter().cloned().chain([(StreamOp::Map, Rc::new(Proc::Sym("to_s".into())))]).collect();
                Stream(Rc::new(Stream { reader: st.reader.clone(), seen: st.seen.clone(), ops, done: st.done.clone() }))
            }
            Nil => arr(vec![]),
            v => arr(String::from_utf8_lossy(&to_lines(&v)).lines().map(s).collect()),
        }
    }

    /// CRuby takes input as an fd, so a carried value is written out first.
    fn cruby_with(&mut self, src: &str, carried: Option<Value>, input: Option<File>, emit: Emit) -> i32 {
        let emit = if emit == Emit::Carry { Emit::Lines } else { emit };
        let Some(v) = carried else { return self.cruby(src, input.as_ref(), emit) };
        let written = self.force(v).and_then(|v| {
            let mut f = crate::shell::memfd().map_err(|e| error("IOError", e))?;
            f.write_all(&to_lines(&v)).and_then(|_| std::io::Seek::rewind(&mut f)).map_err(|e| error("IOError", e))?;
            Ok(f)
        });
        match written {
            Ok(f) => self.cruby(src, Some(&f), emit),
            Err(Flow::Exit(st)) => st,
            Err(_) => 1,
        }
    }

    /// A stage's value becomes its output: one line per element, streamed for piped input.
    fn emit_lines(&mut self, v: Value) -> R<()> {
        match v {
            Stream(st) => {
                while let Some(x) = self.stream_next(&st)? {
                    self.emit(&to_lines(&x))?;
                }
                Ok(())
            }
            Nil => Ok(()),
            v => self.emit(&to_lines(&v)),
        }
    }

    fn force(&mut self, v: Value) -> R<Value> {
        let Stream(st) = v else { return Ok(v) };
        let mut items = vec![];
        while let Some(x) = self.stream_next(&st)? {
            items.push(x);
        }
        Ok(arr(items))
    }

    fn stream_next(&mut self, st: &Stream) -> R<Option<Value>> {
        'next: loop {
            Self::check_interrupt()?;
            if st.done.get() {
                return Ok(None);
            }
            let mut buf = vec![];
            if st.reader.borrow_mut().read_until(b'\n', &mut buf).map_err(|e| error("IOError", e))? == 0 {
                st.done.set(true);
                return Ok(None);
            }
            st.seen.borrow_mut().extend_from_slice(&buf);
            if buf.ends_with(b"\n") {
                buf.pop();
                if buf.ends_with(b"\r") {
                    buf.pop();
                }
            }
            let mut v = s(String::from_utf8_lossy(&buf).as_ref());
            for (op, p) in &st.ops {
                let r = self.call_block(p, vec![v.clone()])?;
                match op {
                    StreamOp::Map => v = r,
                    StreamOp::Select if !truthy(&r) => continue 'next,
                    StreamOp::Reject if truthy(&r) => continue 'next,
                    StreamOp::FilterMap if !truthy(&r) => continue 'next,
                    StreamOp::FilterMap => v = r,
                    StreamOp::TakeWhile if !truthy(&r) => {
                        st.done.set(true);
                        return Ok(None);
                    }
                    _ => {}
                }
            }
            return Ok(Some(v));
        }
    }

    fn stream_method(&mut self, st: &Rc<Stream>, m: &str, args: Vec<Value>, blk: &Option<Rc<Proc>>) -> R<Option<Value>> {
        let lazy = |op: StreamOp, b: &Rc<Proc>| {
            let ops = st.ops.iter().cloned().chain([(op, b.clone())]).collect();
            Stream(Rc::new(Stream { reader: st.reader.clone(), seen: st.seen.clone(), ops, done: st.done.clone() }))
        };
        Ok(Some(match (m, blk) {
            ("map" | "collect", Some(b)) => lazy(StreamOp::Map, b),
            ("select" | "filter", Some(b)) => lazy(StreamOp::Select, b),
            ("reject", Some(b)) => lazy(StreamOp::Reject, b),
            ("filter_map", Some(b)) => lazy(StreamOp::FilterMap, b),
            ("take_while", Some(b)) => lazy(StreamOp::TakeWhile, b),
            ("lazy" | "each_line" | "to_enum", _) => Stream(st.clone()),
            ("each", Some(b)) => {
                while let Some(v) = self.stream_next(st)? {
                    self.call_block(b, vec![v])?;
                }
                Nil
            }
            ("first", None) if args.is_empty() => self.stream_next(st)?.unwrap_or(Nil),
            ("first" | "take", None) => {
                let n = int_arg(&args, 0, m)?;
                let mut items = vec![];
                while (items.len() as i64) < n {
                    match self.stream_next(st)? {
                        Some(v) => items.push(v),
                        None => break,
                    }
                }
                arr(items)
            }
            _ => {
                let all = self.force(Stream(st.clone()))?;
                return self.call_method(all, m, args, blk.clone()).map(Some);
            }
        }))
    }

    /// Build the Ruby source that calls a def with shell-style words: `deploy prod --force`.
    pub fn shell_call(&self, func: &str, words: &[String]) -> Result<String, String> {
        // kw name -> Some(is boolean flag), or None when only CRuby knows the default
        let mut flags: HashMap<String, Option<bool>> = HashMap::new();
        let mut int_kws = HashSet::new();
        let has_rest;
        match (self.funcs.get(func), self.foreign_funcs.get(func)) {
            (Some(f), _) => {
                has_rest = f.node.parameters().is_some_and(|p| p.rest().is_some());
                for k in f.node.parameters().iter().flat_map(|p| p.keywords().iter()) {
                    if let Some(o) = k.as_optional_keyword_parameter_node() {
                        let v = o.value();
                        flags.insert(name(o.name()), Some(matches!(v, Node::TrueNode { .. } | Node::FalseNode { .. })));
                        if matches!(v, Node::IntegerNode { .. }) {
                            int_kws.insert(name(o.name()));
                        }
                    } else if let Some(r) = k.as_required_keyword_parameter_node() {
                        flags.insert(name(r.name()), Some(false));
                    }
                }
            }
            (None, Some(params)) => {
                has_rest = params.iter().any(|(kind, _)| kind == "rest");
                for (kind, k) in params {
                    match kind.as_str() {
                        "key" => drop(flags.insert(k.clone(), None)),
                        "keyreq" => drop(flags.insert(k.clone(), Some(false))),
                        _ => {}
                    }
                }
            }
            (None, None) => return Err(format!("{func}: not a Ruby method")),
        }
        let mut pos = vec![];
        let mut kws = vec![];
        let mut it = words.iter().peekable();
        while let Some(w) = it.next() {
            if w == "--" {
                pos.extend(it.by_ref().map(|w| word_literal(w)));
                break;
            }
            let Some(opt) = w.strip_prefix("--") else {
                pos.push(word_literal(w));
                continue;
            };
            let (key, inline) = match opt.split_once('=') {
                Some((k, v)) => (k.replace('-', "_"), Some(v.to_owned())),
                None => (opt.replace('-', "_"), None),
            };
            let negated = key.strip_prefix("no_").filter(|k| flags.get(*k) == Some(&Some(true)));
            if let Some(k) = negated {
                kws.push(format!("{k}: false"));
                continue;
            }
            let Some(&is_flag) = flags.get(&key) else {
                if has_rest {
                    pos.push(str_literal(w));
                    continue;
                }
                let known: Vec<_> = flags.keys().map(|k| format!("--{}", k.replace('_', "-"))).collect();
                return Err(format!("{func}: unknown option --{opt} (known: {})", known.join(" ")));
            };
            let bare = it.peek().is_none_or(|w| w.starts_with("--"));
            let value = match (is_flag, inline) {
                (Some(true), None) => "true".to_owned(),
                (None, None) if bare => "true".to_owned(),
                (_, Some(v)) => v,
                (_, None) => it.next().cloned().ok_or_else(|| format!("{func}: --{opt} needs a value"))?,
            };
            let value = match value.as_str() {
                "true" | "false" if is_flag != Some(false) => value,
                v if int_kws.contains(&key) && v.parse::<i64>().is_ok() => value,
                v if is_flag.is_none() => word_literal(v),
                v => str_literal(v),
            };
            kws.push(format!("{key}: {value}"));
        }
        pos.extend(kws);
        Ok(format!("{func}({})", pos.join(", ")))
    }

    /// Run `src` in the long-lived CRuby process, with our defs and literal locals, then copy its locals back.
    fn cruby(&mut self, src: &str, input: Option<&File>, emit: Emit) -> i32 {
        let mut pre = env_globals(src);
        for f in self.funcs.values() {
            pre.push_str(&String::from_utf8_lossy(f.node.location().as_slice()));
            pre.push('\n');
        }
        let mut keys = HashSet::new();
        let vars = self.scope.clone().unwrap_or_else(|| self.top.clone());
        vars.all_keys(&mut keys);
        for k in keys {
            if let Some(v) = vars.get(&k).filter(is_literal) {
                pre.push_str(&format!("{k} = {}\n", inspect(&v)));
            }
        }
        let argv = inspect(&arr(self.argv.iter().map(|a| s(a.as_str())).collect()));
        let mode = match emit {
            Emit::Echo => "echo",
            Emit::Lines => "lines",
            Emit::Quiet | Emit::Carry => "quiet",
        };
        if self.cruby.is_none() {
            match crate::cruby::Server::start() {
                Ok(server) => self.cruby = Some(server),
                Err(e) => {
                    eprintln!("rush: this line needs CRuby, but `ruby` couldn't start: {e}");
                    return 127;
                }
            }
        }
        let out = self.out.last().and_then(Option::as_ref);
        let server = self.cruby.as_mut().expect("started above");
        let req = crate::cruby::Request { mode, input, out, argv: &argv, pre: &pre, code: src };
        match server.eval(req) {
            Ok(reply) => self.apply_reply(reply),
            Err(e) => {
                self.cruby = None;
                eprintln!("rush: CRuby: {e}");
                1
            }
        }
    }

    fn apply_reply(&mut self, r: crate::cruby::Reply) -> i32 {
        self.effects += 1;
        for line in r.sync.lines() {
            if let Ok(p) = self.parse(line) {
                let _ = self.eval(&p.program, &Ctx { vars: self.top.clone(), this: Main, src: p.src.clone() });
            }
        }
        for k in r.foreign {
            self.top.define(&k, Foreign);
        }
        self.foreign_funcs = r.funcs.into_iter().filter(|(n, _)| !self.funcs.contains_key(n)).collect();
        r.status
    }

    /// Forked background jobs must not share the CRuby process with the shell.
    pub fn forget_cruby(&mut self) {
        std::mem::forget(self.cruby.take());
    }

    fn eval_opt(&mut self, n: Option<Node<'static>>, cx: &Ctx) -> R<Value> {
        n.map_or(Ok(Nil), |n| self.eval(&n, cx))
    }

    fn eval_stmts(&mut self, s: Option<ruby_prism::StatementsNode<'static>>, cx: &Ctx) -> R<Value> {
        let mut last = Nil;
        if let Some(s) = s {
            for n in s.body().iter() {
                last = self.eval(&n, cx)?;
            }
        }
        Ok(last)
    }

    fn eval(&mut self, n: &Node<'static>, cx: &Ctx) -> R<Value> {
        if let Some(c) = n.as_call_node() {
            return self.eval_call(c, cx);
        }
        if let Some(p) = n.as_program_node() {
            return self.eval_stmts(Some(p.statements()), cx);
        }
        if let Some(st) = n.as_statements_node() {
            return self.eval_stmts(Some(st), cx);
        }
        if let Some(i) = n.as_integer_node() {
            return Ok(Int(int_of(i.value())?));
        }
        if let Some(f) = n.as_float_node() {
            return Ok(Float(f.value()));
        }
        if let Some(st) = n.as_string_node() {
            return Ok(s(String::from_utf8_lossy(st.unescaped())));
        }
        if let Some(i) = n.as_interpolated_string_node() {
            let mut out = String::new();
            for part in i.parts().iter() {
                out.push_str(&to_s(&self.eval(&part, cx)?));
            }
            return Ok(s(out));
        }
        if let Some(e) = n.as_embedded_statements_node() {
            return self.eval_stmts(e.statements(), cx);
        }
        if let Some(y) = n.as_symbol_node() {
            return Ok(Sym(String::from_utf8_lossy(y.unescaped()).into()));
        }
        if let Some(a) = n.as_array_node() {
            let items = a.elements().iter().map(|e| self.eval(&e, cx)).collect::<R<Vec<_>>>()?;
            return Ok(arr(items));
        }
        if let Some(r) = n.as_local_variable_read_node() {
            return match cx.vars.get(&name(r.name())) {
                Some(Foreign) => Err(unimpl("a value that lives in CRuby")),
                v => Ok(v.unwrap_or(Nil)),
            };
        }
        if let Some(f) = n.as_for_node() {
            let coll = self.eval(&f.collection(), cx)?;
            let var = f.index().as_local_variable_target_node().map(|t| name(t.name())).ok_or_else(|| unimpl("this for-loop variable"))?;
            let body = |this: &mut Self, v: Value| -> R<()> {
                Self::check_interrupt()?;
                if Rc::ptr_eq(&cx.vars, &this.top) {
                    this.effects += 1;
                }
                cx.vars.set(&var, v);
                this.eval_stmts(f.statements(), cx).map(drop)
            };
            match &coll {
                Array(a) => {
                    for v in a.borrow().clone() {
                        body(self, v)?;
                    }
                }
                Stream(st) => {
                    while let Some(v) = self.stream_next(st)? {
                        body(self, v)?;
                    }
                }
                _ => return Err(unimpl(format!("for over {}", class_name(&coll)))),
            }
            return Ok(coll);
        }
        if n.as_it_local_variable_read_node().is_some() {
            return Ok(cx.vars.get("it").unwrap_or(Nil));
        }
        if let Some(w) = n.as_local_variable_write_node() {
            let v = self.eval(&w.value(), cx)?;
            if Rc::ptr_eq(&cx.vars, &self.top) {
                self.effects += 1;
            }
            cx.vars.set(&name(w.name()), v.clone());
            return Ok(v);
        }
        if let Some(w) = n.as_local_variable_operator_write_node() {
            let k = name(w.name());
            let cur = cx.vars.get(&k).unwrap_or(Nil);
            let rhs = self.eval(&w.value(), cx)?;
            let v = self.call_method(cur, &name(w.binary_operator()), vec![rhs], None)?;
            if Rc::ptr_eq(&cx.vars, &self.top) {
                self.effects += 1;
            }
            cx.vars.set(&k, v.clone());
            return Ok(v);
        }
        if let Some(g) = n.as_global_variable_read_node() {
            let k = name(g.name());
            if k == "$?" {
                return Ok(Int(crate::syntax::LAST_STATUS.load(std::sync::atomic::Ordering::Relaxed).into()));
            }
            if is_env_global(&k) {
                return Ok(std::env::var(&k[1..]).map(s).unwrap_or(Nil));
            }
            return Ok(self.globals.get(&k).cloned().unwrap_or(Nil));
        }
        if let Some(g) = n.as_global_variable_write_node() {
            let k = name(g.name());
            let v = self.eval(&g.value(), cx)?;
            self.effects += 1;
            if is_env_global(&k) {
                // SAFETY: rush mutates env only on the main thread, between pipelines.
                unsafe {
                    match &v {
                        Nil => std::env::remove_var(&k[1..]),
                        v => std::env::set_var(&k[1..], to_s(v)),
                    }
                }
            } else {
                self.globals.insert(k, v.clone());
            }
            return Ok(v);
        }
        if let Some(i) = n.as_if_node() {
            return if truthy(&self.eval(&i.predicate(), cx)?) {
                self.eval_stmts(i.statements(), cx)
            } else {
                self.eval_opt(i.subsequent(), cx)
            };
        }
        if let Some(u) = n.as_unless_node() {
            return if !truthy(&self.eval(&u.predicate(), cx)?) {
                self.eval_stmts(u.statements(), cx)
            } else {
                self.eval_stmts(u.else_clause().and_then(|e| e.statements()), cx)
            };
        }
        if let Some(e) = n.as_else_node() {
            return self.eval_stmts(e.statements(), cx);
        }
        if let Some(w) = n.as_while_node() {
            while truthy(&self.eval(&w.predicate(), cx)?) {
                Self::check_interrupt()?;
                self.eval_stmts(w.statements(), cx)?;
            }
            return Ok(Nil);
        }
        if let Some(a) = n.as_and_node() {
            let l = self.eval(&a.left(), cx)?;
            return if truthy(&l) { self.eval(&a.right(), cx) } else { Ok(l) };
        }
        if let Some(o) = n.as_or_node() {
            let l = self.eval(&o.left(), cx)?;
            return if truthy(&l) { Ok(l) } else { self.eval(&o.right(), cx) };
        }
        if let Some(p) = n.as_parentheses_node() {
            return self.eval_opt(p.body(), cx);
        }
        if let Some(r) = n.as_return_node() {
            let (mut args, _) = self.eval_args(r.arguments(), cx)?;
            let v = match args.len() {
                0 => Nil,
                1 => args.remove(0),
                _ => arr(args),
            };
            return Err(Flow::Return(v));
        }
        if let Some(d) = n.as_def_node() {
            if d.receiver().is_some() {
                return Err(unimpl("def with a receiver"));
            }
            let mut check = Check { foreign: HashSet::new(), supported: true, global_write: false, skip_defs: false };
            check.visit(n);
            let k = name(d.name());
            self.effects += 1;
            self.foreign_funcs.remove(&k);
            self.funcs.insert(k.clone(), Func { node: Rc::new(d), native: check.supported, src: cx.src.clone() });
            return Ok(Sym(k.into()));
        }
        if let Some(x) = n.as_x_string_node() {
            let cmd = String::from_utf8_lossy(x.unescaped()).into_owned();
            self.effects += 1;
            return Ok(s(self.capture(&cmd, Some(cx.vars.clone()))));
        }
        if let Some(x) = n.as_interpolated_x_string_node() {
            let mut cmd = String::new();
            for part in x.parts().iter() {
                cmd.push_str(&to_s(&self.eval(&part, cx)?));
            }
            self.effects += 1;
            return Ok(s(self.capture(&cmd, Some(cx.vars.clone()))));
        }
        if let Some(c) = n.as_constant_read_node() {
            return match name(c.name()).as_str() {
                "ENV" => Ok(Env),
                "File" => Ok(FileClass),
                "Dir" => Ok(DirClass),
                k => Err(unimpl(format!("constant {k}"))),
            };
        }
        match n {
            Node::NilNode { .. } => Ok(Nil),
            Node::TrueNode { .. } => Ok(Bool(true)),
            Node::FalseNode { .. } => Ok(Bool(false)),
            Node::SelfNode { .. } => Ok(cx.this.clone()),
            _ => Err(unimpl("this Ruby syntax")),
        }
    }

    fn eval_args(&mut self, a: Option<ruby_prism::ArgumentsNode<'static>>, cx: &Ctx) -> R<(Vec<Value>, Vec<(String, Value)>)> {
        let mut pos = vec![];
        let mut kw = vec![];
        for n in a.iter().flat_map(|a| a.arguments().iter()) {
            if let Some(h) = n.as_keyword_hash_node() {
                for e in h.elements().iter() {
                    let assoc = e.as_assoc_node().ok_or_else(|| unimpl("keyword splat"))?;
                    let key = match self.eval(&assoc.key(), cx)? {
                        Sym(k) => k.to_string(),
                        _ => return Err(unimpl("non-symbol keyword keys")),
                    };
                    kw.push((key, self.eval(&assoc.value(), cx)?));
                }
            } else {
                pos.push(self.eval(&n, cx)?);
            }
        }
        Ok((pos, kw))
    }

    fn eval_call(&mut self, c: ruby_prism::CallNode<'static>, cx: &Ctx) -> R<Value> {
        let method = name(c.name());
        if method == "__rush_sh" && c.receiver().is_none() {
            // A command line inside Ruby code (see `syntax::embed_commands`).
            let line = c.arguments().and_then(|a| a.arguments().iter().next()).and_then(|n| n.as_string_node());
            let line = line.map(|l| String::from_utf8_lossy(l.unescaped()).into_owned()).unwrap_or_default();
            self.effects += 1;
            let status = self.run_embedded(&line, cx.vars.clone());
            return if crate::shell::interrupted() { Err(Flow::Exit(status)) } else { Ok(Nil) };
        }
        let recv = match c.receiver() {
            Some(r) => Some(self.eval(&r, cx)?),
            None => None,
        };
        let (args, kwargs) = self.eval_args(c.arguments(), cx)?;
        let block = match c.block() {
            None => None,
            Some(b) => {
                if let Some(node) = b.as_block_node() {
                    Some(Rc::new(Proc::Block { node, vars: cx.vars.clone(), this: cx.this.clone(), src: cx.src.clone() }))
                } else {
                    let expr = b.as_block_argument_node().and_then(|a| a.expression());
                    match self.eval_opt(expr, cx)? {
                        Sym(k) => Some(Rc::new(Proc::Sym(k))),
                        Proc(p) => Some(p),
                        _ => return Err(unimpl("this block argument")),
                    }
                }
            }
        };
        let Some(recv) = recv else {
            if self.funcs.contains_key(&method) {
                return self.call_func(&method, args, kwargs, cx.this.clone());
            }
            if let Some(v) = self.kernel(&method, &args)? {
                return Ok(v);
            }
            if !kwargs.is_empty() {
                return Err(unimpl("keyword arguments to built-in methods"));
            }
            if matches!(cx.this, Main) {
                return Err(unimpl(format!("method '{method}'")));
            }
            return self.call_method(cx.this.clone(), &method, args, block);
        };
        if !kwargs.is_empty() {
            return Err(unimpl("keyword arguments to built-in methods"));
        }
        self.call_method(recv, &method, args, block)
    }

    fn kernel(&mut self, method: &str, args: &[Value]) -> R<Option<Value>> {
        Ok(Some(match method {
            "puts" => {
                let mut out = Vec::new();
                fn put(v: &Value, out: &mut Vec<u8>) {
                    match v {
                        Array(a) => a.borrow().iter().for_each(|x| put(x, out)),
                        v => {
                            let t = to_s(v);
                            out.extend_from_slice(t.as_bytes());
                            if !t.ends_with('\n') {
                                out.push(b'\n');
                            }
                        }
                    }
                }
                args.iter().for_each(|a| put(a, &mut out));
                if args.is_empty() {
                    out.push(b'\n');
                }
                self.emit(&out)?;
                Nil
            }
            "print" => {
                let t: String = args.iter().map(to_s).collect();
                self.emit(t.as_bytes())?;
                Nil
            }
            "p" => {
                let t: String = args.iter().map(|a| inspect(a) + "\n").collect();
                self.emit(t.as_bytes())?;
                match args.len() {
                    0 => Nil,
                    1 => args[0].clone(),
                    _ => arr(args.to_vec()),
                }
            }
            "exit" | "exit!" => {
                let code = match args.first() {
                    None | Some(Bool(true)) => 0,
                    Some(Bool(false)) => 1,
                    Some(_) => int_arg(args, 0, method)? as i32,
                };
                self.shell.exit = Some(code);
                return Err(Flow::Exit(code));
            }
            _ => return Ok(None),
        }))
    }

    fn call_func(&mut self, method: &str, args: Vec<Value>, kwargs: Vec<(String, Value)>, this: Value) -> R<Value> {
        let f = &self.funcs[method];
        if !f.native {
            return Err(unimpl(format!("the body of '{method}'")));
        }
        let (def, src) = (f.node.clone(), f.src.clone());
        let vars = Rc::new(Vars::default());
        let cx = Ctx { vars: vars.clone(), this, src };
        let params = def.parameters();
        let req: Vec<String> =
            params.iter().flat_map(|p| p.requireds().iter()).filter_map(|r| r.as_required_parameter_node().map(|r| name(r.name()))).collect();
        let opt: Vec<_> = params.iter().flat_map(|p| p.optionals().iter()).filter_map(|o| o.as_optional_parameter_node()).collect();
        let rest_param = params.as_ref().and_then(|p| p.rest()).and_then(|r| r.as_rest_parameter_node());
        let too_many = rest_param.is_none() && args.len() > req.len() + opt.len();
        if args.len() < req.len() || too_many {
            let expected = if rest_param.is_some() {
                format!("{}+", req.len())
            } else if opt.is_empty() {
                req.len().to_string()
            } else {
                format!("{}..{}", req.len(), req.len() + opt.len())
            };
            return Err(error("ArgumentError", format!("wrong number of arguments (given {}, expected {expected})", args.len())));
        }
        let mut args = args.into_iter();
        for k in &req {
            vars.define(k, args.next().unwrap_or(Nil));
        }
        for o in opt {
            let v = match args.next() {
                Some(v) => v,
                None => self.eval(&o.value(), &cx)?,
            };
            vars.define(&name(o.name()), v);
        }
        if let Some(rest) = rest_param {
            let remaining: Vec<Value> = args.collect();
            if let Some(rn) = rest.name() {
                vars.define(&name(rn), arr(remaining));
            }
        }
        let mut kwargs: HashMap<String, Value> = kwargs.into_iter().collect();
        for k in params.iter().flat_map(|p| p.keywords().iter()) {
            if let Some(r) = k.as_required_keyword_parameter_node() {
                let key = name(r.name());
                let v = kwargs.remove(&key).ok_or_else(|| error("ArgumentError", format!("missing keyword: :{key}")))?;
                vars.define(&key, v);
            } else if let Some(o) = k.as_optional_keyword_parameter_node() {
                let key = name(o.name());
                let v = match kwargs.remove(&key) {
                    Some(v) => v,
                    None => self.eval(&o.value(), &cx)?,
                };
                vars.define(&key, v);
            }
        }
        if let Some(k) = kwargs.keys().next() {
            return Err(error("ArgumentError", format!("unknown keyword: :{k}")));
        }
        match self.eval_opt(def.body(), &cx) {
            Err(Flow::Return(v)) => Ok(v),
            r => r,
        }
    }

    fn call_block(&mut self, p: &Rc<Proc>, args: Vec<Value>) -> R<Value> {
        let (node, vars, this) = match &**p {
            Proc::Sym(m) => {
                let mut args = args.into_iter();
                let recv = args.next().unwrap_or(Nil);
                return self.call_method(recv, m, args.collect(), None);
            }
            Proc::Block { node, vars, this, src } => (node, vars, (this, src)),
        };
        Self::check_interrupt()?;
        let vars = Vars::child(vars.clone());
        let mut names: Vec<String> = vec![];
        if let Some(params) = node.parameters() {
            if let Some(bp) = params.as_block_parameters_node() {
                let required = bp.parameters().into_iter().flat_map(|p| p.requireds().iter());
                names = required.filter_map(|r| r.as_required_parameter_node().map(|r| name(r.name()))).collect();
            } else if let Some(np) = params.as_numbered_parameters_node() {
                names = (1..=np.maximum()).map(|i| format!("_{i}")).collect();
            } else if params.as_it_parameters_node().is_some() {
                names = vec!["it".into()];
            }
        }
        let args = match (&args[..], names.len()) {
            ([Array(a)], n) if n > 1 => a.borrow().clone(),
            _ => args,
        };
        for (i, k) in names.iter().enumerate() {
            vars.define(k, args.get(i).cloned().unwrap_or(Nil));
        }
        let cx = Ctx { vars, this: this.0.clone(), src: this.1.clone() };
        self.eval_opt(node.body(), &cx)
    }

    fn yield1(&mut self, blk: &Option<Rc<Proc>>, v: Value, method: &str) -> R<Value> {
        let b = blk.as_ref().ok_or_else(|| unimpl(format!("{method} without a block (Enumerators)")))?;
        self.call_block(b, vec![v])
    }

    pub fn call_method(&mut self, recv: Value, m: &str, args: Vec<Value>, blk: Option<Rc<Proc>>) -> R<Value> {
        match m {
            "==" => return Ok(Bool(eq(&recv, arg(&args, 0, m)?))),
            "!=" => return Ok(Bool(!eq(&recv, arg(&args, 0, m)?))),
            "!" => return Ok(Bool(!truthy(&recv))),
            "nil?" => return Ok(Bool(matches!(recv, Nil))),
            "to_s" if !matches!(recv, Int(_)) || args.is_empty() => return Ok(s(to_s(&recv))),
            "inspect" => return Ok(s(inspect(&recv))),
            "class" => return Ok(s(class_name(&recv))),
            "itself" | "freeze" | "dup" => return Ok(recv),
            // The block may read its argument more than once, and a stream can't be reread.
            "then" => {
                let v = self.force(recv)?;
                return self.yield1(&blk, v, m);
            }
            "tap" => {
                let recv = self.force(recv)?;
                self.yield1(&blk, recv.clone(), m)?;
                return Ok(recv);
            }
            "<=>" => return Ok(cmp(&recv, arg(&args, 0, m)?).map_or(Nil, |o| Int(o as i64))),
            "<" | ">" | "<=" | ">=" if !matches!(recv, Array(_)) => {
                let o = cmp_or_err(&recv, arg(&args, 0, m)?)?;
                return Ok(Bool(match m {
                    "<" => o.is_lt(),
                    ">" => o.is_gt(),
                    "<=" => o.is_le(),
                    _ => o.is_ge(),
                }));
            }
            _ => {}
        }
        let found = match &recv {
            Int(_) | Float(_) => self.num_method(&recv, m, &args, &blk)?,
            Str(x) => self.str_method(x, m, &args)?,
            Array(a) => self.array_method(a, m, args, &blk)?,
            Stream(st) => self.stream_method(st, m, args, &blk)?,
            Nil => match m {
                "to_a" => Some(arr(vec![])),
                "to_i" => Some(Int(0)),
                _ => None,
            },
            Sym(x) => match m {
                "to_sym" => Some(recv.clone()),
                "length" | "size" => Some(Int(x.chars().count() as i64)),
                "to_proc" => Some(Proc(Rc::new(Proc::Sym(x.clone())))),
                _ => None,
            },
            Proc(p) => match m {
                "call" | "()" => Some(self.call_block(p, args)?),
                _ => None,
            },
            Env => self.env_method(m, &args)?,
            FileClass => self.file_method(m, &args)?,
            DirClass => self.dir_method(m, &args)?,
            _ => None,
        };
        found.ok_or_else(|| unimpl(format!("{}#{m}", class_name(&recv))))
    }

    fn env_method(&mut self, m: &str, args: &[Value]) -> R<Option<Value>> {
        Ok(Some(match m {
            "[]" => {
                let k = str_arg(args, 0, m)?;
                std::env::var(&*k).map(s).unwrap_or(Nil)
            }
            "[]=" => {
                let k = str_arg(args, 0, m)?;
                let v = arg(args, 1, m)?.clone();
                self.effects += 1;
                // SAFETY: rush mutates env only on the main thread, between pipelines.
                unsafe {
                    match &v {
                        Nil => std::env::remove_var(&*k),
                        _ => std::env::set_var(&*k, to_s(&v)),
                    }
                }
                v
            }
            "fetch" => {
                let k = str_arg(args, 0, m)?;
                match std::env::var(&*k) {
                    Ok(v) => s(v),
                    Err(_) if args.len() > 1 => args[1].clone(),
                    Err(_) => return Err(error("KeyError", format!("key not found: \"{k}\""))),
                }
            }
            "delete" => {
                let k = str_arg(args, 0, m)?;
                let prev = std::env::var(&*k).ok().map(s).unwrap_or(Nil);
                self.effects += 1;
                // SAFETY: rush mutates env only on the main thread, between pipelines.
                unsafe { std::env::remove_var(&*k) };
                prev
            }
            "key?" | "has_key?" | "include?" => Bool(std::env::var_os(&*str_arg(args, 0, m)?).is_some()),
            "keys" => arr(std::env::vars().map(|(k, _)| s(k)).collect()),
            _ => return Ok(None),
        }))
    }

    fn file_method(&mut self, m: &str, args: &[Value]) -> R<Option<Value>> {
        let expand = |p: &str| {
            let p = crate::syntax::expand_tilde(p);
            let path = std::path::Path::new(&p);
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                std::env::current_dir().unwrap_or_default().join(path)
            }
        };
        Ok(Some(match m {
            "exist?" | "exists?" => Bool(std::path::Path::new(&crate::syntax::expand_tilde(&str_arg(args, 0, m)?)).exists()),
            "file?" => Bool(std::path::Path::new(&crate::syntax::expand_tilde(&str_arg(args, 0, m)?)).is_file()),
            "directory?" => Bool(std::path::Path::new(&crate::syntax::expand_tilde(&str_arg(args, 0, m)?)).is_dir()),
            "expand_path" => {
                let p = str_arg(args, 0, m)?;
                let out = if let Some(base) = args.get(1) {
                    let base = expand(&to_s(base));
                    let p = crate::syntax::expand_tilde(&p);
                    if std::path::Path::new(&p).is_absolute() { std::path::PathBuf::from(p) } else { base.join(p) }
                } else {
                    expand(&p)
                };
                s(out.display().to_string())
            }
            "read" => {
                let p = crate::syntax::expand_tilde(&str_arg(args, 0, m)?);
                let text = std::fs::read_to_string(&p).map_err(|e| error("Errno::ENOENT", format!("{p}: {e}")))?;
                s(text)
            }
            "readlines" => {
                let p = crate::syntax::expand_tilde(&str_arg(args, 0, m)?);
                let text = std::fs::read_to_string(&p).map_err(|e| error("Errno::ENOENT", format!("{p}: {e}")))?;
                arr(text.split_inclusive('\n').map(s).collect())
            }
            "write" => {
                let p = crate::syntax::expand_tilde(&str_arg(args, 0, m)?);
                let data = to_s(arg(args, 1, m)?);
                self.effects += 1;
                std::fs::write(&p, data.as_bytes()).map_err(|e| error("IOError", format!("{p}: {e}")))?;
                Int(data.len() as i64)
            }
            "delete" | "unlink" => {
                let mut n = 0;
                for i in 0..args.len() {
                    let p = crate::syntax::expand_tilde(&str_arg(args, i, m)?);
                    self.effects += 1;
                    std::fs::remove_file(&p).map_err(|e| error("Errno::ENOENT", format!("{p}: {e}")))?;
                    n += 1;
                }
                Int(n)
            }
            "join" => {
                let mut out = std::path::PathBuf::new();
                for a in args {
                    out.push(to_s(a));
                }
                s(out.display().to_string())
            }
            _ => return Ok(None),
        }))
    }

    fn dir_method(&mut self, m: &str, args: &[Value]) -> R<Option<Value>> {
        Ok(Some(match m {
            "pwd" | "getwd" => s(std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default()),
            "home" => s(std::env::var("HOME").unwrap_or_default()),
            "chdir" => {
                let target = if args.is_empty() {
                    std::env::var("HOME").unwrap_or_default()
                } else {
                    crate::syntax::expand_tilde(&str_arg(args, 0, m)?)
                };
                self.effects += 1;
                crate::shell::chdir(&target).map_err(|e| error("Errno::ENOENT", format!("{target}: {e}")))?;
                Int(0)
            }
            _ => return Ok(None),
        }))
    }

    fn num_method(&mut self, recv: &Value, m: &str, args: &[Value], blk: &Option<Rc<Proc>>) -> R<Option<Value>> {
        if let (Int(a), Some(Int(b))) = (recv, args.first()) {
            let (a, b) = (*a, *b);
            let overflow = || unimpl("Integer overflow (bignums)");
            let v = match m {
                "+" => a.checked_add(b).ok_or_else(overflow)?,
                "-" => a.checked_sub(b).ok_or_else(overflow)?,
                "*" => a.checked_mul(b).ok_or_else(overflow)?,
                "/" | "div" => floor_div(a, b)?.0,
                "%" | "modulo" => floor_div(a, b)?.1,
                "**" if b >= 0 => a.checked_pow(u32::try_from(b).map_err(|_| overflow())?).ok_or_else(overflow)?,
                _ => return Ok(None),
            };
            return Ok(Some(Int(v)));
        }
        let f = |v: &Value| match v {
            Int(i) => Some(*i as f64),
            Float(f) => Some(*f),
            _ => None,
        };
        let x = f(recv).unwrap_or(0.0);
        if let Some(y) = args.first().and_then(f) {
            let v = match m {
                "+" => x + y,
                "-" => x - y,
                "*" => x * y,
                "/" => x / y,
                "%" => x - y * (x / y).floor(),
                "**" => x.powf(y),
                _ => return Ok(None),
            };
            return Ok(Some(Float(v)));
        }
        Ok(Some(match (recv, m) {
            (Int(i), "times") => {
                for n in 0..*i {
                    self.yield1(blk, Int(n), m)?;
                }
                recv.clone()
            }
            (Int(i), "to_s") => {
                let base = int_arg(args, 0, m)?;
                if base != 2 && base != 8 && base != 16 {
                    return Err(unimpl("Integer#to_s with this base"));
                }
                s(match base {
                    2 => format!("{i:b}"),
                    8 => format!("{i:o}"),
                    _ => format!("{i:x}"),
                })
            }
            (Int(i), "abs") => Int(i.abs()),
            (Int(i), "even?") => Bool(i % 2 == 0),
            (Int(i), "odd?") => Bool(i % 2 != 0),
            (Int(i), "zero?") => Bool(*i == 0),
            (Int(i), "succ" | "next") => Int(i + 1),
            (Int(_), "to_i" | "floor" | "ceil" | "round") => recv.clone(),
            (Int(i), "to_f") => Float(*i as f64),
            (Int(i), "-@") => Int(-i),
            (Float(x), "-@") => Float(-x),
            (Float(x), "abs") => Float(x.abs()),
            (Float(x), "to_i" | "truncate") => Int(*x as i64),
            (Float(x), "floor") => Int(x.floor() as i64),
            (Float(x), "ceil") => Int(x.ceil() as i64),
            (Float(x), "round") if args.is_empty() => Int(x.round() as i64),
            (Float(x), "round") => {
                let p = 10f64.powi(int_arg(args, 0, m)? as i32);
                Float((x * p).round() / p)
            }
            (Float(_), "to_f") => recv.clone(),
            (Float(x), "zero?") => Bool(*x == 0.0),
            _ => return Ok(None),
        }))
    }

    fn str_method(&mut self, x: &Rc<str>, m: &str, args: &[Value]) -> R<Option<Value>> {
        Ok(Some(match m {
            "+" => s(format!("{x}{}", str_arg(args, 0, m)?)),
            "*" => s(x.repeat(usize::try_from(int_arg(args, 0, m)?).map_err(|_| error("ArgumentError", "negative argument"))?)),
            "length" | "size" => Int(x.chars().count() as i64),
            "upcase" => s(x.to_uppercase()),
            "downcase" => s(x.to_lowercase()),
            "capitalize" => {
                let mut c = x.chars();
                s(c.next().map_or(String::new(), |f| f.to_uppercase().chain(c.flat_map(char::to_lowercase)).collect()))
            }
            "strip" => s(x.trim()),
            "lstrip" => s(x.trim_start()),
            "rstrip" => s(x.trim_end()),
            "chomp" => s(x.strip_suffix('\n').map(|t| t.strip_suffix('\r').unwrap_or(t)).unwrap_or(x)),
            "reverse" => s(x.chars().rev().collect::<String>()),
            "empty?" => Bool(x.is_empty()),
            "include?" => Bool(x.contains(&*str_arg(args, 0, m)?)),
            "start_with?" | "end_with?" => {
                let mut hit = false;
                for i in 0..args.len().max(1) {
                    let p = str_arg(args, i, m)?;
                    hit |= if m == "start_with?" { x.starts_with(&*p) } else { x.ends_with(&*p) };
                }
                Bool(hit)
            }
            "split" if args.is_empty() || matches!(args[0], Str(_)) => {
                let limit = match args.get(1) {
                    Some(Int(n)) => Some(*n),
                    _ => None,
                };
                let parts: Vec<Value> = match args.first() {
                    None => match limit {
                        Some(n) if n > 0 => x.split_whitespace().take(n as usize).map(s).collect(),
                        _ => x.split_whitespace().map(s).collect(),
                    },
                    Some(_) => {
                        let sep = str_arg(args, 0, m)?;
                        let mut v: Vec<&str> = match (sep.as_ref(), limit) {
                            (" ", Some(n)) if n > 0 => {
                                let t = x.trim_start();
                                let mut out = vec![];
                                let mut rest = t;
                                while out.len() + 1 < n as usize {
                                    let Some(ws) = rest.find(char::is_whitespace) else { break };
                                    out.push(&rest[..ws]);
                                    rest = rest[ws..].trim_start();
                                }
                                if !rest.is_empty() {
                                    out.push(rest);
                                }
                                out
                            }
                            (" ", _) => x.split_whitespace().collect(),
                            (_, Some(n)) if n > 0 => x.splitn(n as usize, &*sep).collect(),
                            (_, _) => x.split(&*sep).collect(),
                        };
                        if limit.is_none() || limit == Some(0) {
                            while v.last() == Some(&"") {
                                v.pop();
                            }
                        }
                        v.into_iter().map(s).collect()
                    }
                };
                arr(parts)
            }
            "lines" => arr(x.split_inclusive('\n').map(s).collect()),
            "chars" => arr(x.chars().map(|c| s(c.to_string())).collect()),
            "to_i" => Int(leading_number(x, false).parse().unwrap_or(0)),
            "to_f" => Float(leading_number(x, true).parse().unwrap_or(0.0)),
            "to_str" => s(x.clone()),
            "to_sym" => Sym(x.clone()),
            "sub" | "gsub" if matches!(args.first(), Some(Str(_))) => {
                let (from, to) = (str_arg(args, 0, m)?, str_arg(args, 1, m)?);
                s(if m == "sub" { x.replacen(&*from, &to, 1) } else { x.replace(&*from, &to) })
            }
            "ljust" | "rjust" | "center" => {
                let width = usize::try_from(int_arg(args, 0, m)?).unwrap_or(0);
                let pad = width.saturating_sub(x.chars().count());
                let (l, r) = match m {
                    "ljust" => (0, pad),
                    "rjust" => (pad, 0),
                    _ => (pad / 2, pad - pad / 2),
                };
                let fill: Vec<char> = if args.len() > 1 { str_arg(args, 1, m)?.chars().collect() } else { vec![' '] };
                if fill.is_empty() {
                    return Err(error("ArgumentError", "zero width padding"));
                }
                let run = |n: usize| fill.iter().cycle().take(n).collect::<String>();
                s(format!("{}{x}{}", run(l), run(r)))
            }
            "[]" if matches!(args.first(), Some(Int(_))) => {
                let chars: Vec<char> = x.chars().collect();
                index(chars.len(), int_arg(args, 0, m)?).map_or(Nil, |i| s(chars[i].to_string()))
            }
            _ => return Ok(None),
        }))
    }

    fn array_method(&mut self, a: &Rc<RefCell<Vec<Value>>>, m: &str, args: Vec<Value>, blk: &Option<Rc<Proc>>) -> R<Option<Value>> {
        let items = a.borrow().clone();
        let each = |this: &mut Self, f: &mut dyn FnMut(Value, Value) -> bool| -> R<()> {
            for v in items.iter() {
                let r = this.yield1(blk, v.clone(), m)?;
                if !f(v.clone(), r) {
                    break;
                }
            }
            Ok(())
        };
        Ok(Some(match m {
            "length" | "size" => Int(a.borrow().len() as i64),
            "count" if blk.is_none() => Int(a.borrow().len() as i64),
            "empty?" => Bool(a.borrow().is_empty()),
            "first" | "last" if args.is_empty() => {
                let v = a.borrow();
                (if m == "first" { v.first() } else { v.last() }).cloned().unwrap_or(Nil)
            }
            "first" | "take" => arr(items.into_iter().take(usize::try_from(int_arg(&args, 0, m)?).unwrap_or(0)).collect()),
            "last" => {
                let n = usize::try_from(int_arg(&args, 0, m)?).unwrap_or(0);
                arr(items[items.len().saturating_sub(n)..].to_vec())
            }
            "drop" => arr(items.into_iter().skip(usize::try_from(int_arg(&args, 0, m)?).unwrap_or(0)).collect()),
            "[]" => index(items.len(), int_arg(&args, 0, m)?).map_or(Nil, |i| items[i].clone()),
            "push" | "<<" | "append" => {
                a.borrow_mut().extend(args);
                Array(a.clone())
            }
            "+" => match arg(&args, 0, m)? {
                Array(b) => arr(items.into_iter().chain(b.borrow().iter().cloned()).collect()),
                v => return Err(error("TypeError", format!("no implicit conversion of {} into Array", class_name(v)))),
            },
            "-" => match arg(&args, 0, m)? {
                Array(b) => {
                    let b = b.borrow();
                    arr(items.into_iter().filter(|x| !b.iter().any(|y| eq(x, y))).collect())
                }
                v => return Err(error("TypeError", format!("no implicit conversion of {} into Array", class_name(v)))),
            },
            "join" => {
                let sep = if args.is_empty() { "".into() } else { str_arg(&args, 0, m)? };
                s(items.iter().map(to_s).collect::<Vec<_>>().join(&sep))
            }
            "include?" => {
                let x = arg(&args, 0, m)?;
                Bool(items.iter().any(|y| eq(x, y)))
            }
            "reverse" => arr(items.into_iter().rev().collect()),
            "compact" => arr(items.into_iter().filter(|v| !matches!(v, Nil)).collect()),
            "flatten" => {
                fn flat(v: &[Value], out: &mut Vec<Value>) {
                    for x in v {
                        match x {
                            Array(a) => flat(&a.borrow(), out),
                            x => out.push(x.clone()),
                        }
                    }
                }
                let mut out = vec![];
                flat(&items, &mut out);
                arr(out)
            }
            "uniq" if blk.is_none() => {
                let mut seen = HashSet::new();
                arr(items.into_iter().filter(|v| seen.insert(inspect(v))).collect())
            }
            "sort" if blk.is_none() => {
                let mut v = items;
                let mut err = None;
                v.sort_by(|x, y| cmp(x, y).unwrap_or_else(|| {
                    err = Some(error("ArgumentError", format!("comparison of {} with {} failed", class_name(x), class_name(y))));
                    Ordering::Equal
                }));
                if let Some(e) = err {
                    return Err(e);
                }
                arr(v)
            }
            "min" | "max" if blk.is_none() => {
                let mut best: Option<Value> = None;
                for v in items {
                    let better = match &best {
                        None => true,
                        Some(b) => cmp_or_err(&v, b)? == if m == "min" { Ordering::Less } else { Ordering::Greater },
                    };
                    if better {
                        best = Some(v);
                    }
                }
                best.unwrap_or(Nil)
            }
            "sum" if blk.is_none() => {
                let mut acc = args.first().cloned().unwrap_or(Int(0));
                for v in items {
                    acc = self.call_method(acc, "+", vec![v], None)?;
                }
                acc
            }
            "each" => {
                each(self, &mut |_, _| true)?;
                Array(a.clone())
            }
            "each_with_index" | "map_with_index" | "each_with_index_map" => {
                let b = blk.as_ref().ok_or_else(|| unimpl("each_with_index without a block"))?;
                for (i, v) in items.into_iter().enumerate() {
                    self.call_block(b, vec![v, Int(i as i64)])?;
                }
                Array(a.clone())
            }
            "map" | "collect" | "flat_map" | "filter_map" => {
                let mut out = vec![];
                each(self, &mut |_, r| {
                    match (m, r) {
                        ("flat_map", Array(x)) => out.extend(x.borrow().iter().cloned()),
                        ("filter_map", r) if !truthy(&r) => {}
                        (_, r) => out.push(r),
                    }
                    true
                })?;
                arr(out)
            }
            "select" | "filter" | "reject" => {
                let keep = m != "reject";
                let mut out = vec![];
                each(self, &mut |v, r| {
                    if truthy(&r) == keep {
                        out.push(v);
                    }
                    true
                })?;
                arr(out)
            }
            "find" | "detect" => {
                let mut hit = Nil;
                each(self, &mut |v, r| {
                    let found = truthy(&r);
                    if found {
                        hit = v;
                    }
                    !found
                })?;
                hit
            }
            "count" => {
                let mut n = 0;
                each(self, &mut |_, r| {
                    n += i64::from(truthy(&r));
                    true
                })?;
                Int(n)
            }
            "any?" | "all?" | "none?" => {
                let hits: Vec<bool> = match blk {
                    Some(_) => {
                        let mut h = vec![];
                        each(self, &mut |_, r| {
                            h.push(truthy(&r));
                            true
                        })?;
                        h
                    }
                    None => items.iter().map(truthy).collect(),
                };
                Bool(match m {
                    "any?" => hits.iter().any(|h| *h),
                    "all?" => hits.iter().all(|h| *h),
                    _ => !hits.iter().any(|h| *h),
                })
            }
            "sort_by" | "min_by" | "max_by" => {
                let mut keyed = vec![];
                each(self, &mut |v, k| {
                    keyed.push((k, v));
                    true
                })?;
                for w in keyed.windows(2) {
                    cmp_or_err(&w[0].0, &w[1].0)?;
                }
                keyed.sort_by(|x, y| cmp(&x.0, &y.0).unwrap_or(Ordering::Equal));
                match m {
                    "sort_by" => arr(keyed.into_iter().map(|(_, v)| v).collect()),
                    "min_by" => keyed.into_iter().next().map_or(Nil, |(_, v)| v),
                    _ => keyed.into_iter().last().map_or(Nil, |(_, v)| v),
                }
            }
            "reduce" | "inject" => {
                let (mut acc, op) = match (&args[..], blk) {
                    ([Sym(op)], _) => (None, Some(op.clone())),
                    ([init, Sym(op)], _) => (Some(init.clone()), Some(op.clone())),
                    ([init], Some(_)) => (Some(init.clone()), None),
                    ([], Some(_)) => (None, None),
                    _ => return Err(unimpl("this form of reduce")),
                };
                for v in items {
                    acc = Some(match acc {
                        None => v,
                        Some(acc) => match (&op, blk) {
                            (Some(op), _) => self.call_method(acc, op, vec![v], None)?,
                            (None, Some(b)) => self.call_block(b, vec![acc, v])?,
                            (None, None) => unreachable!(),
                        },
                    });
                }
                acc.unwrap_or(Nil)
            }
            _ => return Ok(None),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Seek;

    fn run(i: &mut Interp, src: &str) -> String {
        let mut out = crate::shell::memfd().unwrap();
        let status = i.run(src, None, Some(out.try_clone().unwrap()), Emit::Lines);
        assert_eq!(status, 0, "{src}");
        let mut text = String::new();
        out.rewind().unwrap();
        std::io::Read::read_to_string(&mut out, &mut text).unwrap();
        text
    }

    #[test]
    fn core_ruby() {
        let mut i = Interp::default();
        assert_eq!(run(&mut i, "x = 2 + 3 * 4\nputs x"), "14\n");
        assert_eq!(run(&mut i, "x += 1"), "15\n");
        assert_eq!(run(&mut i, "[1, 2, 3].map { it * 2 }.select { _1 > 2 }"), "4\n6\n");
        assert_eq!(run(&mut i, r#"%w[b a].sort"#), "a\nb\n");
        assert_eq!(run(&mut i, r#""a".center(6, "*") + "b".ljust(3, "12")"#), "**a***b12\n"); // %w is ArrayNode of StringNodes
        assert_eq!(run(&mut i, r#"["a", "b"].map(&:upcase).join(",")"#), "A,B\n");
        assert_eq!(run(&mut i, r#""n=#{x}" if x > 3"#), "n=15\n");
        assert_eq!(run(&mut i, "-7 / 2"), "-4\n");
        assert_eq!(run(&mut i, "[3, 1, 2].reduce(:+)"), "6\n");
    }

    #[test]
    fn defs_and_kwargs() {
        let mut i = Interp::default();
        run(&mut i, "def greet(name, punct = \"!\", loud: false)\n  t = \"hi #{name}#{punct}\"\n  loud ? t.upcase : t\nend");
        assert_eq!(run(&mut i, "greet \"bo\", loud: true"), "HI BO!\n");
        let call = i.shell_call("greet", &["bo".into(), "--loud".into()]).unwrap();
        assert_eq!(run(&mut i, &call), "HI BO!\n");
        assert!(i.shell_call("greet", &["--nope".into()]).is_err());
    }

    #[test]
    fn env_globals() {
        let mut i = Interp::default();
        run(&mut i, r#"$RUSH_TEST_VAR = "foo""#);
        assert_eq!(std::env::var("RUSH_TEST_VAR").unwrap(), "foo");
        assert_eq!(run(&mut i, "$RUSH_TEST_VAR + \"!\""), "foo!\n");
    }

    #[test]
    fn shell_style_calls_quote_words_safely() {
        let mut i = Interp::default();
        run(&mut i, "def twice(a, tag: nil) = [a * 2, tag]");
        assert_eq!(i.shell_call("twice", &["4".into(), "--tag".into(), "#{exit}".into()]).unwrap(), "twice(4, tag: '#{exit}')");
        assert_eq!(i.shell_call("twice", &["007".into()]).unwrap(), "twice('007')");
        assert_eq!(i.shell_call("twice", &[r"it's\".into()]).unwrap(), r"twice('it\'s\\')");
    }

    #[test]
    fn next_ruby_stage_reads_printed_text() {
        let mut i = Interp::default();
        let mut pipe = crate::shell::memfd().unwrap();
        i.run("printf \"x\\ny\\n\"", None, Some(pipe.try_clone().unwrap()), Emit::Carry);
        pipe.rewind().unwrap();
        let mut out = crate::shell::memfd().unwrap();
        i.run("then { [it.size, it.first] }", Some(pipe), Some(out.try_clone().unwrap()), Emit::Lines);
        out.rewind().unwrap();
        assert_eq!(std::io::read_to_string(out).unwrap(), "2\nx\n");
    }

    #[test]
    fn needs_more_detects_open_constructs() {
        assert!(needs_more("def foo"));
        assert!(needs_more("[1,\n2"));
        assert!(!needs_more("puts 1"));
        assert!(!needs_more("puts )"));
    }

    #[test]
    fn env_file_dir_and_rest_args() {
        let mut i = Interp::default();
        assert_eq!(run(&mut i, r#"ENV["RUSH_ENV_TEST"] = "ok"; ENV["RUSH_ENV_TEST"]"#), "ok\n");
        assert_eq!(run(&mut i, r#"ENV.key?("RUSH_ENV_TEST")"#), "true\n");
        assert_eq!(run(&mut i, r#"ENV.delete("RUSH_ENV_TEST"); ENV.fetch("RUSH_ENV_TEST", "gone")"#), "gone\n");
        assert_eq!(run(&mut i, r#""a=b=c".split("=", 2).join("|")"#), "a|b=c\n");
        assert_eq!(run(&mut i, r#"def collect(first, *rest) = [first, rest.length, rest.join(",")]; collect("a", "b", "c")"#), "a\n2\nb,c\n");
        assert_eq!(i.shell_call("collect", &["x".into(), "--flag".into(), "y".into()]).unwrap(), "collect('x', '--flag', 'y')");
        assert_eq!(run(&mut i, r#"File.directory?("/")"#), "true\n");
        assert_eq!(run(&mut i, r#"File.exist?("/no/such/rush-file").to_s"#), "false\n");
        assert_eq!(run(&mut i, r#"Dir.pwd.empty?.to_s"#), "false\n");
    }
}
