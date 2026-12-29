# Blush

Blush embeds BrushX and loads its application settings from `blush.lua`.
BrushX handles shell parsing, execution, startup files, line editing, and history. Blush owns the Lua runtime and configures BrushX through its Rust APIs.

## Build and run

Install the Rust toolchain in `rust-toolchain.toml` and a C compiler. The build includes Lua 5.4 and uses BrushX crates from crates.io.

```sh
cargo build --locked
./target/debug/blush --config examples/blush.lua
./target/debug/blush --workspace
./target/debug/blush -c 'printf "%s\n" "$1"' blush example
```

When Blush reads commands from a terminal, it first looks for `~/.blush/blush.lua`. The fallback is `$XDG_CONFIG_HOME/blush/blush.lua`, or `~/.config/blush/blush.lua` when `XDG_CONFIG_HOME` is unset. On Windows it also checks `%APPDATA%\blush\blush.lua`. The [default configuration example](examples/blush.lua) groups the settings by feature and shows how to customize the prompt and input colors. Copy it to your configuration path or preview it with `--config`.

`-c`, script files, and input from a pipe use built-in Blush defaults unless you pass `--config FILE`. This also applies to `-i -c` and remote SSH commands. `--no-config` skips Lua configuration in a terminal. Errors in an explicitly selected file stop startup. Errors in a discovered file are reported and startup continues with defaults. For example, `require("theme")` can load `lua/theme.lua` or `theme.lua` relative to the entry file.

### Command workspace

On Linux, `--workspace` opens a single-column terminal workspace. Reedline handles Tab completion and editing. Each submission opens a card with its output, exit status, and elapsed time. Background output continues in the originating card. Press Ctrl-Z to suspend a foreground job, then run `fg` to take input back to the job's original terminal. Use Shift+PageUp and Shift+PageDown to scroll through previous cards.

The workspace holds a bounded transcript in memory. Shell process replacement with `exec PROGRAM` is available in the regular shell. In workspace mode, use `PROGRAM` to run it in a command card.

### Independent tasks on Linux

Submit a standalone executable to the per-user task service. Submission starts the service on demand and prints the task ID as soon as the task is queued. The service can run two tasks concurrently and starts queued tasks in submission order. It snapshots the submitting process's directory, environment, and argument vector. Each task has its own PTY for stdout and stderr and receives EOF on stdin.

```sh
id=$(blush --task submit -- cargo build)
blush --task list
blush --task status "$id"
blush --task logs "$id" --follow
blush --task wait "$id"
blush --task cancel "$id"
```

Use these commands from any Blush session or other shell under the same user. Closing the submitting terminal or a log follower leaves the task running. `wait` returns the task's exit status. To run shell syntax inside a task, pass an explicit shell such as `blush --task submit -- /bin/sh -c 'make && make test'`. Normal shell commands and `&` keep the current shell's job control.

The service keeps recent task records and output in memory. `logs` replays up to the latest 256 KiB of raw PTY output per task and reports when earlier bytes have expired. Run `blush --task serve` to host the service in the foreground, or `blush --task stop` to shut down an idle service. A service restart begins a fresh task history.

### Calling a Lua session with blua

Use the `blua` builtin inside an interactive Blush session. It runs a chunk in the current session VM and writes `print`, return values, and errors through the command's streams. For example, `builtin blua -e 'return require("blush").shell.env("PWD")'` reads the working directory captured at the start of the input round.

On Linux, the separate `blua` executable connects to a running session. Interactive Blush exports `BLUSH_SESSION_SOCKET` and `BLUSH_SESSION_ID` to its children. Use an explicit target when calling from an agent or another session.

```sh
blua sessions
blua --session ID info
blua --session ID -e 'return 2 + 2'
blua --session ID result REQUEST_ID
blua --session ID -e 'return arg[1]' --restart --wait -- hello
```

The client prints a request ID when it receives a queue acknowledgement. The chunk runs at the target's next input boundary. `--restart` requests an immediate new Reedline round and preserves the draft and cursor. `--wait` waits up to five seconds for a result. Use the builtin for an immediate evaluation from a command in that same session. The session socket accepts clients under the same effective UID, with access to the session's Lua VM.

### Input round state

An input round captures shell facts and uses one version of the editor settings, theme, and registered providers. Blush enables BrushX's `hosted-session` feature and opts into scalar snapshots for Lua reads and background queries. Configuration changes are visible in the next round. Bash continues to evaluate its own live state, so a Lua read after `cd` on the same command line still returns the round's starting directory. Environment reads capture scalar strings. Dynamic variables and arrays are outside that snapshot. Filesystem changes and updates to mutable Lua values held by a provider can be visible during a round. Bash programmable completion continues to run in the interpreter.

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

## Editor themes and input updates

`b.ui.theme.set(table)` replaces the user overrides. `theme.patch(table)` merges fields, and `theme.patch(path, value)` updates a group, role, or individual attribute. `theme.reset([path])` restores inheritance for the given path or the whole theme. Invalid fields and colors reject the entire update.

`theme.get([path])` reads the configured theme with Brush defaults applied. `theme.overrides([path])` reads just the explicit settings. Both return copies. `theme.describe()` lists role paths, field types, and backend support. Colors accept palette names, indices from 0 through 255, `#RRGGBB`, or `{r, g, b}` with named fields. Use `"default"` for the terminal's default color and `false` to explicitly turn off an attribute.

Each input round uses one theme snapshot. Reedline applies syntax, prompt, history suggestions and search matches, completion menu, visual selection, and input background roles. VT applies the syntax palette. Defining a theme before startup works with either editor, and only Reedline supports explicit restarts. Color output follows the backend's color setting.

The Reedline input background defaults to `#2b2f40`, with a `#363a50` header in both built-in presets. Custom RGB input backgrounds derive a contrasting tint for those headers. The input marker and continuation prompt share the input background. In the native terminal, submitted input keeps its background through the right margin or up to the right prompt, including continuation and wrapped rows. Palette colors follow the terminal palette. Set `b.ui.theme.patch("input.background", "default")` to use the terminal's own background, or pass a color to customize it. Override either built-in header background with `prompt.left.bg` and the continuation prompt with `prompt.continuation.bg`.

`b.ui.input.update(change, options)` edits the active Reedline draft. Pass a table with `text`, `cursor`, or both, or a function that receives the current `{ text, cursor }` and returns a change table. An empty string clears the text. A new text value places the cursor at the end unless `cursor` is supplied. The cursor is a zero-based UTF-8 byte offset. A callback can return `nil` to skip the update, which returns `nil, "skipped"`.

Pass `true` or `{ restart = true }` as the second argument to reopen the editor with the latest configuration, including its theme. Omit it or pass `false` to stay in the current round. An empty change table with restart enabled reopens the editor with the current draft. The callback runs synchronously on a copy of the draft. Its result targets the version it received, so an intervening edit or submission makes the request stale.

~~~lua
b.ui.input.update(function(draft)
    return { cursor = #draft.text }
end, { restart = true })
~~~

`b.ui.input.restart()` queues a new editing round that keeps the latest draft and cursor. `restart({ draft = "clear" })` starts with an empty draft. `restart({ draft = { text = "git status --short", cursor = 4 } })` replaces the draft and places the cursor after `git `. The optional cursor is a zero-based byte offset at a UTF-8 character boundary. It defaults to the end of the text and follows the current edit mode's cursor rules.

Clearing or replacing the draft through `restart()` requires the revision from when the request was queued. A new round takes the latest configuration and reuses the prepared Bash prompt. Any replacement stays in the editor until submitted. Both APIs return a ticket for a queued request, with `ticket:status()` reporting `"queued"`, `"applied"`, or `"stale"`. Immediate rejection returns `nil` and a reason such as `"not_editing"`, `"unsupported"`, `"stale"`, or `"busy"`.

`b.ui.input.bind(key, callback)` registers a fallback Alt or Control character key. Pass `nil` as the callback to remove it. Explicit Readline bindings and terminal controls keep precedence. The callback runs on the editing thread and can request a restart without waiting on its ticket.

`b.ui.input.capabilities()` returns the attached backend's host feature flags, including `right_prompt`, `live_display`, `editing`, `raw_submission`, `restore_draft`, `highlight_styles`, `completion`, `host_keys`, `host_key_sequences`, `restart_input`, and `input_presentation`. It returns `nil` before the backend attaches.

~~~lua
local b = require("blush")
local theme, input = b.ui.theme, b.ui.input

theme.set({ syntax = { comment = { fg = "#778899" } } })
input.bind({ key = "s", alt = true }, function()
    local italic = theme.get("syntax.comment.italic")
    theme.patch("syntax.comment", { italic = not italic })
    input.restart()
end)
~~~

## Prompt and highlight providers

`b.ui.prompt.set_provider(fn, options)` and `b.ui.highlight.set_provider(fn, options)` register synchronous callbacks for the next input round. Pass `nil` to unregister a provider. Returning `nil` from a callback keeps the default presentation. Both callbacks receive `ctx.terminal` and `ctx.reasons`, an array of entries with a `kind` field. `options.triggers` adds refresh reasons to the provider's defaults. Supported reasons are `input_started`, `input_changed`, `cursor_moved`, `preview_changed`, and `selection_changed`. If several changes are drawn together, the callback receives them in one context. Use `b.ui.input.update({}, true)` to open a round with newly registered callbacks and theme settings.

### Prompt

The prompt callback runs at input start and in response to a host-requested refresh. `ctx.default.left` is the original primary prompt before terminal integration, and `ctx.default.right` is the default right prompt. `ctx.default.continuation` is available once the shell has expanded PS2. The callback also receives `cwd`, `last_exit_status`, `last_command_duration_ms`, `jobs`, `session_id`, and `at_windows_virtual_root`. On Reedline, `text`, `cursor`, `selection`, and `preview` describe the current editor frame when available. A string replaces the left prompt. A table can independently replace `left`, `right`, `continuation`, and the compact `transient` prompt used when a submission is accepted.

`ctx.terminal` is a snapshot of the fields returned by `b.terminal.capabilities()`. Use `ctx.terminal.color` to respect the color setting and `ctx.terminal.columns` to fit content to the terminal. `ctx.round_time` is the local time at the start of the input round in `HH:MM:SS` format. `ctx.uses_builtin_prompt` indicates that Blush would otherwise show its classic prompt for this frame. The Lua examples check it before replacing the shell prompt, so a custom `PS1` keeps precedence.

`b.shell.original_prompt()` returns the same original text as `ctx.default.left`. The shell expands PS1 after `PROMPT_COMMAND` at the start of the Bash read. Prompt refreshes and editor restarts within that read reuse the result. Right prompt rendering depends on the backend.

```lua
local b = require("blush")
b.ui.prompt.set_provider(function(ctx)
    if ctx.at_windows_virtual_root then return "drives> " end
    if ctx.last_exit_status ~= 0 then
        return { right = "exit " .. ctx.last_exit_status }
    end
end)
```

### Module-based prompts

`blush-prompt` ships with Blush and loads as `require("blush.prompt")`. Rust detects projects, runs and caches probes, applies styles, and lays out the segments. Put the composition and any custom callbacks in your `blush.lua`.

Blush enables the classic two-line prompt automatically in interactive Reedline sessions that use the shell-initialized `PS1`. This includes Workspace and sessions started with `--no-config`. An explicit Lua prompt provider takes priority. Calling `b.ui.prompt.set_provider(nil)` clears the Lua override and resumes automatic selection. A provider that returns `nil` uses the shell's prompt for that render. The [example config](examples/blush.lua) implements both layouts in Lua. Set `prompt_style` to `"classic"` or `"detailed"` to choose one.

Pass either preset to `b.ui.prompt.set_provider`.

- `p.default()` uses a `# user @ host in path on git:branch` header with the time the input round opened, and a rose-colored `$` on the input line. A red `x` marks uncommitted Git changes. Local hosts are green and SSH hosts are light blue. The right side shows jobs, long command durations, and failure codes. On tighter terminals, the path and SSH host take priority over the clock and local identity. The full header stays in normal terminal scrollback. Workspace uses a compact marker on submitted command cards.
- `p.classic()` selects the automatic preset with a directory icon when available, a purple Git branch and compact status counts, and an input marker chosen by the symbol mode. The Git branch uses `` when the policy allows that glyph, with `git:` as the text fallback. Accepted submissions use the classic compact marker in both modes.

Both presets accept a `symbols` option. Use `p.default { symbols = "nerd", character = "›", transient = true }` to force Nerd Font symbols, use a chevron, and compact submitted prompts in a normal terminal. The Git branch is visible in every symbol mode.

At home, icon modes show a house and place the OS account name in the identity segment or beside the house. Text modes display `~`. Subdirectories keep a path such as `~/dev/blush`.

On Linux, mounted NFS, SMB, and SSHFS volumes get a network icon, and volumes backed by a directly identifiable USB device get a drive icon. These indicators take precedence at home and keep the path visible. Text modes use `[NFS]`, `[SMB]`, `[SSHFS]`, or `[USB]`. Blush checks mount points against the current shell's path, reads USB ancestry from sysfs, and updates the prompt when its background probes complete. A logical path through a symlink follows the mount information for that path, so use `cd -P` for classification by the physical path.

```lua
local b = require("blush")
local p = require("blush.prompt")

local options = {
    preset = "accent",
    palette = { directory = { fg = "#8ad6ff", bold = true } },
    left = {
        p.directory { max_parts = 3 },
        p.git(),
        p.status(),
        p.duration { min_ms = 500 },
        p.character(),
    },
    right = { p.python(), p.node(), p.rust(), p.go(), p.nix(), p.time() },
    continuation = "… ",
    transient = p.character(),
}
b.ui.prompt.set_provider(p.compose(options))
```

- `p.git { branch = true, status = true }` shows the branch or short detached commit, followed by nonzero staged `+`, modified `~`, untracked `?`, conflicted `!`, ahead and behind counts. `p.status { show_success = true }` also shows successful commands. Duration measures the time until the last interactive command returned control to the shell. `p.jobs()` counts running or stopped shell jobs at the start of the round.
- `p.python()`, `p.node()`, `p.rust()`, `p.go()`, and `p.nix()` detect project markers or environment variables. `p.ssh()`, `p.time { format = "%H:%M:%S", interval_ms = 1000 }`, `p.text { text = "…" }`, and `p.line_break()` add connection, time, literal text, and multiline layout.
- Set `when` on any module or profile. It accepts a boolean, a synchronous Lua predicate, or a table of `files`, `folders`, `extensions`, and `env` lists. Any matching entry satisfies the table. An optional `test = function(ctx) ... end` must also return true. The first matching entry in `profiles = { { when = ..., left = ..., right = ... } }` supplies that profile's layout. The top-level layout is the fallback.
- `p.custom { argv = { "tool", "--version" }, ttl_ms = 30000, timeout_ms = 1500, render = function(ctx, stdout) return "tool " .. stdout end }` runs `argv` in the background. Omit `render` to display its output directly, or omit `argv` for a Lua-only module. A renderer can return a string, a list of `{ text = "…", style = { fg = "cyan" } }` fragments, or `nil` to hide the module. Blush measures and hides the fragments as one segment. Keep Lua callbacks short.
- Use `preset = "plain"` for a plain base style, `palette` for per-module styles, or `style` for one segment. Set `separator_style` to style the gaps between segments. Lower `priority` values are hidden first when the terminal is narrow. `p.explain(options, ctx)` reports each evaluated module's state and any available reason, including a width-based omission. The returned table also includes the rendered prompt fields.
- Set `icon = true` on directory, Git, character, time, duration, SSH, or jobs modules to use the shared symbol catalog. Use `symbols` at the top level of `p.compose` to choose the symbol mode for those modules. Without `icon = true`, `p.git()` uses its usual `git:` label.

#### Structured prompt data

Use these values to choose which segments to display, order them, and assign styles in Lua.

| Call | Returned fields |
| --- | --- |
| `p.connection()` | `transport` (`local` or `ssh`) and `hostname` from the round snapshot. SSH also provides `ssh.tty`, `ssh.client`, and `ssh.server` when available. Endpoints have `address` and `port`. If only `SSH_CLIENT` supplies endpoint data, the server address is absent. Returns `nil` before an input round. |
| `p.location(opts)` | `path`, `short_path`, `home`, `at_home`, and `username` when at home. Pass `{ account = true }` to request the account name from any directory. `max_parts` controls `short_path`. Linux mount results add `volume`, `volume_type`, `filesystem`, and `mount_point`. The specific type distinguishes `usb`, `nfs`, `smb`, and `sshfs`. |
| `p.project(ctx)` | `path`, `readable`, `truncated`, and three sets keyed by name, `files`, `folders`, and `extensions`. The scan covers the current directory and up to 4,096 entries. Returns `nil` while the scan is pending. |
| `p.runtime_info(ctx, kind)` | Data for `python`, `node`, `rust`, `go`, or `nix`. The second return is `detected`, `pending`, or `not_detected`. Once detected, the table gives `kind`, `source`, and matching `files` and `extensions` for a project, or `environment` with `variable`, `value`, and `name`. `version_state` is `ready`, `pending`, `unavailable`, `unrecognized`, or `not_applicable`. `version` and `version_error` appear when available. |
| `p.git_status(ctx)` | `branch` and counts for `staged`, `modified`, `untracked`, `conflicts`, `ahead`, and `behind`. Returns `nil` while the result is pending or when Git status is unavailable. |

```lua
local p = require("blush.prompt")
local node = p.custom {
    render = function(ctx)
        local info = p.runtime_info(ctx, "node")
        if info and info.version then
            return { { text = "Node " }, { text = info.version, style = { fg = "green" } } }
        end
    end,
}
```

Git and version commands run outside the input path with time and output limits. Git refreshes on new input rounds, showing a recent cached result for the same directory while a new probe runs. Completed probes request a Reedline redraw of the round that requested them. Reedline supports right prompts and reevaluates the layout on resize.

### Terminal capabilities and symbols

`b.terminal.capabilities([symbol_mode])` returns the same shape as `ctx.terminal`. The optional mode selects which glyph policy to report for that call. `ctx.terminal` uses the session's automatic policy. Each call or prompt redraw receives a fresh Lua table with the current dimensions. Mutating the table affects the copy. For example, set `ctx.terminal.columns` before calling a composed renderer to constrain its layout.

| Fields | Meaning |
| --- | --- |
| `columns`, `rows`, `tty` | Terminal dimensions when available and whether Blush is attached to a terminal. |
| `backend`, `color`, `workspace` | Input backend, color setting, and whether the shell is in Workspace. |
| `name`, `term`, `program`, `layered` | Effective terminal name, `TERM`, `TERM_PROGRAM`, and whether SSH or a multiplexer sits between Blush and the terminal. |
| `locale`, `utf8` | Effective locale from the startup environment and whether it declares UTF-8. |
| `symbols.mode`, `symbols.source` | Selected glyph policy and the reason it was selected. |
| `glyphs.nerd_font`, `glyphs.emoji` | Each table provides `support` (`unknown`, `likely`, `supported`, or `unsupported`) and `source` (`unknown`, `terminal_default`, `fontconfig`, or `configured`). |

`require("blush.symbols")` exposes the same catalog to Lua scripts, including `home`, `folder`, `folder.open`, `drive.external`, `drive.network`, `file`, `file.document`, `git.branch`, `git.ahead`, `git.behind`, `prompt`, `warning`, and `error`.

```lua
local b = require("blush")
local s = require("blush.symbols")
local terminal = b.terminal.capabilities()
local home = s.get("home")
local folder = s.get("folder")
local branch_icon = s.get("git.branch") -- empty if the branch glyph is unavailable
local git_prefix = branch_icon ~= "" and branch_icon or "git:"
local folder_icon = s.icon("folder", "auto", true) -- nil if there is no icon for bold text
```

The available symbol modes are `auto`, `ascii`, `unicode`, `nerd`, and `emoji`. `auto` uses Nerd Font glyphs when coverage is declared, found in the Foot font configuration, or suggested by the bundled fonts in a direct WezTerm, Kitty, or Ghostty session. Otherwise it uses Unicode if the locale declares UTF-8, or ASCII. SSH and multiplexers suppress automatic font hints. Emoji remain opt-in.

On Linux, Blush recognizes a Foot ancestor even when `TERM=xterm-256color`. It checks Foot's configuration, including `include` files, normal and bold fonts, and font overrides visible on the terminal process's command line. `fc-match` runs in the background and requests a redraw when coverage is ready. Per-window overrides applied by a separate `footclient` may only be known to Foot itself.

`symbols.get(name[, mode])` returns a glyph or its text fallback. `symbols.icon(name[, mode[, bold]])` returns just the icon or `nil` so a Lua prompt can supply its own fallback. Leave the mode as `"auto"` to keep per-glyph detection. An explicit `"nerd"` mode or a positive Nerd Font declaration bypasses that filtering.

Use `b.terminal.set_glyph_support { nerd_font = false, emoji = true }` to declare the terminal profile's coverage. The call replaces both declarations. Pass `{}` to restore detection for both fields. Changes take effect at the next input round. A Nerd Font declaration affects automatic symbol selection, while Emoji remain an explicit symbol choice.

For configurations migrating from the previous interface, replace `ctx.width`, `ctx.color`, and `ctx.workspace` with `ctx.terminal.columns`, `ctx.terminal.color`, and `ctx.terminal.workspace`. Replace `symbols.capabilities(mode)` with `b.terminal.capabilities(mode)` and read the selected mode from the returned `symbols.mode` field.

### ANSI strings

`require("blush.ansi")` builds strings without writing to the terminal. `ansi.paint(text, style)` applies foreground (`fg`), background (`bg`), and attributes such as `bold`, `italic`, and `underline`, then resets the style. Colors accept palette names, indices from 0 to 255, `#RRGGBB`, or an `{ r, g, b }` table with named fields. `ansi.clear_to_eol` clears from the cursor to the right margin.

```lua
local ansi = require("blush.ansi")
local title = ansi.paint("Blush", { fg = "bright_magenta", bg = "#363a50", bold = true })
local fill_to_margin = ansi.paint(ansi.clear_to_eol, { bg = "#363a50" })
```

In a prompt callback, check `ctx.terminal.color` before adding ANSI styling. The [example config](examples/blush.lua) uses it to fill the header row and style the input and transient markers.

### Highlighting

The highlight callback runs in Reedline on input start and when the draft, cursor, or inline suggestion changes. `ctx.default.spans` contains the semantic spans used for the typed draft. Each has `start`, `stop`, and `kind`. Byte ranges are zero-based and half-open. If an inline suggestion is visible, `ctx.preview.edit` gives its `start`, `stop`, and inserted `text` in draft coordinates. `ctx.preview.text` is the prospective command, and `ctx.preview.spans` indexes that text. Completion menus use the separate `completion.*` theme roles.

`{ ast = true }` also adds `parse_status` and, for a complete program, `ast` to the draft context and its preview. The parse status can be `complete`, `incomplete`, or `invalid`. The AST is a tree of `kind` and optional `start`, `stop`, `children`, `name`, and `value` fields. It exposes lists, pipelines, commands, words, redirects, and compound command bodies. Semantic spans remain available while the command is incomplete.

Return a span array to style the typed draft, or return `{ draft = {...}, preview = {...} }` to also style the suggested suffix. Each span carries `start`, `stop`, and a `style` table using the same fields as the theme. Preview spans use prospective command coordinates and are clipped to the inserted portion. A style overlays the theme by field, so a foreground change preserves the suggestion's dimming. A callback error or invalid range falls back to the existing presentation.

```lua
b.ui.highlight.set_provider(function(ctx)
    for _, span in ipairs(ctx.default.spans) do
        if span.kind == "not_found_command" then
            return {{ start = span.start, stop = span.stop, style = { underline = true } }}
        end
    end
end)
```

The callback can retain ordinary Lua state between calls. It runs on the prompt path, so its execution time affects when the input line appears. Directory and exit status changes are available at the next prompt.

`b.shell.query({ "git", "branch", "--show-current" })` schedules a native command and returns the most recent cached result immediately. The first call returns `nil`. Results are keyed by the argument array, Brush's current directory, and exported string variables. Calls refresh the cache and share any matching query already in progress. The prompt reads completed results the next time its provider runs.

A completed query returns `success`, the byte strings `stdout` and `stderr`, and `code` for a normal exit or `signal` when Unix reports a terminating signal. A query failure such as a missing executable returns `success = false` and an `error` string. Blush launches the executable directly with EOF on stdin and captures both output streams. The cache holds up to 16 queries. Each query has a five-second deadline and a 64 KiB limit per output stream.

Keep native `os.execute()`, `io.popen()`, and direct terminal I/O out of configuration and prompt callbacks. These use Lua's native process and I/O behavior and can block input or write to Blush's standard streams. Use `b.shell.query()` for background queries whose results are read from Lua.

`b.shell.env("PS1")` reads the round's captured scalar string, including unexported variables and changes made by `PROMPT_COMMAND`. It returns `nil` for unset or uncaptured variables. Startup Lua reads variables before the shell's profiles and rc files run.
