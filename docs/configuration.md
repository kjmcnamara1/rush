# Configuring rush

rush reads one file when an interactive shell starts:

```
~/.config/rush/config.rsh
```

If `$XDG_CONFIG_HOME` is set, the file is `$XDG_CONFIG_HOME/rush/config.rsh`. The file doesn't exist until you create it, and rush works without it.

It holds the same things you can type at the prompt, both commands and Ruby. If a line fails, rush prints the error and carries on with the next one. Changes apply to the next rush you start. Scripts and `rush -c` don't read it.

## Example

```ruby
# Environment
$EDITOR = "nvim"
$PATH = "#{$HOME}/.local/bin:#{$PATH}"

# Prompt
$RUSH_PROMPT = "starship"

# Abbreviations
abbr gs git status --short
abbr gco git checkout

# Your own commands
def mkcd(dir)
  mkdir -p $dir
  cd $dir
end
```

## Environment variables

Globals in capitals are environment variables. Programs you start will see them.

```ruby
$EDITOR = "nvim"
$PATH = "/opt/tools/bin:#{$PATH}"
ENV.delete("DEBUG")               # unset
```

`export NAME=value` is not supported.

rush doesn't read other shells' startup files. If your terminal starts rush directly, set up here anything your old shell added to `$PATH`. For tools managed by mise:

```ruby
$PATH = "#{$HOME}/.local/share/mise/shims:#{$PATH}"
```

## Prompt

The built-in prompt shows the current directory, and the last exit status on the right when it isn't 0.

### Starship

Install [Starship](https://starship.rs), then add:

```ruby
$RUSH_PROMPT = "starship"
```

You don't need `starship init`. rush runs Starship before each prompt and passes it the exit status, how long the last line took, the number of background jobs and the terminal width. Left and right prompts both work.

- **Another Starship config:** set `$STARSHIP_CONFIG = "/path/to/starship.toml"`.
- **Starship not on your `PATH`:** use its full path as the value.
- **Back to the built-in prompt:** set `$RUSH_PROMPT = ""`. This also works at the prompt, for the current session.
- **If Starship can't run,** rush prints the reason and uses the built-in prompt.

Limits:

- Starship doesn't know rush, so its `shell` module shows `unknown_indicator`. To label rush, set it in `starship.toml`:

  ```toml
  [shell]
  unknown_indicator = "rush"
  ```

- Transient prompts, `continuation_prompt`, and the exit status of each command in a pipe (`pipestatus`) aren't supported.
- `custom` modules without their own `shell` setting run with `sh`.

## Abbreviations

An abbreviation expands when you press <kbd>Enter</kbd>, if it is the first word of the line.

```ruby
abbr gs git status --short    # add
abbr                          # list
abbr -e gs                    # remove
```

Abbreviations added at the prompt last until you exit. Put them in `config.rsh` to keep them.

rush has no shell-style `alias`. Use an abbreviation, or a method when you need logic.

## Files

| File | Purpose |
|---|---|
| `~/.config/rush/config.rsh` | Your configuration |
| `~/.local/share/rush/history` | Command history, the last 10,000 lines (`$XDG_DATA_HOME` is respected) |

Key bindings are Emacs-style (<kbd>Ctrl-A</kbd>, <kbd>Ctrl-E</kbd>, <kbd>Ctrl-W</kbd>). Key bindings and colors can't be configured yet.
