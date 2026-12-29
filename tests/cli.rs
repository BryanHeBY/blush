//! Exercises configuration discovery and shell invocation through the Blush binary.

use std::{fs, path::Path, process::Command};

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "freebsd"
))]
mod terminal {
    use std::{fs, path::Path, process::Command, time::Duration};

    use anyhow::Context as _;
    use expectrl::{Any, Expect as _, Session, session::OsSession};

    fn expect_frame(session: &mut OsSession, marker: &str) -> anyhow::Result<Vec<u8>> {
        let query = "\x1b[6n";
        loop {
            let matched = session
                .expect(Any(vec![marker, query]))
                .with_context(|| format!("waiting for {marker:?}"))?;
            if matched.get(0) == Some(marker.as_bytes()) {
                return Ok(matched.before().to_vec());
            }
            session.send("\x1b[1;1R")?;
        }
    }

    pub(super) fn expect_startup(mut command: Command, message: &str) -> anyhow::Result<()> {
        command.arg("--noediting");
        let mut session = Session::spawn(command)?;
        session.set_expect_timeout(Some(Duration::from_secs(5)));
        session.expect(message)?;
        session.send_line("exit")?;
        session.expect(expectrl::Eof)?;
        Ok(())
    }

    fn stock_prompt_command(home: &Path, startup: Option<&Path>) -> anyhow::Result<Command> {
        let directory = home.join("prompt-fixture");
        fs::create_dir_all(&directory)?;
        let mut command = Command::new(env!("CARGO_BIN_EXE_blush"));
        command
            .arg("--noprofile")
            .current_dir(directory)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("XDG_CONFIG_HOME", home)
            .env("HISTFILE", "")
            .env("TERM", "xterm-256color")
            .env_remove("BASH_ENV")
            .env_remove("NO_COLOR")
            .env_remove("PS1")
            .env_remove("PROMPT_COMMAND");
        if let Some(startup) = startup {
            command.arg("--rcfile").arg(startup);
        } else {
            command.arg("--norc");
        }
        Ok(command)
    }

    fn expect_plain_stock_prompt(mut command: Command) -> anyhow::Result<()> {
        command.arg("--noediting");
        let mut session = Session::spawn(command)?;
        session.set_expect_timeout(Some(Duration::from_secs(5)));
        let prompt = session.expect(expectrl::Regex(r" prompt-fixture\][#$] "))?;
        assert!(!prompt.before().contains(&0x1b));
        session.send_line("exit")?;
        session.expect(expectrl::Eof)?;
        Ok(())
    }

    #[test]
    fn stock_prompt_remains_colored_through_lua_passthrough() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let config = temp.path().join("prompt.lua");
        fs::write(
            &config,
            r#"
            local b = require("blush")
            assert(b.shell.env("PS1"):find([[\e[1;95m]], 1, true))
            b.ui.prompt.set_provider(function(ctx)
                assert(ctx.default.left:find("prompt-fixture", 1, true))
                assert(ctx.default.left:find("\027[1;95m", 1, true))
                assert(ctx.default.left == b.shell.original_prompt())
                return { left = ctx.default.left, right = "lua-passthrough-ok" }
            end)
            "#,
        )?;

        let mut command = stock_prompt_command(temp.path(), None)?;
        command.arg("--config").arg(config);
        let mut session = Session::spawn(command)?;
        session.set_expect_timeout(Some(Duration::from_secs(5)));
        expect_frame(&mut session, "\x1b[1;95m")?;
        expect_frame(&mut session, "lua-passthrough-ok")?;
        session.send_line("exit")?;
        session.expect(expectrl::Eof)?;
        Ok(())
    }

    #[test]
    fn stock_prompt_respects_color_controls_and_startup_ps1() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        for (term, no_color, args) in [
            ("dumb", None, &[][..]),
            ("xterm-256color", Some("1"), &[][..]),
            ("xterm-256color", None, &["--disable-color"][..]),
        ] {
            let mut command = stock_prompt_command(temp.path(), None)?;
            command.args(args).env("TERM", term);
            if let Some(no_color) = no_color {
                command.env("NO_COLOR", no_color);
            }
            expect_plain_stock_prompt(command)?;
        }

        let startup = temp.path().join("bashrc");
        fs::write(&startup, "PS1='[\\u@\\h \\W]\\$ '\n")?;
        expect_plain_stock_prompt(stock_prompt_command(temp.path(), Some(&startup))?)?;
        Ok(())
    }

    #[test]
    fn interactive_reedline_starts_with_the_classic_prompt_until_ps1_is_assigned()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let mut command = stock_prompt_command(temp.path(), None)?;
        command
            .args(["--no-config", "--disable-color"])
            .env("LC_ALL", "C")
            .env_remove("TERM_PROGRAM");
        let mut session = Session::spawn(command)?;
        session.set_expect_timeout(Some(Duration::from_secs(5)));
        expect_frame(&mut session, "~/prompt-fixture")?;
        expect_frame(&mut session, "> ")?;
        session.send_line(r"PS1='native:\W> '")?;
        expect_frame(&mut session, "native:prompt-fixture> ")?;
        session.send_line("exit")?;
        session.expect(expectrl::Eof)?;
        Ok(())
    }

    #[test]
    fn automatic_prompt_respects_explicit_ps1_from_startup_and_prompt_command() -> anyhow::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let startup = temp.path().join("bashrc");
        // This is the same value as the stock plain prompt, with explicit provenance.
        fs::write(&startup, "PS1='[\\u@\\h \\W]\\$ '\n")?;
        let from_startup = stock_prompt_command(temp.path(), Some(&startup))?;
        let mut from_hook = stock_prompt_command(temp.path(), None)?;
        from_hook.env("PROMPT_COMMAND", r"PS1='hook:\W> '");
        for (mut command, marker) in [
            (from_startup, " prompt-fixture]"),
            (from_hook, "hook:prompt-fixture> "),
        ] {
            command.args(["--no-config", "--disable-color"]);
            let mut session = Session::spawn(command)?;
            session.set_expect_timeout(Some(Duration::from_secs(5)));
            expect_frame(&mut session, marker)?;
            session.send_line("exit")?;
            session.expect(expectrl::Eof)?;
        }
        Ok(())
    }

    #[test]
    fn lua_prompt_example_paints_whole_header_and_respects_explicit_ps1() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/blush.lua");
        let detailed = temp.path().join("detailed.lua");
        fs::write(
            &detailed,
            fs::read_to_string(&example)?.replace(
                "local prompt_style = \"classic\"",
                "local prompt_style = \"detailed\"",
            ),
        )?;
        for (config, marker) in [(example, "> "), (detailed, "$ ")] {
            let mut command = stock_prompt_command(temp.path(), None)?;
            command
                .arg("--config")
                .arg(config)
                .env("LC_ALL", "C")
                .env_remove("TERM_PROGRAM");
            let mut session = Session::spawn(command)?;
            session.set_expect_timeout(Some(Duration::from_secs(5)));
            let header = expect_frame(&mut session, "~/prompt-fixture")?;
            assert!(String::from_utf8_lossy(&header).contains("48;2;54;58;80"));
            expect_frame(&mut session, "\x1b[48;2;54;58;80m\x1b[K")?;
            let input = expect_frame(&mut session, marker)?;
            assert!(String::from_utf8_lossy(&input).contains("48;2;43;47;64"));

            session.send_line(r"PS1='sample:\W> '")?;
            expect_frame(&mut session, "sample:prompt-fixture> ")?;
            session.send_line("exit")?;
            session.expect(expectrl::Eof)?;
        }
        Ok(())
    }

    #[test]
    fn detailed_lua_prompt_shows_git_and_keeps_ssh_identity_on_narrow_terminals()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/blush.lua");
        let source = fs::read_to_string(example)?;
        let config = temp.path().join("detailed.lua");
        fs::write(
            &config,
            source
                .replace(
                    "local prompt_style = \"classic\"",
                    "local prompt_style = \"detailed\"",
                )
                .replace(
                    "return render_prompt(ctx)",
                    r#"ctx.terminal.columns = tonumber(os.getenv("PROMPT_WIDTH"))
    local connection = prompt.connection()
    assert(connection.transport == "ssh" and connection.hostname == "buildbox")
    assert(connection.ssh.tty == "/dev/pts/example")
    assert(connection.ssh.client.address == "2001:db8::1" and connection.ssh.client.port == 12000)
    assert(connection.ssh.server.port == 22)
    local server_address = ctx.terminal.columns == 120 and "2001:db8::2" or nil
    assert(connection.ssh.server.address == server_address)
    assert(ctx.terminal.backend == "reedline" and ctx.terminal.color == false)
    return render_prompt(ctx)"#,
                ),
        )?;
        let startup = temp.path().join("ssh.rc");
        fs::write(&startup, "HOSTNAME=buildbox\n")?;
        let repository = temp.path().join("prompt-fixture");
        fs::create_dir(&repository)?;
        assert!(
            Command::new("git")
                .args(["init", "--quiet", "--initial-branch=main"])
                .current_dir(&repository)
                .status()?
                .success()
        );
        fs::write(repository.join("untracked"), "")?;

        let account = whoami::username()?;
        let wide = format!("# {account} @ buildbox in ~/prompt-fixture on git:main x [");
        let narrow = "# @buildbox in ~/prompt-fixture on git:main x";
        for (width, header) in [("120", wide.as_str()), ("47", narrow)] {
            let mut command = stock_prompt_command(temp.path(), Some(&startup))?;
            command
                .arg("--config")
                .arg(&config)
                .arg("--disable-color")
                .env("SSH_TTY", "/dev/pts/example")
                .env("SSH_CLIENT", "2001:db8::1 12000 22")
                .env(
                    "SSH_CONNECTION",
                    if width == "120" {
                        "2001:db8::1 12000 2001:db8::2 22"
                    } else {
                        "2001:db8::1 invalid-port 2001:db8::2 22"
                    },
                )
                .env("PROMPT_WIDTH", width);
            let mut session = Session::spawn(command)?;
            session.set_expect_timeout(Some(Duration::from_secs(5)));
            expect_frame(&mut session, header)?;
            if width == "120" {
                session.expect(expectrl::Regex(r"\d{2}:\d{2}:\d{2}\]"))?;
            }
            let marker = expect_frame(&mut session, "$ ")?;
            if width == "47" {
                let has_clock = marker.windows(4).any(|bytes| {
                    bytes[0] == b'['
                        && bytes[1].is_ascii_digit()
                        && bytes[2].is_ascii_digit()
                        && bytes[3] == b':'
                });
                assert!(!has_clock, "{:?}", String::from_utf8_lossy(&marker));
            }
            session.send_line("exit")?;
            session.expect(expectrl::Eof)?;
        }
        Ok(())
    }

    #[test]
    fn native_reedline_compacts_the_prompt_only_after_submission() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let config = temp.path().join("prompt.lua");
        fs::write(
            &config,
            r#"
local p = require("blush.prompt")
require("blush").ui.prompt.set_provider(p.compose {
    preset = "plain",
    left = "active-prompt> ",
    transient = "submitted-prompt> ",
})
"#,
        )?;
        let mut command = stock_prompt_command(temp.path(), None)?;
        command.arg("--config").arg(config).arg("--disable-color");
        let mut session = Session::spawn(command)?;
        session.set_expect_timeout(Some(Duration::from_secs(5)));
        expect_frame(&mut session, "active-prompt> ")?;
        session.send("echo native-test")?;
        expect_frame(&mut session, "native-test")?;
        session.send("\r")?;
        expect_frame(&mut session, "submitted-prompt> echo native-test")?;
        expect_frame(&mut session, "active-prompt> ")?;
        session.send_line("exit")?;
        session.expect(expectrl::Eof)?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_reedline_keeps_the_background_of_submitted_input_rows() -> anyhow::Result<()> {
        fn read_screen(
            session: &mut OsSession,
            terminal: &mut vt100::Parser,
            marker: &str,
        ) -> anyhow::Result<()> {
            let cursor_query = "\x1b[6n";
            loop {
                let matched = session
                    .expect(Any(vec![marker, cursor_query]))
                    .with_context(|| format!("waiting for {marker:?}"))?;
                terminal.process(matched.as_bytes());
                if matched.get(0) == Some(marker.as_bytes()) {
                    return Ok(());
                }
                let (row, column) = terminal.screen().cursor_position();
                session.send(format!("\x1b[{};{}R", row + 1, column + 1))?;
            }
        }

        const ROWS: u16 = 16;
        const COLS: u16 = 60;
        const OUTPUT: &str = "BLUSH_REVIEW_OUTPUT";
        for (transient, submitted_prompt) in
            [("nil", "ready> echo"), ("\"saved> \"", "saved> echo")]
        {
            let home = tempfile::tempdir()?;
            let config = home.path().join("prompt.lua");
            fs::write(
                &config,
                format!(
                    r##"
local b = require("blush")
b.ui.theme.patch("input.background", "#010203")
b.ui.prompt.set_provider(function()
    return {{ left = "ready> ", transient = {transient} }}
end)
"##
                ),
            )?;
            let inputrc = home.path().join("inputrc");
            fs::write(&inputrc, "set horizontal-scroll-mode off\n")?;
            let mut command = stock_prompt_command(home.path(), None)?;
            command
                .arg("--config")
                .arg(config)
                .env("INPUTRC", inputrc)
                .env("XDG_RUNTIME_DIR", home.path());
            let mut session = Session::spawn(command)?;
            session.get_process_mut().set_window_size(COLS, ROWS)?;
            session.set_expect_timeout(Some(Duration::from_secs(5)));
            let mut terminal = vt100::Parser::new(ROWS.try_into()?, COLS.try_into()?, 0);
            read_screen(&mut session, &mut terminal, "ready>")?;

            // Paste a continuation that wraps. The output marker occurs only after execution.
            session.send(format!(
                "\x1b[200~echo BLUSH_\"\"REVIEW_OUTPUT\n: {}\x1b[201~\r",
                "x".repeat(usize::from(COLS) + 10)
            ))?;
            read_screen(&mut session, &mut terminal, OUTPUT)?;
            let screen = terminal.screen();
            let rows: Vec<_> = screen.rows(0, COLS).collect();
            let first: u16 = rows
                .iter()
                .position(|text| text.starts_with(submitted_prompt))
                .with_context(|| format!("missing submitted prompt in {rows:?}"))?
                .try_into()?;
            let output: u16 = rows
                .iter()
                .position(|text| text == OUTPUT)
                .context("missing command output")?
                .try_into()?;
            assert_eq!(output, first + 3, "{rows:?}");
            for row in first..output {
                assert_eq!(
                    screen.cell(row, COLS - 1).unwrap().bgcolor(),
                    vt100::Color::Rgb(1, 2, 3),
                    "submitted row {row} in {rows:?}"
                );
            }
            assert_eq!(
                screen.cell(output, 0).unwrap().bgcolor(),
                vt100::Color::Default
            );
            read_screen(&mut session, &mut terminal, "ready>")?;
            session.send_line("exit")?;
            session.expect(expectrl::Eof)?;
        }
        Ok(())
    }

    #[test]
    fn chained_external_command_keeps_its_color_after_submission() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let config = temp.path().join("highlight.lua");
        fs::write(
            &config,
            r##"
local b = require("blush")
b.ui.theme.patch("syntax.external_command.fg", "#010203")
b.ui.prompt.set_provider(function()
    return { left = "active> ", transient = "submitted> " }
end)
"##,
        )?;
        let mut command = stock_prompt_command(temp.path(), None)?;
        command.arg("--config").arg(config).env_remove("INPUTRC");
        let mut session = Session::spawn(command)?;
        session.set_expect_timeout(Some(Duration::from_secs(5)));
        expect_frame(&mut session, "active> ")?;
        session.send("sleep 0; git --version")?;
        let edited = expect_frame(&mut session, "--version")?;
        let colored_git = b"38;2;1;2;3mgit";
        let has_git_color =
            |frame: &[u8]| frame.windows(colored_git.len()).any(|w| w == colored_git);
        assert!(
            has_git_color(&edited),
            "{:?}",
            String::from_utf8_lossy(&edited)
        );
        session.send("\r")?;
        expect_frame(&mut session, "submitted> ")?;
        let submitted = expect_frame(&mut session, "git version ")?;
        assert!(
            has_git_color(&submitted),
            "{:?}",
            String::from_utf8_lossy(&submitted)
        );
        expect_frame(&mut session, "active> ")?;
        session.send_line("exit")?;
        session.expect(expectrl::Eof)?;
        Ok(())
    }

    #[test]
    fn classic_home_prompt_uses_the_same_directory_label_locally_and_over_ssh() -> anyhow::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let config = temp.path().join("home.lua");
        fs::write(
            &config,
            r#"
local p = require("blush.prompt")
local provider = p.classic { symbols = os.getenv("PROMPT_SYMBOLS") }
require("blush").ui.prompt.set_provider(function(ctx)
    local location = assert(p.location())
    assert(location.path == ctx.cwd)
    assert(location.at_home == (ctx.cwd == os.getenv("HOME")))
    return provider(ctx)
end)
"#,
        )?;
        let user = whoami::username()?;
        let startup = temp.path().join("ssh.rc");
        fs::write(&startup, "HOSTNAME=buildbox\n")?;
        let home_label = format!("\u{f015} {user}");
        let remote_label = format!("\u{f120} buildbox {home_label}");
        for (mode, remote, expected, subdir) in [
            (
                "nerd",
                false,
                home_label.as_str(),
                "\u{f07b} ~/prompt-fixture",
            ),
            (
                "nerd",
                true,
                remote_label.as_str(),
                "\u{f07b} ~/prompt-fixture",
            ),
            ("ascii", false, "~", "~/prompt-fixture"),
        ] {
            let mut command =
                stock_prompt_command(temp.path(), remote.then_some(startup.as_path()))?;
            command
                .current_dir(temp.path())
                .arg("--config")
                .arg(&config)
                .arg("--disable-color")
                .env("PROMPT_SYMBOLS", mode)
                .env("USER", "unreliable-user-variable")
                .env("LOGNAME", "unreliable-user-variable");
            for name in ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"] {
                command.env_remove(name);
            }
            if remote {
                command.env("SSH_CONNECTION", "192.0.2.1 12000 192.0.2.2 22");
            }
            let mut session = Session::spawn(command)?;
            session.set_expect_timeout(Some(Duration::from_secs(5)));
            expect_frame(&mut session, expected)?;
            session.send_line("cd prompt-fixture")?;
            expect_frame(&mut session, subdir)?;
            session.send_line("exit")?;
            session.expect(expectrl::Eof)?;
        }
        Ok(())
    }

    #[test]
    fn default_prompt_marks_the_ssh_hostname_in_light_blue() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let config = temp.path().join("prompt.lua");
        fs::write(
            &config,
            r#"
local p = require("blush.prompt")
require("blush").ui.prompt.set_provider(p.default { symbols = "ascii" })
"#,
        )?;
        let startup = temp.path().join("ssh.rc");
        fs::write(&startup, "HOSTNAME=buildbox\n")?;
        for (remote, color) in [(false, 32), (true, 94)] {
            let mut command = stock_prompt_command(temp.path(), Some(&startup))?;
            command
                .arg("--config")
                .arg(&config)
                .env("LC_ALL", "C")
                .env_remove("TERM_PROGRAM")
                .env_remove("SSH_TTY")
                .env_remove("SSH_CLIENT")
                .env_remove("SSH_CONNECTION");
            if remote {
                command.env("SSH_CONNECTION", "192.0.2.1 12000 192.0.2.2 22");
            }
            let mut session = Session::spawn(command)?;
            session.set_expect_timeout(Some(Duration::from_secs(5)));
            expect_frame(
                &mut session,
                &format!("\x1b[48;2;54;58;80;{color}mbuildbox"),
            )?;
            expect_frame(&mut session, "\x1b[1;48;2;54;58;80;33m~/prompt-fixture")?;
            expect_frame(&mut session, "\x1b[48;2;54;58;80m\x1b[K")?;
            expect_frame(&mut session, "\x1b[1;48;2;43;47;64;91m$ ")?;
            session.send_line("exit")?;
            session.expect(expectrl::Eof)?;
        }
        Ok(())
    }

    #[test]
    fn default_prompt_marks_git_changes_with_a_red_x() -> anyhow::Result<()> {
        use unicode_width::UnicodeWidthStr as _;

        let temp = tempfile::tempdir()?;
        let startup = temp.path().join("host.rc");
        fs::write(&startup, "HOSTNAME=buildbox\n")?;
        let config = temp.path().join("narrow.lua");
        fs::write(
            &config,
            r#"
local p = require("blush.prompt")
local provider = p.default { symbols = "ascii" }
require("blush").ui.prompt.set_provider(function(ctx)
    ctx.terminal.columns = tonumber(os.getenv("PROMPT_WIDTH"))
    return provider(ctx)
end)
"#,
        )?;
        let repository = temp.path().join("prompt-fixture");
        fs::create_dir(&repository)?;
        assert!(
            Command::new("git")
                .args(["init", "--quiet", "--initial-branch=main"])
                .current_dir(&repository)
                .status()?
                .success()
        );
        fs::write(repository.join("untracked"), "")?;

        let user = whoami::username()?;
        let header = format!("# {user} @ buildbox in ~/prompt-fixture on git:main x");
        let width = header.width() + " [00:00:00] ".len();
        for (columns, color, marker) in [
            (width, false, format!("{header} [")),
            (120, true, "\x1b[48;2;54;58;80;31m x\x1b[0m".into()),
        ] {
            let mut command = stock_prompt_command(temp.path(), Some(&startup))?;
            command
                .arg("--config")
                .arg(&config)
                .env("PROMPT_WIDTH", columns.to_string());
            if !color {
                command.arg("--disable-color");
            }
            let mut session = Session::spawn(command)?;
            session.set_expect_timeout(Some(Duration::from_secs(5)));
            expect_frame(&mut session, &marker)?;
            session.expect(expectrl::Regex(r"\d{2}:\d{2}:\d{2}\]"))?;
            session.send_line("exit")?;
            session.expect(expectrl::Eof)?;
        }
        Ok(())
    }

    #[test]
    fn prompt_symbols_follow_the_terminal_and_keep_the_branch_on_fallback() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let config = temp.path().join("icons.lua");
        fs::write(
            &config,
            r#"
local b = require("blush")
local symbols = require("blush.symbols")
local p = require("blush.prompt")
assert(symbols.get("file.document", "emoji") == "📄")
assert(symbols.get("home", "ascii") == "~")
local terminal = b.terminal.capabilities()
assert(terminal.symbols.mode == os.getenv("EXPECTED_SYMBOLS"))
assert(terminal.glyphs.nerd_font.support == (terminal.layered and "unknown" or "likely"))
assert(terminal.glyphs.emoji.support == "unknown")
local render = p.classic()
b.ui.prompt.set_provider(function(ctx)
    local terminal = b.terminal.capabilities()
    assert(ctx.terminal.backend == terminal.backend)
    assert(ctx.terminal.symbols.mode == terminal.symbols.mode)
    assert(ctx.terminal.glyphs.nerd_font.support == terminal.glyphs.nerd_font.support)
    return render(ctx)
end)
"#,
        )?;
        for (term, mode, locale, branch) in [
            ("xterm-256color", "nerd", "en_US.UTF-8", "visible-branch"),
            (
                "tmux-256color",
                "unicode",
                "en_US.UTF-8",
                "git:visible-branch",
            ),
            ("tmux-256color", "ascii", "C", "git:visible-branch"),
        ] {
            let mut command = stock_prompt_command(temp.path(), None)?;
            let repository = command.get_current_dir().unwrap();
            if !repository.join(".git").exists() {
                assert!(
                    Command::new("git")
                        .args(["init", "--quiet", "--initial-branch=visible-branch"])
                        .current_dir(repository)
                        .status()?
                        .success()
                );
            }
            command
                .arg("--config")
                .arg(&config)
                .env("TERM", term)
                .env("TERM_PROGRAM", "WezTerm")
                .env("LANG", locale)
                .env("EXPECTED_SYMBOLS", mode);
            if mode != "ascii" {
                command.arg("--disable-color");
            }
            for name in [
                "TMUX",
                "STY",
                "SSH_CONNECTION",
                "SSH_CLIENT",
                "SSH_TTY",
                "LC_ALL",
                "LC_CTYPE",
            ] {
                command.env_remove(name);
            }
            let mut session = Session::spawn(command)?;
            session.set_expect_timeout(Some(Duration::from_secs(5)));
            let expected = match mode {
                "nerd" => format!("\u{f07b} ~/prompt-fixture {branch}"),
                "ascii" => format!(";35m{branch}"),
                _ => format!("~/prompt-fixture {branch}"),
            };
            expect_frame(&mut session, &expected)?;
            if mode == "nerd" {
                session.send_line(concat!(
                    "blua -e 'local t = require(\"blush\").terminal; ",
                    "t.set_glyph_support { nerd_font = false, emoji = true }; ",
                    "assert(t.capabilities().symbols.mode == \"nerd\"); ",
                    "print(\"glyph-\" .. \"queued\")'",
                ))?;
                expect_frame(&mut session, "glyph-queued")?;
                expect_frame(&mut session, "git:visible-branch")?;
                session.send_line(concat!(
                    "blua -e 'local t = require(\"blush\").terminal; ",
                    "local c = t.capabilities(\"emoji\"); ",
                    "assert(c.symbols.mode == \"emoji\"); ",
                    "assert(c.glyphs.nerd_font.support == \"unsupported\"); ",
                    "assert(c.glyphs.emoji.support == \"supported\"); ",
                    "t.set_glyph_support {}; print(\"glyph-\" .. \"reset\")'",
                ))?;
                expect_frame(&mut session, "glyph-reset")?;
                expect_frame(&mut session, &expected)?;
            }
            session.send_line("exit")?;
            session.expect(expectrl::Eof)?;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn foot_launch_fixture() -> anyhow::Result<()> {
        if let Some(config) = std::env::var_os("BLUSH_TEST_FOOT_CONFIG") {
            let status = Command::new(env!("CARGO_BIN_EXE_blush"))
                .args(["--noprofile", "--norc", "--disable-color", "--config"])
                .arg(config)
                .status()?;
            assert!(status.success());
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn omarchy_foot_detects_glyphs_with_generic_term_and_redraws() -> anyhow::Result<()> {
        use std::{env, os::unix::fs::PermissionsExt as _};

        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let bin = home.join("bin");
        let repository = home.join("dev/blush");
        fs::create_dir(&bin)?;
        fs::create_dir_all(&repository)?;
        fs::create_dir(home.join("foot"))?;
        fs::write(
            home.join("foot/foot.ini"),
            "[main]\ninclude=~/theme.ini\nterm=xterm-256color\nfont=JetBrainsMono Nerd Font:size=9\nfont-bold=Test Bold:size=9\n",
        )?;
        fs::write(home.join("theme.ini"), "[main]\nfont=Older Theme Font\n")?;
        let matcher = bin.join("fc-match");
        fs::write(
            &matcher,
            r#"#!/bin/sh
while [ ! -f "$HOME/font-probe-ready" ]; do sleep 0.02; done
for pattern do :; done
case "$pattern" in
    'JetBrainsMono Nerd Font:size=9') printf 'e0a0 f015 f07b' ;;
    'Test Bold:size=9') printf 'f015' ;;
    *) exit 1 ;;
esac
"#,
        )?;
        fs::set_permissions(&matcher, fs::Permissions::from_mode(0o755))?;
        // Keep a real process named foot in the PTY's ancestry. It runs the
        // fixture above so the test needs neither Wayland nor a GUI terminal.
        let foot = bin.join("foot");
        fs::copy(env::current_exe()?, &foot)?;
        assert!(
            Command::new("git")
                .args(["init", "--quiet", "--initial-branch=dev"])
                .current_dir(&repository)
                .status()?
                .success()
        );
        let config = home.join("blush.lua");
        fs::write(
            &config,
            r#"
local b = require("blush")
local p = require("blush.prompt")
assert(b.terminal.capabilities().name == "foot")
b.ui.prompt.set_provider(p.classic())
"#,
        )?;
        let inherited = env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
        let path = env::join_paths(std::iter::once(bin).chain(env::split_paths(&inherited)))?;
        let mut command = Command::new(foot);
        command
            .args(["--exact", "terminal::foot_launch_fixture", "--nocapture"])
            .current_dir(repository)
            .env("BLUSH_TEST_FOOT_CONFIG", config)
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home)
            .env("XDG_RUNTIME_DIR", home)
            .env("HISTFILE", "")
            .env("TERM", "xterm-256color")
            .env("LC_ALL", "C.UTF-8")
            .env("PATH", path);
        for key in [
            "TERM_PROGRAM",
            "KITTY_WINDOW_ID",
            "GHOSTTY_RESOURCES_DIR",
            "TMUX",
            "STY",
            "SSH_CONNECTION",
            "SSH_CLIENT",
            "SSH_TTY",
            "PS1",
            "PROMPT_COMMAND",
            "BASH_ENV",
            "INPUTRC",
        ] {
            command.env_remove(key);
        }
        let mut session = Session::spawn(command)?;
        session.set_expect_timeout(Some(Duration::from_secs(5)));
        expect_frame(&mut session, "~/dev/blush git:dev")?;
        fs::write(home.join("font-probe-ready"), "")?;
        expect_frame(&mut session, "~/dev/blush \u{e0a0}dev")?;
        session.send_line(concat!(
            "blua -e 'local b=require(\"blush\"); local s=require(\"blush.symbols\"); ",
            "assert(b.terminal.capabilities().glyphs.nerd_font.source==\"fontconfig\"); ",
            "assert(s.icon(\"folder\") and not s.icon(\"folder\", \"auto\", true)); ",
            "assert(s.get(\"drive.network\")==\"net\"); ",
            "assert(s.icon(\"drive.network\", \"nerd\", true)); ",
            "print(\"coverage-\" .. \"verified\")'",
        ))?;
        expect_frame(&mut session, "coverage-verified")?;
        session.send_line("exit")?;
        session.expect(expectrl::Eof)?;
        Ok(())
    }

    #[test]
    fn restart_applies_the_theme_without_repeating_the_shell_prompt_hook() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let config = temp.path().join("theme.lua");
        let inputrc = temp.path().join("inputrc");
        let continuation_log = temp.path().join("continuation.log");
        fs::write(&inputrc, "")?;
        fs::write(
            &config,
            r##"
            local b = require("blush")
            local input = b.ui.input
            local theme = b.ui.theme
            local ticket, round, restarts = nil, 0, 0
            b.history.enable_sharing(false)
            b.ui.prompt.set_provider(function()
                round = round + 1
                return ("[r%d:h%s:%s] "):format(
                    round, b.shell.env("BLUSH_TEST_PROMPTS"), ticket and ticket:status() or "none"
                )
            end)
            input.bind({ key = "s", alt = true }, function()
                restarts = restarts + 1
                theme.patch({ prompt = { left = { fg = "#010203" } }, input = { background = "#0b0c0d" } })
                ticket = assert(input.restart({ draft = restarts == 1 and "keep" or "clear" }))
                assert(ticket:status() == "queued")
            end)
        "##,
        )?;

        let mut command = super::blush_with_home(temp.path());
        command
            .arg("--config")
            .arg(config)
            .env("TERM", "xterm-256color")
            .env("INPUTRC", inputrc)
            .env("BLUSH_TEST_PS2_LOG", &continuation_log)
            .env(
                "PS2",
                "$(printf x >> \"$BLUSH_TEST_PS2_LOG\")[continuation] ",
            )
            .env(
                "PROMPT_COMMAND",
                "BLUSH_TEST_PROMPTS=$((BLUSH_TEST_PROMPTS + 1))",
            )
            .env_remove("BLUSH_TEST_PROMPTS");
        let mut session = Session::spawn(command)?;
        session.set_expect_timeout(Some(Duration::from_secs(5)));
        expect_frame(&mut session, "[r1:h1:none] ")?;
        session.send_line("if true; then")?;
        expect_frame(&mut session, "[continuation] ")?;
        session.send("echo keptX")?;
        session.send("\x02")?;
        session.send("\x1bs")?;
        let frame = expect_frame(&mut session, "[r2:h1:applied] ")?;
        assert!(
            frame
                .windows(b"\x1b[38;2;1;2;3m".len())
                .any(|window| window == b"\x1b[38;2;1;2;3m")
        );
        expect_frame(&mut session, "[continuation] ")?;
        let frame = expect_frame(&mut session, "kept")?;
        let background = b"48;2;11;12;13";
        assert!(
            frame
                .windows(background.len())
                .any(|window| window == background),
            "{:?}",
            String::from_utf8_lossy(&frame)
        );
        assert_eq!(fs::read_to_string(&continuation_log)?, "x");
        session.send("A\x05\r")?;
        expect_frame(&mut session, "[continuation] ")?;
        session.send_line("fi")?;
        expect_frame(&mut session, "keptAX\r\n")?;
        expect_frame(&mut session, "[r3:h2:applied] ")?;
        assert_eq!(fs::read_to_string(continuation_log)?, "xx");

        session.send("echo discarded\x1bs")?;
        expect_frame(&mut session, "[r4:h2:applied] ")?;
        session.send_line("echo cleared")?;
        expect_frame(&mut session, "cleared\r\n")?;
        expect_frame(&mut session, "[r5:h3:applied] ")?;
        session.send_line("exit")?;
        session.expect(expectrl::Eof)?;
        Ok(())
    }

    #[test]
    fn restart_replaces_the_draft_and_positions_the_cursor() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let config = temp.path().join("restart.lua");
        let inputrc = temp.path().join("inputrc");
        fs::write(&inputrc, "")?;
        fs::write(
            &config,
            r#"
            local b = require("blush")
            local input = b.ui.input
            local ticket, round, restarts = nil, 0, 0
            b.history.enable_sharing(false)
            b.ui.prompt.set_provider(function()
                round = round + 1
                return ("[r%d:%s] "):format(round, ticket and ticket:status() or "none")
            end)
            input.bind({ key = "s", alt = true }, function()
                restarts = restarts + 1
                local draft = restarts == 1
                    and { text = "echo first\necho 猫X", cursor = #"echo first\necho 猫" }
                    or { text = "echo at-end" }
                ticket = assert(input.restart({ draft = draft }))
                assert(ticket:status() == "queued")
            end)
        "#,
        )?;

        let mut command = super::blush_with_home(temp.path());
        command
            .arg("--config")
            .arg(config)
            .env("TERM", "xterm-256color")
            .env("INPUTRC", inputrc)
            .env_remove("PROMPT_COMMAND");
        let mut session = Session::spawn(command)?;
        session.set_expect_timeout(Some(Duration::from_secs(5)));
        expect_frame(&mut session, "[r1:none] ")?;
        session.send("echo old-draft\x1bs")?;
        expect_frame(&mut session, "[r2:applied] ")?;
        session.send_line("A")?;
        expect_frame(&mut session, "猫AX\r\n")?;
        expect_frame(&mut session, "[r3:applied] ")?;

        session.send("\x1bs")?;
        expect_frame(&mut session, "[r4:applied] ")?;
        session.send_line("Z")?;
        expect_frame(&mut session, "at-endZ\r\n")?;
        expect_frame(&mut session, "[r5:applied] ")?;
        session.send_line("exit")?;
        session.expect(expectrl::Eof)?;
        Ok(())
    }

    #[test]
    fn update_transforms_the_live_draft_and_optionally_restarts() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let config = temp.path().join("update.lua");
        let inputrc = temp.path().join("inputrc");
        fs::write(&inputrc, "")?;
        fs::write(
            &config,
            r##"
            local b = require("blush")
            local input = b.ui.input
            local ticket, round, keys = nil, 0, 0
            b.history.enable_sharing(false)
            b.ui.prompt.set_provider(function()
                round = round + 1
                return ("[r%d:%s] "):format(round, ticket and ticket:status() or "none")
            end)
            input.bind({ key = "s", alt = true }, function()
                keys = keys + 1
                if keys == 1 then
                    local skipped, reason = input.update(function() return nil end, true)
                    assert(skipped == nil and reason == "skipped")
                    ticket = assert(input.update(function(draft)
                        assert(draft.text == "echo 猫X" and draft.cursor == #draft.text)
                        return { cursor = #"echo 猫" }
                    end, false))
                elseif keys == 2 then
                    b.ui.theme.patch("prompt.left.fg", "#010203")
                    ticket = assert(input.update(function(draft)
                        return { text = draft.text .. "-end" }
                    end, true))
                else
                    ticket = assert(input.update(function()
                        input.update({ text = "echo safe" })
                        return { text = "echo discarded" }
                    end, { restart = true }))
                end
                assert(ticket:status() == "queued")
            end)
        "##,
        )?;

        let mut command = super::blush_with_home(temp.path());
        command
            .arg("--config")
            .arg(config)
            .env("TERM", "xterm-256color")
            .env("INPUTRC", inputrc)
            .env_remove("PROMPT_COMMAND");
        let mut session = Session::spawn(command)?;
        session.set_expect_timeout(Some(Duration::from_secs(5)));
        expect_frame(&mut session, "[r1:none] ")?;
        session.send("echo 猫X")?;
        expect_frame(&mut session, "猫X")?;
        session.send("\x1bsA\r")?;
        expect_frame(&mut session, "猫AX\r\n")?;
        expect_frame(&mut session, "[r2:applied] ")?;

        session.send("echo at\x1bs")?;
        let frame = expect_frame(&mut session, "[r3:applied] ")?;
        let color = b"\x1b[38;2;1;2;3m";
        assert!(frame.windows(color.len()).any(|window| window == color));
        session.send_line("Z")?;
        expect_frame(&mut session, "at-endZ\r\n")?;
        expect_frame(&mut session, "[r4:applied] ")?;

        session.send("\x1bsZ\r")?;
        expect_frame(&mut session, "safeZ\r\n")?;
        expect_frame(&mut session, "[r5:stale] ")?;
        session.send_line("exit")?;
        session.expect(expectrl::Eof)?;
        Ok(())
    }

    #[test]
    fn presentation_providers_share_preview_changes_and_refresh_without_expanding_ps1()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let config = temp.path().join("presentation.lua");
        let inputrc = temp.path().join("inputrc");
        fs::write(&inputrc, r#""\e[A": history-search-backward"#)?;
        fs::write(
            &config,
            r##"
            local b = require("blush")
            local ui = b.ui
            b.history.enable_sharing(false)
            ui.enable_history_suggestion_navigation(true)

            ui.prompt.set_provider(function(ctx)
                assert(b.shell.original_prompt() == ctx.default.left)
                if ctx.preview and ctx.preview.text == "echo saved" and ctx.text == "ec" then
                    assert(#ctx.reasons == 1 and ctx.reasons[1].kind == "preview_changed")
                    assert(ctx.default.left == "[native:2] ")
                    return { left = "[preview:2] " }
                end
            end, { triggers = { "preview_changed" } })

            ui.highlight.set_provider(function(ctx)
                if ctx.text ~= "ec" or not ctx.preview or ctx.preview.text ~= "echo saved" then return end
                assert(ctx.terminal.backend == "reedline" and ctx.terminal.color)
                local function name(tree)
                    return tree.children[1].children[1].children[1].children[1].name
                end
                assert(name(ctx.ast) == "ec" and name(ctx.preview.ast) == "echo")
                assert(ctx.preview.edit.start == 2 and ctx.preview.edit.stop == 2)
                assert(ctx.default.spans[1].kind == "builtin")
                return {
                    draft = {{ start = 0, stop = 2, style = { fg = "#010203" } }},
                    preview = {{ start = 0, stop = #ctx.preview.text, style = { fg = "#040506" } }},
                }
            end, { ast = true, triggers = { "preview_changed" } })
            assert(not pcall(ui.highlight.set_provider, function() end, { triggers = { [2] = "input_started" } }))
            assert(not pcall(ui.prompt.set_provider, function() end, { triggers = { "timer" } }))

            ui.input.bind({ key = "s", alt = true }, function()
                ui.highlight.set_provider(nil)
                ui.prompt.set_provider(function(ctx)
                    assert(ctx.default.left == "[native:2] ")
                    assert(ctx.reasons[1].kind == "input_started")
                    return "[reopened:2] "
                end)
                assert(ui.input.update({}, true))
            end)
        "##,
        )?;

        let mut command = super::blush_with_home(temp.path());
        command
            .arg("--config")
            .arg(config)
            .env("TERM", "xterm-256color")
            .env("INPUTRC", inputrc)
            .env(
                "PROMPT_COMMAND",
                "BLUSH_TEST_PROMPTS=$((BLUSH_TEST_PROMPTS + 1))",
            )
            .env_remove("NO_COLOR")
            .env_remove("BLUSH_TEST_PROMPTS")
            .env("PS1", "[native:$BLUSH_TEST_PROMPTS] ");
        let mut session = Session::spawn(command)?;
        session.set_expect_timeout(Some(Duration::from_secs(5)));
        expect_frame(&mut session, "[native:1] ")?;
        session.send_line("history -s 'echo saved'; history -s 'ec-missing other'")?;
        expect_frame(&mut session, "[native:2] ")?;
        session.send("ec")?;
        expect_frame(&mut session, "-missing other")?;
        session.send("\x1b[A")?;
        expect_frame(&mut session, "[preview:2] ")?;
        expect_frame(&mut session, "38;2;1;2;3")?;
        expect_frame(&mut session, "38;2;4;5;6")?;
        expect_frame(&mut session, "ho saved")?;
        session.send("\x1bs")?;
        expect_frame(&mut session, "[reopened:2] ")?;
        session.send_line("\x15exit")?;
        session.expect(expectrl::Eof)?;
        Ok(())
    }
}

fn blush() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_blush"));
    command
        .args(["--noprofile", "--norc"])
        .env_remove("BASH_ENV");
    command
}

fn blush_with_home(home: &Path) -> Command {
    let mut command = blush();
    command
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home);
    command
}

#[test]
#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "freebsd"
))]
fn loads_default_lua_config_and_its_sibling_module() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let config_dir = temp.path().join("blush");
    fs::create_dir(&config_dir)?;
    fs::write(config_dir.join("settings.lua"), "return 'lua-loaded'")?;
    fs::write(
        config_dir.join("blush.lua"),
        r#"
            local name = require("settings")
            print(name)
            require("blush").history.enable_sharing(false)
        "#,
    )?;

    terminal::expect_startup(blush_with_home(temp.path()), "lua-loaded")
}

#[test]
#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "freebsd"
))]
fn prefers_dot_blush_and_loads_modules_from_its_lua_directory() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let dot_blush = temp.path().join(".blush");
    fs::create_dir_all(dot_blush.join("lua"))?;
    fs::create_dir(temp.path().join("blush"))?;
    fs::write(
        temp.path().join("blush/blush.lua"),
        "error('unexpected XDG config')",
    )?;
    fs::write(
        dot_blush.join("lua/options.lua"),
        "return 'dot-blush-loaded'",
    )?;
    fs::write(
        dot_blush.join("blush.lua"),
        r#"
        local b = require("blush")
        b.history.enable_sharing(false)
        assert(b.history.sharing_enabled() == false)
        assert(b.shell.env("BLUSH_TEST_VALUE") == "from-brush")
        assert(b.shell.env("BLUSH_TEST_MISSING") == nil)
        assert(blush == nil and b.ui.set_prompt_provider == nil and b.shell.prompt == nil)
        assert(type(b.shell.original_prompt) == "function")
        assert(not pcall(b.shell.original_prompt))
        b.ui.prompt.set_provider(function() return b.shell.original_prompt() end)
        b.ui.prompt.set_provider(nil)
        local message = require("options")
        print(message)
    "#,
    )?;

    let mut command = blush_with_home(temp.path());
    command
        .env("BLUSH_TEST_VALUE", "from-brush")
        .env_remove("BLUSH_TEST_MISSING");
    terminal::expect_startup(command, "dot-blush-loaded")
}

#[test]
fn loads_lua_on_command_paths_only_with_an_explicit_file() -> anyhow::Result<()> {
    use std::{io::Write as _, process::Stdio};

    let temp = tempfile::tempdir()?;
    let config_dir = temp.path().join(".blush");
    fs::create_dir(&config_dir)?;
    let config = config_dir.join("blush.lua");
    fs::write(&config, "print('lua-startup')")?;

    let script = temp.path().join("script.sh");
    fs::write(&script, "printf 'command-output\n'; exit 37\n")?;
    let invocation = || blush_with_home(temp.path());

    let output = invocation()
        .args(["-c", "printf 'command-output\n'; exit 37"])
        .output()?;
    let interactive_command = invocation()
        .args(["-i", "-c", "printf 'command-output\n'; exit 37"])
        .output()?;
    let script_output = invocation().arg(&script).output()?;
    let mut piped = invocation()
        .arg("-s")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    piped.stdin.take().unwrap().write_all(&fs::read(&script)?)?;
    let piped_output = piped.wait_with_output()?;
    for output in [output, interactive_command, script_output, piped_output] {
        assert_eq!(output.status.code(), Some(37), "{output:?}");
        assert_eq!(output.stdout, b"command-output\n", "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
    }

    let explicit = invocation()
        .arg("--config")
        .arg(&config)
        .args(["-c", "printf 'command-output\n'; exit 37"])
        .output()?;
    assert_eq!(explicit.status.code(), Some(37), "{explicit:?}");
    assert_eq!(
        std::str::from_utf8(&explicit.stdout)?
            .lines()
            .collect::<Vec<_>>(),
        ["lua-startup", "command-output"],
    );
    assert!(explicit.stderr.is_empty(), "{explicit:?}");
    Ok(())
}

#[test]
fn preserves_command_arguments_and_shell_exit_status() -> anyhow::Result<()> {
    let output = blush()
        .args([
            "--no-config",
            "-c",
            r#"args=("$1" "$2"); printf '%s\n' "$0" "${args[@]}"; exit 23"#,
            "test-name",
            "-n",
            "--config",
        ])
        .output()?;
    assert_eq!(output.status.code(), Some(23), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout)?
            .lines()
            .collect::<Vec<_>>(),
        ["test-name", "-n", "--config"]
    );
    Ok(())
}
