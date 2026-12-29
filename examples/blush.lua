-- Blush default configuration example.
-- Copy to ~/.blush/blush.lua or preview with blush --config examples/blush.lua.
local b = require("blush")
local ansi = require("blush.ansi")
local prompt = require("blush.prompt")
local symbols = require("blush.symbols")

-- Line editing ---------------------------------------------------------------

b.ui.enable_syntax_highlighting(true)
-- Enable to browse visible history suggestions with Up and Down.
b.ui.enable_history_suggestion_navigation(false)
-- Show each command once when navigating history.
b.ui.history_navigation_dedup("unique")

-- History file ---------------------------------------------------------------

b.history.enable_immediate_append(false)
-- Lock writers and replace the file atomically when rewriting history.
b.history.write_mode("locked_atomic_replace")
-- History sharing is automatic for interactive terminals in Bash mode.
-- b.history.enable_sharing(false)

-- Prompt and input appearance ------------------------------------------------

-- Choose "classic" for a compact header or "detailed" for identity and time.
local prompt_style = "classic"

local colors = {
    header = "#363a50",
    input = "#2b2f40",
}
local header_background = { bg = colors.header }

b.ui.theme.patch {
    -- Reedline uses this background for the full input rows and Bash PS2.
    input = { background = colors.input },
}

-- Use "nerd" to force Nerd Font glyphs, "emoji" to opt in, or "ascii" for text.
local symbol_mode = "auto"
-- Declare coverage if the terminal profile differs from auto detection.
-- b.terminal.set_glyph_support { nerd_font = true, emoji = false }

local function glyph_mode(ctx)
    return symbol_mode == "auto" and ctx.terminal.symbols.mode or symbol_mode
end

local function fill_header(header)
    -- Paint to the right margin without inserting spaces or moving the cursor.
    return header .. ansi.paint(ansi.clear_to_eol, header_background)
end

-- Classic prompt -------------------------------------------------------------

-- Compose the metadata row once. Blush fits the segments to the terminal and
-- redraws when background Git and directory probes finish.
local render_header = prompt.compose {
    preset = "plain",
    symbols = symbol_mode,
    separator_style = header_background,
    palette = {
        ssh = { fg = "bright_blue", bg = colors.header },
        directory = { fg = "cyan", bg = colors.header, bold = true },
        git = { fg = "magenta", bg = colors.header },
        jobs = header_background,
        duration = { fg = "yellow", bg = colors.header },
        status = { fg = "red", bg = colors.header },
    },
    left = {
        prompt.ssh { icon = true },
        -- The shared catalog supplies home, folder, and mounted-volume symbols.
        prompt.directory { icon = true },
        -- Keep the icon flush with the branch. Modes without it show git:main.
        prompt.git { icon = true, prefix_on_fallback = true },
    },
    right = {
        prompt.jobs { icon = true },
        prompt.duration { icon = true, min_ms = 1000 },
        prompt.status(),
    },
}

local function render_classic_prompt(ctx)
    local result = render_header(ctx)
    local failed = ctx.last_exit_status ~= 0
    local mode = glyph_mode(ctx)
    local input_marker = symbols.get("prompt", mode) .. " "
    local error_marker = symbols.get("prompt.error", mode) .. " "
    local marker = failed and error_marker or input_marker
    local header = result.left

    -- Use a compact, neutral marker for submitted commands.
    result.transient = input_marker
    if ctx.terminal.color then
        header = fill_header(header)
        marker = ansi.paint(marker, { fg = failed and "red" or "bright_magenta", bg = colors.input })
        result.transient = ansi.paint(input_marker, { fg = "bright_black", bg = colors.input })
    end

    result.left = header .. "\n" .. marker
    -- Leave continuation unset to keep the shell's expanded PS2.
    return result
end

-- Detailed prompt ------------------------------------------------------------

local detailed_marker = "$ "
local compact_width = 48
local keep_segment = 2147483647 -- Maximum module priority keeps the path visible.

local function fragment(text, foreground, bold)
    return { text = text, style = { fg = foreground, bold = bold } }
end

local function identity(ctx)
    if ctx.compact and not ctx.remote then return nil end

    local parts = {}
    local account = ctx.location.account
    local host = ctx.connection.hostname
    if account then parts[#parts + 1] = fragment(account, "cyan") end
    if host or ctx.remote then
        local prefix = account and " @ " or (ctx.remote and "@" or "")
        parts[#parts + 1] = fragment(prefix)
        parts[#parts + 1] = fragment(host or "ssh", ctx.remote and "bright_blue" or "green")
    end
    return parts
end

local network_labels = {
    nfs = "[NFS]",
    smb = "[SMB]",
    sshfs = "[SSHFS]",
}

local function directory_label(location, mode)
    local use_icons = mode == "nerd" or mode == "emoji"
    local path = location.short_path
    if location.volume == "external" then
        local prefix = use_icons and symbols.get("drive.external", mode) or "[USB]"
        return prefix .. " " .. path
    end
    if location.volume == "network" then
        local icon = symbols.get("drive.network", mode)
        local prefix = use_icons and icon or (network_labels[location.volume_type] or "[NET]")
        return prefix .. " " .. path
    end
    if not use_icons then return path end

    if location.at_home then
        local home = symbols.get("home", mode)
        -- The identity segment already shows the account on a wide terminal.
        if not location.account and location.username then return home .. " " .. location.username end
        return home
    end
    return symbols.get("folder", mode) .. " " .. path
end

local function detailed_git(ctx)
    -- The same asynchronous Git probe feeds both layouts. Return nil while it is pending.
    local git = prompt.git_status(ctx)
    if not git then return nil end

    local mode = glyph_mode(ctx)
    local parts = { fragment("on "), fragment("git:", "blue"), fragment(git.branch, "cyan") }
    if git.conflicts > 0 then
        parts[#parts + 1] = fragment(" conflict", "red")
    elseif git.staged + git.modified + git.untracked > 0 then
        parts[#parts + 1] = fragment(" x", "red")
    end
    if git.ahead > 0 then
        parts[#parts + 1] = fragment(" " .. symbols.get("git.ahead", mode) .. git.ahead, "bright_black")
    end
    if git.behind > 0 then
        parts[#parts + 1] = fragment(" " .. symbols.get("git.behind", mode) .. git.behind, "bright_black")
    end
    return parts
end

-- Each group keeps its own colors and drops as one unit when space runs out.
local render_detailed_header = prompt.compose {
    symbols = symbol_mode,
    separator_style = header_background,
    palette = {
        text = header_background,
        ssh = header_background,
        identity = header_background,
        directory = header_background,
        git = header_background,
        clock = header_background,
        jobs = header_background,
        duration = header_background,
        status = header_background,
    },
    left = {
        prompt.text { text = "#", style = { fg = "blue", bold = true } },
        prompt.custom {
            name = "ssh",
            priority = 90,
            when = function(ctx) return ctx.remote end,
            render = identity,
        },
        prompt.custom {
            name = "identity",
            priority = 60,
            when = function(ctx) return not ctx.remote end,
            render = identity,
        },
        prompt.custom {
            name = "directory",
            priority = keep_segment,
            render = function(ctx)
                local label = directory_label(ctx.location, glyph_mode(ctx))
                return { fragment("in "), fragment(label, "yellow", true) }
            end,
        },
        prompt.custom { name = "git", priority = 80, render = detailed_git },
        prompt.custom {
            name = "clock",
            priority = 0,
            render = function(ctx)
                if not ctx.compact and ctx.round_time then return "[" .. ctx.round_time .. "]" end
            end,
        },
    },
    right = {
        prompt.jobs { icon = true },
        prompt.duration { icon = true, min_ms = 1000 },
        prompt.status(),
    },
}

local function render_detailed_prompt(ctx)
    local terminal = ctx.terminal
    ctx.compact = terminal.columns ~= nil and terminal.columns < compact_width
    ctx.connection = prompt.connection() or { transport = "local" }
    ctx.remote = ctx.connection.transport == "ssh"
    ctx.location = prompt.location { account = not ctx.compact }

    local result = render_detailed_header(ctx)
    local marker = detailed_marker
    local header = result.left
    if terminal.color then
        header = fill_header(header)
        marker = ansi.paint(marker, { fg = "bright_red", bg = colors.input, bold = true })
    end
    result.left = header .. "\n" .. marker

    -- The terminal keeps the full header in scrollback. Workspace cards use a short marker.
    if terminal.workspace then
        result.transient = terminal.color
            and ansi.paint(detailed_marker, { fg = "bright_black", bg = colors.input })
            or detailed_marker
    end
    return result
end

local render_prompt = assert(({
    classic = render_classic_prompt,
    detailed = render_detailed_prompt,
})[prompt_style], "unknown prompt style: " .. prompt_style)

b.ui.prompt.set_provider(function(ctx)
    -- Use the same eligibility as the built-in prompt, including PS1 precedence.
    if not ctx.uses_builtin_prompt then return nil end
    return render_prompt(ctx)
end)

-- Shell hooks and terminal integration ---------------------------------------

b.shell.enable_precmd_preexec_hooks(false)
b.terminal.enable_shell_integration(false)

-- Windows path display -------------------------------------------------------

b.shell.windows.path_display_separator("/")
-- The virtual drive root is enabled outside sh and POSIX modes on Windows.
-- b.shell.windows.enable_virtual_drive_root(false)
