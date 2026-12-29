//! Drives the Linux workspace through a real terminal and checks the visible cards.

#![cfg(target_os = "linux")]

use std::{
    fs::{self, File},
    io::{self, Read, Write},
    num::NonZeroU16,
    os::fd::AsRawFd as _,
    os::unix::{fs::PermissionsExt as _, process::CommandExt as _},
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, ensure};
use nix::{
    errno::Errno,
    fcntl::{FcntlArg, OFlag, fcntl},
    libc,
    pty::{Winsize, openpty},
};

struct Workspace {
    child: Child,
    master: File,
    screen: vt100::Parser,
    home: tempfile::TempDir,
}

impl Workspace {
    fn start() -> Result<Self> {
        Self::start_with_runtime(None)
    }

    fn start_with_runtime(runtime: Option<&Path>) -> Result<Self> {
        Self::start_configured(runtime, None)
    }

    fn start_configured(runtime: Option<&Path>, startup: Option<&str>) -> Result<Self> {
        Self::start_with_prompt(runtime, startup, "workspace>")
    }

    fn start_with_prompt(
        runtime: Option<&Path>,
        startup: Option<&str>,
        prompt: &str,
    ) -> Result<Self> {
        let home = tempfile::tempdir()?;
        let rc = home.path().join("rc");
        fs::write(&rc, "PS1='workspace> '\n")?;
        let tty = openpty(
            Some(&Winsize {
                ws_row: 32,
                ws_col: 120,
                ws_xpixel: 0,
                ws_ypixel: 0,
            }),
            None,
        )?;
        // Blush must be the foreground process of its own outer terminal.
        let mut command = Command::new(env!("CARGO_BIN_EXE_blush"));
        if let Some(startup) = startup {
            let path = home.path().join("blush.lua");
            fs::write(&path, startup)?;
            command.arg("--config").arg(path);
        } else {
            command.arg("--no-config");
        }
        command
            .args(["--workspace", "--noprofile", "--rcfile"])
            .arg(&rc)
            .current_dir(home.path())
            .env("HOME", home.path())
            .env("XDG_RUNTIME_DIR", runtime.unwrap_or(home.path()))
            .env("HISTFILE", "")
            .env("TERM", "xterm-256color")
            .env_remove("BASH_ENV")
            .env_remove("PROMPT_COMMAND")
            .env_remove("INPUTRC")
            .env_remove("NO_COLOR")
            .stdin(Stdio::from(tty.slave.try_clone()?))
            .stdout(Stdio::from(tty.slave.try_clone()?))
            .stderr(Stdio::from(tty.slave));
        // The child only makes async-signal-safe calls before exec.
        unsafe {
            command.pre_exec(|| {
                Errno::result(libc::setsid())?;
                Errno::result(libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY, 0))?;
                Ok(())
            });
        }
        let master = File::from(tty.master);
        // The child must never inherit the outer terminal's master.
        fcntl(&master, FcntlArg::F_SETFD(nix::fcntl::FdFlag::FD_CLOEXEC))?;
        fcntl(&master, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
        let child = command.spawn()?;
        let mut session = Self {
            child,
            master,
            home,
            screen: vt100::Parser::new(
                NonZeroU16::new(32).unwrap(),
                NonZeroU16::new(120).unwrap(),
                0,
            ),
        };
        session.until("editor starts", |screen| {
            screen.lines().any(|line| line.starts_with(prompt))
        })?;
        Ok(session)
    }

    fn path(&self) -> &Path {
        self.home.path()
    }

    fn script(&self, name: &str, body: &str) -> Result<()> {
        let path = self.path().join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n"))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        Ok(())
    }

    fn send(&mut self, input: &[u8]) -> Result<()> {
        self.master.write_all(input)?;
        Ok(())
    }

    fn resize(&mut self, columns: u16) -> Result<()> {
        let size = Winsize {
            ws_row: 32,
            ws_col: columns,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // The PTY resize also delivers SIGWINCH to the child.
        unsafe {
            Errno::result(libc::ioctl(
                self.master.as_raw_fd(),
                libc::TIOCSWINSZ,
                &size,
            ))?
        };
        self.screen.set_size(
            NonZeroU16::new(32).unwrap(),
            NonZeroU16::new(columns).unwrap(),
        );
        Ok(())
    }

    fn until(&mut self, expectation: &str, ready: impl Fn(&str) -> bool) -> Result<String> {
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut bytes = [0; 8192];
        while Instant::now() < deadline {
            match self.master.read(&mut bytes) {
                Ok(n) if n > 0 => self.screen.process(&bytes[..n]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Ok(_) => break,
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "waiting for {expectation}; screen:\n{}",
                            self.screen.screen().contents()
                        )
                    });
                }
            }
            let screen = self.screen.screen().contents();
            if ready(&screen) {
                return Ok(screen);
            }
            thread::sleep(Duration::from_millis(8));
        }
        anyhow::bail!(
            "timed out waiting for {expectation}; screen:\n{}",
            self.screen.screen().contents()
        );
    }

    fn finish(&mut self) -> Result<()> {
        self.send(b"exit\r")?;
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut bytes = [0; 8192];
        while Instant::now() < deadline {
            let _ = self.master.read(&mut bytes);
            if let Some(status) = self.child.try_wait()? {
                ensure!(status.success(), "unexpected shell exit: {status}");
                return Ok(());
            }
            thread::sleep(Duration::from_millis(10));
        }
        anyhow::bail!("workspace did not restore the terminal and exit");
    }
}

fn blua(runtime: &Path, args: &[&str]) -> Result<String> {
    let result = Command::new(env!("CARGO_BIN_EXE_blua"))
        .env("XDG_RUNTIME_DIR", runtime)
        .env_remove("BLUSH_SESSION_SOCKET")
        .args(args)
        .output()?;
    ensure!(
        result.status.success(),
        "blua failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(String::from_utf8(result.stdout)?.trim().into())
}

#[test]
fn builtin_blua_uses_round_facts_without_waiting_for_the_shell_lock() -> Result<()> {
    let mut workspace = Workspace::start()?;
    let original = workspace.path().to_string_lossy().into_owned();
    workspace.send(b"cd /tmp; builtin blua -e 'return require(\"blush\").shell.env(\"PWD\")'\r")?;
    workspace.until("builtin returns the opening round's directory", |screen| {
        screen.contains("workspace>")
            && card(screen, "[1] cd").is_some_and(|card| {
                card.contains("exit 0") && card.lines().any(|line| line == original)
            })
    })?;
    workspace.send(b"builtin blua -e 'return require(\"blush\").shell.env(\"PWD\")'\r")?;
    workspace.until("next round observes cd", |screen| {
        screen.contains("workspace>")
            && card(screen, "[2] builtin").is_some_and(|card| {
                card.contains("exit 0") && card.lines().any(|line| line == "/tmp")
            })
    })?;
    workspace.send(b"builtin blua -e 'local t=require(\"blush\").ui.theme; t.patch(\"syntax.builtin\",{fg=\"#112233\"}); return t.get(\"syntax.builtin.fg\")==\"#112233\"'\r")?;
    workspace.until("theme getter still sees the current generation", |screen| {
        screen.contains("workspace>")
            && card(screen, "[3] builtin")
                .is_some_and(|card| card.lines().any(|line| line == "false"))
    })?;
    workspace.send(
        b"builtin blua -e 'return require(\"blush\").ui.theme.get(\"syntax.builtin.fg\")'\r",
    )?;
    workspace.until(
        "theme operation is visible on the next input round",
        |screen| {
            screen.contains("workspace>")
                && card(screen, "[4] builtin")
                    .is_some_and(|card| card.lines().any(|line| line == "#112233"))
        },
    )?;

    // The separate client launched as a foreground command also gets its
    // queue acknowledgement before the shell can start the next round.
    let binary = env!("CARGO_BIN_EXE_blua").replace('\'', "'\\''");
    let command = format!("'{binary}' -e 'return 42'\r");
    workspace.send(command.as_bytes())?;
    workspace.until(
        "external blua can queue against its own session",
        |screen| {
            screen.contains("workspace>")
                && card(screen, "[5] ").is_some_and(|card| {
                    card.contains("exit 0") && card.lines().any(|line| line == "1")
                })
        },
    )?;
    assert_eq!(blua(workspace.path(), &["sessions"])?.lines().count(), 1);
    workspace.finish()
}

#[test]
fn standalone_blua_targets_one_session_and_applies_on_its_next_round() -> Result<()> {
    let runtime = tempfile::tempdir()?;
    let path = runtime.path();
    let mut first = Workspace::start_with_runtime(Some(path))?;
    let mut second = Workspace::start_with_runtime(Some(path))?;
    let sessions = blua(path, &["sessions"])?;
    let id_for = |workspace: &Workspace| {
        sessions
            .lines()
            .find_map(|line| {
                let mut fields = line.split('\t');
                let id = fields.next()?;
                fields.next()?;
                let cwd = fields.next()?;
                (Path::new(cwd) == workspace.path()).then_some(id.to_owned())
            })
            .context("workspace missing from blua sessions")
    };
    let a = id_for(&first)?;
    let b = id_for(&second)?;
    assert_ne!(a, b);
    let request = blua(
        path,
        &[
            "--session",
            &b,
            "-e",
            "require('blush').ui.prompt.set_provider(function() return {left='target-b> '} end); return 17",
        ],
    )?;
    assert_eq!(
        blua(path, &["--session", &b, "result", &request])?,
        "pending"
    );
    second.send(b":\r")?;
    second.until("B applies the change at its next round", |screen| {
        screen.contains("target-b>")
    })?;
    assert_eq!(blua(path, &["--session", &b, "result", &request])?, "17");

    let output = blua(
        path,
        &[
            "--session",
            &b,
            "-e",
            "return arg[1]",
            "--restart",
            "--wait",
            "--",
            "restart-passed",
        ],
    )?;
    assert_eq!(output, "restart-passed");
    first.send(b":\r")?;
    first.until("A's next round keeps its own prompt", |screen| {
        screen.contains("[1] :") && screen.contains("workspace>") && !screen.contains("target-b>")
    })?;
    first.finish()?;
    second.finish()
}

impl Drop for Workspace {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn card<'a>(screen: &'a str, title: &str) -> Option<&'a str> {
    let start = screen.match_indices(title).find_map(|(index, _)| {
        (index == 0 || screen.as_bytes()[index - 1] == b'\n').then_some(index)
    })?;
    let tail = &screen[start..];
    let end = tail.match_indices("\n[").find_map(|(index, _)| {
        let (number, _) = tail[index + 2..].split_once("] ")?;
        (!number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())).then_some(index)
    });
    Some(&tail[..end.unwrap_or(tail.len())])
}

#[test]
fn tab_completion_and_realtime_output_use_the_command_card() -> Result<()> {
    let mut session = Workspace::start()?;
    fs::write(session.path().join("choices-one"), "")?;
    fs::write(session.path().join("choices-two"), "")?;
    session.send(b"echo choices-\t")?;
    session.until("Tab opens the completion menu", |screen| {
        screen.contains("choices-one") && screen.contains("choices-two")
    })?;
    session.send(b"\x03")?;
    session.until("editor after dismissing the menu", |screen| {
        screen.contains("workspace>") && !screen.contains("choices-")
    })?;
    fs::write(session.path().join("unique-completion"), "")?;
    session.send(b"printf '%s\\n' unique-comp\t")?;
    session.until("Tab fills a unique filename", |screen| {
        screen.contains("workspace> printf '%s\\n' unique-completion")
    })?;
    session.send(b"\r")?;
    session.until("completed command and output in card 1", |screen| {
        card(screen, "[1] printf").is_some_and(|card| {
            card.contains("exit 0") && card.lines().any(|line| line == "unique-completion")
        })
    })?;

    session.script("live", "test -t 0 && test -t 1 || exit 2\nprintf 'first-chunk\\n'\nread line\nprintf 'received-%s\\n' \"$line\"")?;
    session.send(b"./live\r")?;
    session.until("first chunk while command is waiting for input", |screen| {
        screen.contains("PTY #2")
            && card(screen, "[2] ./live").is_some_and(|card| card.contains("first-chunk"))
    })?;
    session.send(b"reply\r")?;
    session.until("last chunk and exit in the same card", |screen| {
        screen.contains("workspace>")
            && card(screen, "[2] ./live").is_some_and(|card| {
                card.contains("first-chunk")
                    && card.contains("received-reply")
                    && card.contains("exit 0")
            })
    })?;
    session.send(b"read -p 'builtin> ' reply; printf 'builtin-%s\\n' \"$reply\"\r")?;
    session.until("builtin read takes input from the command PTY", |screen| {
        screen.contains("PTY #3")
            && card(screen, "[3] read")
                .is_some_and(|card| card.lines().any(|line| line == "builtin>"))
    })?;
    session.send(b"ok\r")?;
    session.until("builtin output in its command card", |screen| {
        screen.contains("workspace>")
            && card(screen, "[3] read").is_some_and(|card| card.contains("builtin-ok"))
    })?;
    session.finish()
}

#[test]
fn independent_ptys_keep_background_output_and_restore_stopped_jobs() -> Result<()> {
    let mut session = Workspace::start()?;
    session.script(
        "background",
        r#"
test -t 1 || exit 2
readlink /proc/$$/fd/1 > background-tty
sleep 1
printf 'background-chunk\n'
while [ ! -f finish-background ]; do sleep 0.05; done
"#,
    )?;
    session.script("stoppable", "tty > foreground-tty\nprintf 'before-stop\\n'\nread line\ntty > resumed-tty\nprintf 'after-%s\\n' \"$line\"")?;
    session.send(b"./background &\r")?;
    session.until("editor after asynchronous submission", |screen| {
        screen.contains("workspace>")
            && card(screen, "[1] ./background &").is_some_and(|card| card.contains("exit 0"))
    })?;
    session.send(b"draft")?;
    session.until(
        "background output under its card while editor keeps typing",
        |screen| {
            screen.contains("workspace> draft")
                && card(screen, "[1] ./background &")
                    .is_some_and(|card| card.contains("background-chunk"))
        },
    )?;
    session.send(b"\x15./stoppable\r")?;
    session.until("foreground program is attached to card 2", |screen| {
        screen.contains("PTY #2")
            && card(screen, "[2] ./stoppable").is_some_and(|card| card.contains("before-stop"))
    })?;
    session.send(b"\x1a")?;
    session.until(
        "Ctrl-Z suspends the job and restores the editor",
        |screen| {
            screen.contains("workspace>")
                && card(screen, "[2] ./stoppable").is_some_and(|card| card.contains("stopped"))
        },
    )?;
    session.send(b"fg\r")?;
    session.until("fg focuses the original card instead of card 3", |screen| {
        screen.contains("PTY #2")
            && card(screen, "[2] ./stoppable").is_some_and(|card| card.contains("before-stop"))
    })?;
    session.send(b"resume\r")?;
    session.until("resumed output under card 2", |screen| {
        screen.contains("workspace>")
            && card(screen, "[2] ./stoppable").is_some_and(|card| {
                card.contains("after-resume")
                    && card.contains("job exit 0")
                    && card.contains("shell exit 148")
            })
    })?;
    let foreground = fs::read_to_string(session.path().join("foreground-tty"))?;
    let background = fs::read_to_string(session.path().join("background-tty"))?;
    assert_ne!(foreground, background);
    assert_eq!(
        foreground,
        fs::read_to_string(session.path().join("resumed-tty"))?
    );
    fs::write(session.path().join("finish-background"), "")?;
    session.finish()
}

#[test]
fn pipeline_and_redirects_keep_shell_semantics_in_the_workspace() -> Result<()> {
    let mut session = Workspace::start()?;
    session.send(b"VALUE=pipeline; /bin/echo \"$VALUE\" | /bin/cat > result; /bin/cat result\r")?;
    session.until(
        "pipeline writes through a redirect and reads it back",
        |screen| {
            screen.contains("workspace>")
                && card(screen, "[1] VALUE=").is_some_and(|card| {
                    card.contains("exit 0") && card.lines().any(|line| line == "pipeline")
                })
        },
    )?;
    assert_eq!(
        fs::read_to_string(session.path().join("result"))?,
        "pipeline\n"
    );
    session.finish()
}

#[test]
fn default_prompt_uses_a_compact_workspace_card() -> Result<()> {
    let mut session = Workspace::start_with_prompt(
        None,
        Some(
            r#"
local p = require("blush.prompt")
require("blush").ui.prompt.set_provider(p.default { symbols = "ascii" })
"#,
        ),
        "$",
    )?;
    session.until("full header above the active input", |screen| {
        screen
            .lines()
            .any(|line| line.starts_with("# ") && line.contains(" in ~"))
    })?;
    session.send(b"echo card-output\r")?;
    session.until("compact header on the accepted command card", |screen| {
        card(screen, "[1] $ echo card-output").is_some_and(|card| {
            card.contains("exit 0") && card.lines().any(|line| line == "card-output")
        })
    })?;
    session.finish()
}

#[test]
fn prompt_presets_fill_the_header_and_keep_the_right_prompt_visible() -> Result<()> {
    for (preset, marker) in [("classic", ">"), ("default", "$")] {
        let config = format!(
            r#"
local p = require("blush.prompt")
require("blush").ui.prompt.set_provider(p.{preset} {{ symbols = "ascii" }})
"#,
        );
        let mut session = Workspace::start_with_prompt(None, Some(&config), marker)?;
        session.send(b"false\r")?;
        let is_header = |line: &str| line.contains('~') && line.trim_end().ends_with("exit 1");
        session.until("exit status on the prompt header", |screen| {
            screen.lines().any(is_header)
        })?;
        let screen = session.screen.screen();
        let (_, columns) = screen.size();
        let row = screen
            .rows(0, columns.get())
            .position(|line| is_header(&line))
            .context("missing active prompt header")? as u16;
        for column in [0, columns.get() / 2, columns.get() - 1] {
            assert_eq!(
                screen.cell(row, column).unwrap().bgcolor(),
                vt100::Color::Rgb(54, 58, 80),
                "{preset} header column {column}"
            );
        }
        assert_eq!(
            screen.cell(row + 1, 0).unwrap().bgcolor(),
            vt100::Color::Rgb(43, 47, 64),
            "{preset} input marker"
        );
        session.send(b":\r")?;
        let accepted = format!("[2] {marker} :");
        session.until("successful command after the failed command", |screen| {
            card(screen, &accepted).is_some_and(|card| card.contains("exit 0"))
        })?;
        session.finish()?;
    }
    Ok(())
}

#[test]
fn blush_prompt_git_refresh_keeps_editing_and_discards_results_from_old_directories() -> Result<()>
{
    let mut session = Workspace::start_configured(
        None,
        Some(
            r#"
local b = require("blush")
local p = require("blush.prompt")
b.ui.prompt.set_provider(p.compose {
    preset = "plain",
    left = { "workspace>", p.directory(), p.git(), p.status(), p.duration { min_ms = 100 }, " " },
    transient = "cmd>",
    continuation = "more> ",
})
"#,
        ),
    )?;
    for dir in ["repo-a", "repo-stale", "repo-b"] {
        fs::create_dir(session.path().join(dir))?;
    }
    session.script(
        "git",
        r##"
branch=${PWD##*/}
case "$branch" in
    repo-a|repo-stale|repo-b) ;;
    *) exit 1 ;;
esac
: > probe-started
while [ ! -f release ]; do sleep 0.02; done
printf '%s\000' '# branch.oid 1234567' "# branch.head $branch" '1 M. changed' '? unknown'
: > probe-finished
"##,
    )?;
    session.send(b"export PATH=\"$HOME:$PATH\"; cd \"$HOME/repo-a\"\r")?;
    session.until(
        "new directory reaches the prompt before Git has completed",
        |screen| {
            active_prompt(screen)
                .is_some_and(|line| line.contains("~/repo-a") && !line.contains("git:"))
        },
    )?;
    wait_for_file(&session.path().join("repo-a/probe-started"))?;
    session.send(b"unfinished-draft")?;
    session.until("draft is editable while Git waits", |screen| {
        active_prompt(screen)
            .is_some_and(|line| line.contains("unfinished-draft") && !line.contains("git:"))
    })?;
    assert!(!session.path().join("repo-a/probe-finished").exists());
    fs::write(session.path().join("repo-a/release"), "")?;
    session.until(
        "Git refreshes the same prompt without requiring a keypress",
        |screen| {
            active_prompt(screen).is_some_and(|line| {
                line.contains("git:repo-a +1 ?1") && line.contains("unfinished-draft")
            })
        },
    )?;

    session.send(b"\x15cd \"$HOME/repo-stale\"\r")?;
    session.until("stale probe's directory", |screen| {
        active_prompt(screen).is_some_and(|line| line.contains("~/repo-stale"))
    })?;
    wait_for_file(&session.path().join("repo-stale/probe-started"))?;
    session.send(b"cd \"$HOME/repo-b\"\r")?;
    session.until("new directory gets its own prompt", |screen| {
        active_prompt(screen)
            .is_some_and(|line| line.contains("~/repo-b") && !line.contains("git:"))
    })?;
    wait_for_file(&session.path().join("repo-b/probe-started"))?;
    fs::write(session.path().join("repo-stale/release"), "")?;
    wait_for_file(&session.path().join("repo-stale/probe-finished"))?;
    session.send(b"still-b")?;
    session.until(
        "old Git response stays out of the current round",
        |screen| {
            active_prompt(screen).is_some_and(|line| {
                line.contains("~/repo-b") && line.contains("still-b") && !line.contains("git:")
            })
        },
    )?;
    fs::write(session.path().join("repo-b/release"), "")?;
    session.until("new Git response reaches the new directory", |screen| {
        active_prompt(screen)
            .is_some_and(|line| line.contains("git:repo-b") && !line.contains("git:repo-stale"))
    })?;

    session.send(b"\x15/bin/sh -c 'sleep 0.15; exit 7'\r")?;
    session.until(
        "exit status, elapsed time and compact command prompt",
        |screen| {
            active_prompt(screen).is_some_and(|line| line.contains("exit 7") && line.contains("ms"))
                && screen.contains("[4] cmd> /bin/sh")
        },
    )?;
    session.send(b"if true; then\r")?;
    session.until("continuation is supplied by the library", |screen| {
        screen.contains("more>")
    })?;
    session.send(b"\x03")?;
    session.until("editor after cancelling the incomplete command", |screen| {
        active_prompt(screen).is_some_and(|line| !line.contains("if true"))
    })?;
    session.send(b":\r")?;
    session.until("a successful command after cancelling", |screen| {
        screen.contains("[5] cmd> :") && active_prompt(screen).is_some()
    })?;
    session.finish()
}

fn active_prompt(screen: &str) -> Option<&str> {
    screen
        .lines()
        .rev()
        .find(|line| line.starts_with("workspace>"))
}

#[test]
fn blush_prompt_detects_project_and_renders_background_modules() -> Result<()> {
    let mut session = Workspace::start_configured(
        None,
        Some(
            r#"
local b = require("blush")
local p = require("blush.prompt")
b.ui.prompt.set_provider(p.compose {
    preset = "plain",
    left = { "workspace>", p.directory(), p.git(), p.character() },
    right = {
        p.node(),
        p.custom {
            render = function(ctx)
                assert(ctx.terminal.backend == "reedline" and ctx.terminal.workspace)
                assert(b.ui.input.capabilities().right_prompt)
                assert(type(ctx.terminal.tty) == "boolean" and type(ctx.terminal.utf8) == "boolean")
                local project = p.project(ctx)
                if not project or not project.files["package.json"] then return end
                assert(project.readable and not project.truncated and project.path == ctx.cwd)
                local runtime, state = p.runtime_info(ctx, "node")
                assert(state == "detected" and runtime.kind == "node" and runtime.source == "project")
                assert(runtime.files[1] == "package.json")
                local python = p.runtime_info(ctx, "python")
                assert(python.source == "environment" and python.environment.variable == "VIRTUAL_ENV")
                assert(python.environment.name == ".venv" and python.version_state == "not_applicable")
                local nix = p.runtime_info(ctx, "nix")
                assert(nix.environment.variable == "IN_NIX_SHELL" and nix.environment.value == "impure")
                return "probe:" .. (runtime.version or runtime.version_state)
            end,
        },
        p.custom {
            when = { files = { "prompt-marker" } },
            argv = { "/bin/sh", "-c", "printf 'READY'" },
            render = function(_, stdout) return "custom:" .. stdout end,
        },
    },
})
"#,
        ),
    )?;
    let project = session.path().join("project");
    fs::create_dir(&project)?;
    assert!(
        Command::new("git")
            .args(["init", "--quiet", "--initial-branch=prompt-real"])
            .current_dir(&project)
            .status()?
            .success()
    );
    fs::write(project.join("package.json"), "{}")?;
    fs::write(project.join("prompt-marker"), "")?;
    session.script(
        "node",
        "printf 'call\n' >> \"$HOME/node-calls\"\nwhile [ ! -f \"$HOME/release-node\" ]; do sleep 0.01; done\nprintf 'v23.1.2\n'",
    )?;
    session.send(b"export PATH=\"$HOME:$PATH\" VIRTUAL_ENV=\"$HOME/.venv\" IN_NIX_SHELL=impure; cd \"$HOME/project\"\r")?;
    session.until(
        "structured runtime data is visible before the version probe completes",
        |screen| active_prompt(screen).is_some_and(|line| line.contains("probe:pending")),
    )?;
    session.send(b"keep-draft")?;
    session.until(
        "the editor accepts input while the version probe is pending",
        |screen| {
            active_prompt(screen)
                .is_some_and(|line| line.contains("keep-draft") && line.contains("probe:pending"))
        },
    )?;
    fs::write(session.path().join("release-node"), "")?;
    session.until(
        "a real Git branch, runtime detection, and custom query",
        |screen| {
            active_prompt(screen).is_some_and(|line| {
                line.contains("git:prompt-real ?2")
                    && line.contains("node:v23.1.2")
                    && line.contains("probe:v23.1.2")
                    && line.contains("custom:READY")
                    && line.contains("keep-draft")
            })
        },
    )?;
    assert_eq!(
        fs::read_to_string(session.path().join("node-calls"))?,
        "call\n"
    );
    session.resize(35)?;
    session.until(
        "a narrow layout preserves the draft and hides optional segments",
        |screen| {
            active_prompt(screen).is_some_and(|line| {
                line.contains("keep-draft") && !line.contains("git:") && !line.contains("custom:")
            })
        },
    )?;
    session.resize(120)?;
    session.until(
        "a wide layout restores the hidden segments without typing",
        |screen| {
            active_prompt(screen).is_some_and(|line| {
                line.contains("keep-draft")
                    && line.contains("node:v23.1.2")
                    && line.contains("custom:READY")
            })
        },
    )?;
    session.send(b"\x15")?;
    session.finish()
}

fn wait_for_file(path: &Path) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if path.exists() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(10));
    }
    anyhow::bail!("waiting for {}", path.display())
}
