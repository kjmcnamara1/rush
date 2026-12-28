# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

rush is an interactive shell written in Rust. Its language is a superset of Ruby (as xonsh is of Python), and its interactive defaults follow fish. Each line is either commands or Ruby, and the two can be mixed in pipes, `&&`/`||`, and Ruby blocks. rush evaluates a core subset of Ruby itself. Anything outside that subset reruns in a long-lived CRuby process.

## Commands

Tools and tasks are defined in `mise.toml`. Add new ones there. Crates go in `Cargo.toml`.

```sh
mise install                     # rust and ruby
mise run build                   # debug binary: target/debug/rush
mise run release                 # use for any timing
mise run install                 # to $PREFIX/bin, default ~/.local/bin
mise run test                    # unit tests (src/*.rs `mod tests`)
mise run test embeds_commands    # one test, by name substring
mise run lint                    # clippy

mise run run                     # interactive, only when stdin is a tty
mise run run -- -c 'ls | select { it.end_with?(".rs") } | wc -l'
mise run run -- script.rsh args # .rsh is rush syntax; .rb files are exec'd straight into `ruby`
```

`ruby` must be on `$PATH`. It is needed for CRuby fallbacks and for `.rb` files. `mise run` puts it there. A system C compiler is needed to link and to build ruby-prism.

To drive the interactive shell from a script, use a pty, and make the harness answer reedline's cursor-position query (`\x1b[6n` → reply `\x1b[<row>;<col>R`). Without that reply, hints and highlighting never render, which looks like a bug but isn't.

User docs are `README.md`, `docs/usage.md` and `docs/configuration.md`. Update them when behavior they describe changes.

Config is `~/.config/rush/config.rsh`. History is `~/.local/share/rush/history`.

## How a line runs

1. **Split** (`syntax.rs`). `statements` splits on top-level `;` and newlines, except inside an unfinished Ruby construct, so `def f; 1; end` stays whole. `and_or` splits on `&&`, `||` and a trailing `&`. `parse_pipeline` splits on `|`, then `classify` sorts each stage into `Cmd`, `Ruby`, `Func` (a Ruby method called shell-style: `deploy prod --force --region=eu`) or `Unknown`. Ruby names win, xonsh-style: keywords, locals, defined methods, and `KERNEL` names such as `puts`, `sleep` and `printf`. A stage is a command only if its first word isn't a Ruby name. A Ruby stage that doesn't parse on its own absorbs the pieces after it until it does (`each do |l| ... end`). When every stage is Ruby, `|` is Ruby's own operator, unless the next stage is a bare method call (`printf "x\n" | map { ... }`, `is_method_stage`).
2. **Execute** (`shell.rs`). `wire` creates the stdio for every stage before anything runs. External commands run as real processes. Ruby stages run one at a time inside rush, so output that feeds a *later* Ruby stage goes into a memfd rather than a pipe. Ruby-to-Ruby skips the pipe through `Emit::Carry`, but the next stage still sees lines of text (`line_stream`), so `map(&:to_i) | map { it.class }` gives `String`. If the stage printed anything, the next stage reads that text instead.
3. **Evaluate** (`ruby.rs`). Prism parses the source. The `Check` visitor decides whether the code is inside the native subset. If it isn't, or a native method returns `Flow::Unimplemented`, the line reruns in CRuby (`cruby.rs`).

`Interp` (in `ruby.rs`) is the whole shell. Shell state lives in `Interp.shell: shell::State`, and `shell.rs` is just more of `impl Interp`. That's because commands written inside Ruby blocks call back into the shell (`for f in files; echo $f; end`).

## Invariants that span files

- **Parse lifetimes.** `ruby::Source` owns a prism parse result, and its nodes are transmuted to `'static`. Anything that stores a node must also hold that node's `Rc<Source>`. Today those are `Ctx.src`, `Func.src` and `Proc::Block.src`. Keeping a node without its Rc is a use-after-free.
- **When CRuby may retry a line.** Only when `Interp.effects` didn't change and the line wrote no globals, so output is never duplicated. Any visible side effect must bump `effects`. Reading piped input isn't counted as an effect, because `Stream.seen` records the bytes read and `replay` feeds them to CRuby.
- **Commands inside Ruby.** `syntax::embed_commands` rewrites command lines that start a statement into `__rush_sh('line') {}`. Natively, `eval_call` intercepts that name and runs the line, with `$x` resolving to block locals (`Interp.scope`). In CRuby, the server's `__rush_sh` re-execs the rush binary (`RUSH_EXE`). It passes only literal locals, and the empty block exists so the server can capture the caller's binding. `Interp::parse` runs `ChunkNames` first, so locals and methods defined earlier in the same chunk classify correctly.
- **The CRuby server** (`cruby.rs`). This is one `ruby -e SERVER` process per shell, connected over a unix socket. Each request sends the stage's stdin, stdout and stderr fds via `SCM_RIGHTS` (`recv_io`). The request also carries rush's native defs and literal locals as a prelude. The reply returns status, literal locals (re-evaluated natively), the names of non-literal locals (stored as `Value::Foreign`, so later reads force a fallback), methods defined in CRuby with their parameters (used for `--flag` parsing in `shell_call`), `ENV`, and cwd. Objects and classes stay alive in the server between lines. A forked background job must call `forget_cruby` so it doesn't share the socket.
- **Piped input to Ruby** is a lazy `Value::Stream`. `map`, `select`, `reject`, `filter_map`, `take_while`, `first` and `each` stream, so `yes | first(3)` terminates. Every other method forces the stream into an Array.
- **Output modes** (`Emit`): `Echo` prints `=> value` and is used only at the interactive top level, never on the left of `&&`/`||`. `Lines` prints one line per element. `Quiet` prints nothing, and `Carry` hands the value's lines to the next Ruby stage. A stage that returns its own input (`| each { ... }`) isn't printed again. A Ruby value of `false` gives exit status 1, so `x > 3 && echo big` works.
- **Job control** (Ctrl-Z, `fg`/`bg`/`jobs`/`kill %N`) applies only to pipelines made entirely of external commands. Ruby stages run inside rush's own process and can't be stopped. `cmd &` forks the whole shell, so background Ruby works. Ctrl-C sets a flag that the evaluator's loops check (`check_interrupt`).
- **`$UPPER_CASE` globals are environment variables**, except Ruby's own (`RUBY_GLOBALS`). `$?` is the last status in both Ruby and command words.

- **Prompt.** `$RUSH_PROMPT` names a program called with starship's arguments (`repl::external_prompt`). It runs once per prompt, before `read_line`, because reedline calls the render methods on every repaint. `STARSHIP_SHELL` is `sh` because starship runs its `custom` modules with that shell.
- **Changing directory** goes through `shell::chdir`, which keeps `$PWD` and `$OLDPWD` true. Starship reads `$PWD`.

## Tests

Tests assert observable output. Ruby behavior goes through `Interp::run` with a memfd as stdout (see `ruby.rs` `tests::run`). Classification and splitting are tested in `syntax.rs`. Anything involving processes, the tty or CRuby is checked by running the binary.
