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

    use expectrl::{Expect as _, Session};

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
