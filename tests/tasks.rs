//! Verifies detached task ownership, FIFO scheduling, and PTY output through the CLI.

#![cfg(target_os = "linux")]

use std::{
    fs::{self, File},
    os::unix::{fs::PermissionsExt as _, net::UnixStream, process::CommandExt as _},
    path::Path,
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, ensure};
use nix::{
    errno::Errno,
    fcntl::{FcntlArg, FdFlag, fcntl},
    libc,
    pty::openpty,
    sys::{
        signal::{Signal, kill},
        socket::{getsockopt, sockopt::PeerCredentials},
    },
    unistd::Pid,
};

const BIN: &str = env!("CARGO_BIN_EXE_blush");

struct Service {
    dir: tempfile::TempDir,
}

impl Service {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        Ok(Self { dir })
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn blush(&self) -> Command {
        let mut command = Command::new(BIN);
        command
            .current_dir(self.path())
            .env("XDG_RUNTIME_DIR", self.path())
            .env("HOME", self.path())
            .env_remove("BASH_ENV");
        command
    }

    fn task(&self, args: &[&str]) -> Command {
        let mut command = self.blush();
        command.arg("--task").args(args);
        command
    }

    fn read(&self, args: &[&str]) -> Result<String> {
        checked(self.task(args).output()?)
    }

    fn submit(&self, script: &str) -> Result<String> {
        self.read(&["submit", "--", "/bin/sh", "-c", script])
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        if self.read(&["stop"]).is_ok() {
            return;
        }
        // An assertion can leave a fixture task running. Stop this test's service only.
        let socket = self.path().join("blush-tasks/service.sock");
        if let Ok(connection) = UnixStream::connect(&socket)
            && let Ok(peer) = getsockopt(&connection, PeerCredentials)
        {
            let _ = kill(Pid::from_raw(peer.pid()), Signal::SIGTERM);
            let _ = until("service shutdown", || !socket.exists());
        }
    }
}

fn checked(output: Output) -> Result<String> {
    ensure!(
        output.status.success(),
        "Blush failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
}

fn until(what: &str, mut ready: impl FnMut() -> bool) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        if ready() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(15));
    }
    anyhow::bail!("timed out waiting for {what}")
}

fn wait(child: &mut Child) -> Result<std::process::ExitStatus> {
    let mut status = None;
    let done = until("child exit", || {
        status = child.try_wait().ok().flatten();
        status.is_some()
    });
    if done.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    done?;
    status.context("missing child exit status")
}

#[test]
fn submission_outlives_the_shell_and_a_new_client_follows_its_pty() -> Result<()> {
    let service = Service::new()?;
    let script = r#"
test -t 1 && test -t 2 && ! test -t 0 || exit 90
printf 'first:%s:%s\n' "$TASK_FIXTURE" "$1"
while [ ! -f release ]; do sleep 0.05; done
printf 'last\n'
exit 7
"#;
    let terminal = openpty(None, None)?;
    fcntl(&terminal.master, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    let mut shell = service.blush();
    shell
        .args([
            "--no-config",
            "-c",
            r#""$BLUSH_BIN" --task submit -- /bin/sh -c "$TASK_SCRIPT" fixture "space arg""#,
        ])
        .env("BLUSH_BIN", BIN)
        .env("TASK_SCRIPT", script)
        .env("TASK_FIXTURE", "shell-env")
        .stdin(Stdio::from(terminal.slave));
    // Launch the submitting shell in an actual terminal session that will close.
    unsafe {
        shell.pre_exec(|| {
            Errno::result(libc::setsid())?;
            Errno::result(libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY, 0))?;
            Ok(())
        });
    }
    let id = checked(shell.output()?)?;
    drop(shell);
    drop(terminal.master);
    assert!(service.read(&["status", &id])?.contains("\trunning\t"));

    let capture = service.path().join("capture");
    let mut subscriber = service
        .task(&["logs", &id, "--follow"])
        .stdout(Stdio::from(File::create(&capture)?))
        .spawn()?;
    until("PTY output before the task exits", || {
        fs::read_to_string(&capture)
            .is_ok_and(|contents| contents.contains("first:shell-env:space arg"))
    })?;
    ensure!(
        subscriber.try_wait()?.is_none(),
        "follow ended before task completion"
    );
    fs::write(service.path().join("release"), "")?;
    let mut waiter = service.task(&["wait", &id]).spawn()?;
    assert_eq!(wait(&mut waiter)?.code(), Some(7));
    assert!(wait(&mut subscriber)?.success());
    assert_eq!(
        fs::read_to_string(capture)?,
        "first:shell-env:space arg\r\nlast\r\n"
    );
    assert!(service.read(&["list"])?.contains("\texit 7\t"));
    // A later client can replay from byte zero.
    assert_eq!(
        service.read(&["logs", &id])?,
        "first:shell-env:space arg\r\nlast"
    );
    Ok(())
}

#[test]
fn queue_dispatches_after_a_slot_frees_and_cancels_without_running_queued_tasks() -> Result<()> {
    let service = Service::new()?;
    let first = service.submit("while :; do sleep 0.05; done")?;
    let second = service.submit("while [ ! -f release ]; do sleep 0.05; done")?;
    let skipped = service.submit("touch should-not-exist")?;
    let next = service.submit("printf 'next\n'")?;
    assert!(service.read(&["status", &skipped])?.contains("\tqueued\t"));
    assert!(service.read(&["status", &next])?.contains("\tqueued\t"));
    assert!(!service.task(&["stop"]).output()?.status.success());

    assert!(
        service
            .read(&["cancel", &skipped])?
            .contains("\tcancelled\t")
    );
    assert!(
        service
            .read(&["cancel", &first])?
            .contains("\tcancelling\t")
    );
    let mut waiter = service.task(&["wait", &first]).spawn()?;
    assert_eq!(wait(&mut waiter)?.code(), Some(130));
    let mut waiter = service.task(&["wait", &next]).spawn()?;
    assert!(wait(&mut waiter)?.success());
    assert_eq!(service.read(&["logs", &next])?, "next");
    assert!(!service.path().join("should-not-exist").exists());

    fs::write(service.path().join("release"), "")?;
    let mut waiter = service.task(&["wait", &second]).spawn()?;
    assert!(wait(&mut waiter)?.success());
    service.read(&["stop"])?;
    Ok(())
}

#[test]
fn concurrent_first_submissions_share_the_same_service() -> Result<()> {
    let service = Service::new()?;
    let mut first = service
        .task(&["submit", "--", "/bin/echo", "first"])
        .stdout(Stdio::piped())
        .spawn()?;
    let mut second = service
        .task(&["submit", "--", "/bin/echo", "second"])
        .stdout(Stdio::piped())
        .spawn()?;
    assert!(wait(&mut first)?.success());
    assert!(wait(&mut second)?.success());
    let first = checked(first.wait_with_output()?)?;
    let second = checked(second.wait_with_output()?)?;
    assert_ne!(first, second);
    assert_eq!(
        first.split_once('-').unwrap().0,
        second.split_once('-').unwrap().0
    );
    let list = service.read(&["list"])?;
    assert!(list.contains(&first) && list.contains(&second));
    Ok(())
}

#[test]
fn logs_report_evicted_bytes_and_replay_the_original_pty_bytes() -> Result<()> {
    let service = Service::new()?;
    let id = service.submit("head -c 300000 /dev/zero; printf 'tail\\n'")?;
    let mut waiter = service.task(&["wait", &id]).spawn()?;
    assert!(wait(&mut waiter)?.success());
    let replay = service.task(&["logs", &id]).output()?;
    assert!(replay.status.success());
    assert_eq!(replay.stdout.len(), 256 * 1024);
    assert!(replay.stdout.ends_with(b"tail\r\n"));
    assert!(String::from_utf8(replay.stderr)?.contains("37862 earlier output bytes expired"));
    Ok(())
}
