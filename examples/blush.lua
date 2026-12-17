-- Copy to ~/.blush/blush.lua or pass this file with --config.
local b = require("blush")

b.ui.enable_syntax_highlighting()
b.ui.enable_history_suggestion_navigation(false)
b.ui.history_navigation_dedup("unique")

b.history.enable_immediate_append(false)
-- Omit enable_sharing to use Brush's terminal-aware default.
b.history.write_mode("locked_atomic_replace")

b.shell.enable_precmd_preexec_hooks(false)
b.terminal.enable_shell_integration(false)

b.shell.windows.path_display_separator("/")
-- Omit enable_virtual_drive_root to follow Bash/POSIX mode.
-- b.shell.windows.enable_virtual_drive_root()

-- Reedline uses the two-line preset automatically with the stock PS1.
-- Select a preset explicitly to choose its symbols or override a custom PS1.
-- local prompt = require("blush.prompt")
-- b.ui.prompt.set_provider(prompt.default { symbols = "nerd" })
-- b.ui.prompt.set_provider(prompt.classic())
