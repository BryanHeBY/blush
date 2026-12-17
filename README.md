# Blush

Blush embeds BrushX and loads its application settings from `blush.lua`.
BrushX handles shell parsing, execution, startup files, line editing, and history. Blush owns the Lua runtime and configures BrushX through its Rust APIs.

## Build and run

Install the Rust toolchain in `rust-toolchain.toml` and a C compiler. The build includes Lua 5.4 and uses BrushX crates from crates.io.

```sh
cargo build --locked
./target/debug/blush --config examples/blush.lua
./target/debug/blush -c 'printf "%s\n" "$1"' blush example
```

When Blush reads commands from a terminal, it first looks for `~/.blush/blush.lua`. The fallback is `$XDG_CONFIG_HOME/blush/blush.lua`, or `~/.config/blush/blush.lua` when `XDG_CONFIG_HOME` is unset. On Windows it also checks `%APPDATA%\blush\blush.lua`. Copy [the example](examples/blush.lua) to the appropriate path.

`-c`, script files, and input from a pipe use built-in Blush defaults unless you pass `--config FILE`. This also applies to `-i -c` and remote SSH commands. `--no-config` skips Lua configuration in a terminal. Errors in an explicitly selected file stop startup. Errors in a discovered file are reported and startup continues with defaults. For example, `require("theme")` can load `lua/theme.lua` or `theme.lua` relative to the entry file.

## Settings

`blush.lua` runs at startup. Use `local b = require("blush")` to access the Rust-backed API. Call `enable_*()` to enable a feature or pass `false` to disable it. Read the configured value with the corresponding `*_enabled()` call, such as `b.ui.syntax_highlighting_enabled()`. Other options use zero arguments to read or one argument to set. Brush loads Bash startup files and Readline bindings.

| Lua option | Default | Behavior |
| --- | --- | --- |
| `b.ui.enable_syntax_highlighting` | `true` | Color input using Brush's shell highlighter. |
| `b.ui.enable_history_suggestion_navigation` | `false` | Browse visible history suggestions with Up and Down and accept with Right. |
| `b.ui.history_navigation_dedup` | `"unique"` | Keep one occurrence with `"unique"`, skip consecutive duplicates with `"adjacent"`, or skip them only during traversal with a nonempty prefix using `"prefix_adjacent"`. |
| `b.history.enable_immediate_append` | `false` | Append completed commands to the history file immediately. |
| `b.history.enable_sharing` | Interactive terminal in Bash mode | Import and append commands across sessions. |
| `b.history.write_mode` | `"locked_atomic_replace"` | Lock writers and atomically replace the file on rewrites with `"locked_atomic_replace"`, or write directly without a lock with `"unlocked_in_place"`. |
| `b.shell.enable_precmd_preexec_hooks` | `false` | Dispatch Bash shell functions in `precmd_functions` before each prompt and `preexec_functions` before an interactive command runs. |
| `b.terminal.enable_shell_integration` | `false` | Enable Brush's terminal shell integration. |
| `b.shell.windows.path_display_separator` | `"/"` | Use `"/"` or `"\\"` (one backslash) in Windows prompt paths and `pwd` output. |
| `b.shell.windows.enable_virtual_drive_root` | Enabled outside sh and POSIX modes | Expose Windows drive letters under a virtual root. |

`b.ui.enable_syntax_highlighting` can schedule a change for the next Reedline round when color is enabled. `b.history.write_mode` can also change at the next input boundary. Other option setters run during startup. Restart Blush to read changes from a configuration file.
