# Using rush

- [Commands or Ruby](#commands-or-ruby)
- [Variables](#variables)
- [Files and redirection](#files-and-redirection)
- [Pipes](#pipes)
- [Combining commands](#combining-commands)
- [Methods as commands](#methods-as-commands)
- [Commands inside Ruby](#commands-inside-ruby)
- [Background jobs](#background-jobs)
- [Scripts](#scripts)
- [Differences from other shells](#differences-from-other-shells)

## Commands or Ruby

rush looks at the first word of each line, and of each part of a pipe:

- If it is a Ruby name, the text is Ruby. That covers keywords, your variables and methods, and built-in methods such as `puts`.
- Otherwise it is a command.

```ruby
git status            # command
[3, 1, 2].sort        # Ruby
count = 5             # Ruby: a variable
```

**Ruby wins when a name is both.** `sleep`, `printf`, `puts` and `p` are Ruby methods. To run the program instead, use its path, as in `/usr/bin/printf`.

At the prompt, a Ruby result prints as `=> value`. An unfinished line, such as one ending in `{` or `&&`, continues on the next line.

## Variables

```ruby
name = "world"        # Ruby variable
$GREETING = "hello"   # environment variable, seen by programs
echo $GREETING $name
```

`$name` in a command finds both kinds. `${name}` works too. Single quotes keep text as it is.

To use a command's output as a value, write the backticks in Ruby:

```ruby
kernel = `uname`.strip
echo $kernel
```

Backticks and `$(...)` are not expanded inside commands, and neither is `#{...}`.

## Files and redirection

```ruby
ls > files.txt         # write
date >> log.txt        # append
sort < files.txt       # read
make 2> errors.txt     # errors only
make &> all.txt        # output and errors
make 2>&1 | less       # errors into the pipe
puts "hi" > hi.txt     # Ruby output too
```

`*.rs` and `~` expand in commands. `{a,b}` does not.

## Pipes

Commands and Ruby can be joined with `|` in any order. In a Ruby part, the piped lines act like an array of strings, and `it` is the current item:

```ruby
ls | map { it.upcase }
ls | select { it.end_with?(".rs") } | wc -l
ls | sort_by { it.size } | first(3)
ls | then { it.count }          # all lines at once
yes | first(2)                  # stops early
```

A result prints one item per line.

**Every `|` passes text.** Numbers become strings again in the next part, so do arithmetic within one part:

```ruby
seq 3 | then { it.map(&:to_i).sum }    # 6
```

**Programs win over some methods.** `ls | sort` runs the `sort` program. Use `ls | then { it.sort }` to be sure you get the method. Common ones to watch for are `sort`, `sum` and `count`.

## Combining commands

```ruby
make && ./app            # if it worked
make || echo failed      # if it failed
cd /tmp; ls              # one after the other
echo $?                  # exit status of the last command
```

Ruby conditions work too. Only `false` counts as failure. `nil` counts as success, because methods like `puts` return it:

```ruby
File.exist?("Makefile") && make
```

When both sides are Ruby, the line follows Ruby's own rules, so add parentheses: `false || puts("a")`.

## Methods as commands

Call any method you define like a program. Keyword arguments become flags:

```ruby
def deploy(env, region: "us", force: false)
  puts "#{env} #{region} #{force}"
end

deploy prod                         # prod us false
deploy prod --region eu --force     # prod eu true
deploy prod --region=eu             # prod eu false
deploy prod --no-force              # prod us false
deploy("prod", region: "eu")        # plain Ruby works too
```

- Numbers such as `5` and `1.5` arrive as numbers. Anything else, including `007`, arrives as a string.
- `--dry-run` sets `dry_run:`.
- `*rest` takes any number of arguments.
- An unknown flag is an error that lists the valid ones.

A method can read piped input:

```ruby
def shout = map { it.upcase }
ls | shout
```

To keep a method, put it in [`config.rsh`](configuration.md).

## Commands inside Ruby

A command can start any line inside a block, loop, condition or method. `$f` reads the Ruby variable `f`:

```ruby
for f in Dir["*.log"]; gzip $f; end

Dir["*.rs"].each { |f| wc -l $f }

if File.exist?("Cargo.toml")
  cargo build
end
```

## Background jobs

| Type | To |
|---|---|
| `make &` | run in the background |
| <kbd>Ctrl-Z</kbd> | pause the running command |
| `jobs` | list jobs |
| `fg`, `bg` | resume in the foreground or background |
| `kill %1` | end job 1 |
| `wait` | wait for all background jobs |

<kbd>Ctrl-Z</kbd> works only when every part of the line is a program. Leaving rush ends its jobs.

## Scripts

```sh
rush script.rsh one two     # run a rush script
rush -c 'ls | first(2)'      # run one line
echo 'puts 1 + 1' | rush     # read from a pipe
rush app.rb                  # same as: ruby app.rb
```

Files ending in `.rb` go straight to your real Ruby, so rush commands don't work in them. Name rush scripts `.rsh`. Arguments are in `ARGV`, as in Ruby; `$1` and `$@` are not set. A script that starts with `#!/usr/bin/env rush` can run without an extension.

To load a Ruby file into the current shell: `load "lib.rb"`.

## Differences from other shells

| Instead of | Use |
|---|---|
| `export FOO=1` | `$FOO = "1"` |
| `FOO=1 cmd` | `env FOO=1 cmd` |
| `x=$(cmd)` | `` x = `cmd`.strip `` |
| `alias gs='git status'` | `abbr gs git status` |
| `source file` | `load "file.rb"` |
| `cp a.{txt,bak}` | `cp a.txt a.bak` |
| `<<EOF` here-documents | `puts` with a Ruby string, piped or redirected |
| `exec cmd` | not supported |

Code that rush passes to your real Ruby starts a `ruby` process the first time, which adds a short delay once per session.
