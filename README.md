<div align="center">

<img src="assets/rush.svg" alt="rush" width="128">

# rush

</div>

A fast interactive shell written in Rust. Its language is a superset of Ruby, and it works out of the box like fish.

```ruby
ls | select { it.end_with?(".rs") } | wc -l     # mix commands and Ruby
$EDITOR = "nvim"                                # environment variables
for f in Dir["*.log"]; gzip $f; end             # commands inside Ruby

def deploy(env, region: "us", force: false)     # methods take command-line flags
  puts "#{env} #{region} #{force}"
end
deploy prod --region=eu --force
```

rush runs common Ruby itself and hands everything else to your real `ruby`, so gems and the standard library work.

It is an early version (0.1.0) and has only been tested on Linux.

## Install

You need [mise](https://mise.jdx.dev) and a C compiler (gcc or clang). From a checkout of this repository:

```sh
mise trust
mise install        # Rust and Ruby, for building
mise run install    # builds rush into ~/.local/bin
```

To install somewhere else, set `PREFIX`: `PREFIX=/opt/rush mise run install`.

rush also needs `ruby` on your `PATH` when it runs. If you don't have one outside this folder:

```sh
mise use -g ruby@4.0
```

Then start it:

```sh
rush
```

If your shell can't find `rush`, add `~/.local/bin` to its `PATH`.

## First steps

- **Run commands** as in any shell: `git status`, `ls *.rs > files.txt`, `make && ./app`.
- **Type Ruby** at the same prompt: `2 ** 10` prints `=> 1024`.
- **Accept the grey suggestion** with <kbd>→</kbd>, complete with <kbd>Tab</kbd>, search history with <kbd>Ctrl-R</kbd>.
- **Leave** with `exit` or <kbd>Ctrl-D</kbd>.

A command name in red doesn't exist.

## Use your Starship prompt

Put this in `~/.config/rush/config.rsh` and start a new rush:

```ruby
$RUSH_PROMPT = "starship"
```

rush uses your existing `~/.config/starship.toml`.

## Make it your everyday shell

Set your terminal emulator to start rush, using its full path (for example `/home/you/.local/bin/rush`).

Don't use `chsh`. rush doesn't accept login-shell options such as `-l` or read `/etc/profile`, and other programs expect your login shell to understand `sh` syntax.

## Learn more

- [Usage](docs/usage.md): commands, Ruby, pipes, methods with flags, jobs, scripts, and what differs from other shells
- [Configuration](docs/configuration.md): the config file, prompt, abbreviations and environment
- `mise tasks` lists the development tasks. [AGENTS.md](AGENTS.md) explains the code.
