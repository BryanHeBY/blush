//! Runs standalone task invocations in a controlling PTY owned by the service.

use std::{
    ffi::OsStr,
    io,
    os::unix::{ffi::OsStrExt as _, process::ExitStatusExt as _},
    process::{ExitStatus, Stdio},
    time::Duration,
};

use anyhow::{Result, ensure};
use nix::{
    errno::Errno,
    libc,
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use tokio::{process::Command, sync::watch, time::Instant};

use super::protocol::{Invocation, Phase};

const CANCEL_GRACE: Duration = Duration::from_secs(2);

impl Invocation {
    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            self.argv.first().is_some_and(|arg| !arg.is_empty()),
            "expected a program"
        );
        ensure!(
            self.cwd.starts_with(b"/"),
            "task working directory must be absolute"
        );
        Ok(())
    }

    pub(super) fn label(&self) -> String {
        // List/status labels are bounded and separate from the executed argv.
        let label: String = self
            .argv
            .iter()
            .map(|arg| String::from_utf8_lossy(arg))
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(240)
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect();
        label
    }
}

pub(super) async fn execute(
    invocation: Invocation,
    mut cancel: watch::Receiver<bool>,
    mut output: impl FnMut(&[u8]),
) -> Phase {
    let cancelled = *cancel.borrow();
    if cancelled {
        return Phase::Cancelled;
    }
    match run(invocation, &mut cancel, &mut output).await {
        Ok(Some(status)) => Phase::Exited {
            code: status.code(),
            signal: status.signal(),
        },
        Ok(None) => Phase::Cancelled,
        Err(error) => Phase::Failed {
            code: if error.kind() == io::ErrorKind::NotFound {
                127
            } else {
                126
            },
            message: error.to_string(),
        },
    }
}

async fn run(
    invocation: Invocation,
    cancel: &mut watch::Receiver<bool>,
    output: &mut impl FnMut(&[u8]),
) -> io::Result<Option<ExitStatus>> {
    let (master, slave) = crate::pty::open(80, 24)?;
    let mut argv = invocation.argv.iter().map(|arg| OsStr::from_bytes(arg));
    let executable = argv.next().expect("validated task invocation");
    let mut command = Command::new(executable);
    command
        .args(argv)
        .current_dir(OsStr::from_bytes(&invocation.cwd))
        .env_clear()
        .envs(
            invocation
                .env
                .iter()
                .map(|(key, value)| (OsStr::from_bytes(key), OsStr::from_bytes(value))),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave))
        .kill_on_drop(true);
    // The child becomes the leader of its own session and terminal before exec.
    // The hook only makes system calls and checks their return values.
    unsafe {
        command.pre_exec(|| {
            Errno::result(libc::setsid())?;
            Errno::result(libc::ioctl(libc::STDOUT_FILENO, libc::TIOCSCTTY, 0))?;
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    drop(command); // Release the daemon's copies of the slave before draining the master.
    let group = Pid::from_raw(child.id().expect("new task process") as i32);
    let mut bytes = [0; 8192];
    let mut status = None;
    let mut drained = false;
    let mut interrupted = false;
    let mut deadline = None;
    loop {
        if let Some(status) = status
            && drained
        {
            return Ok((!interrupted).then_some(status));
        }
        // Keep the slot until the child's status and PTY end are both known.
        tokio::select! {
            result = child.wait(), if status.is_none() => {
                status = Some(result?);
            }
            result = crate::pty::read(&master, &mut bytes), if !drained => {
                match result {
                    Ok(0) => drained = true,
                    Ok(size) => output(&bytes[..size]),
                    Err(error) => {
                        let _ = killpg(group, Signal::SIGKILL);
                        return Err(error);
                    }
                }
            }
            result = cancel.changed(), if !interrupted => {
                if result.is_err() || *cancel.borrow_and_update() {
                    interrupted = true;
                    if status.is_some() {
                        // Closing the master hangs up remaining users of this terminal.
                        // The reaped leader no longer pins its numeric group ID.
                        return Ok(None);
                    }
                    let _ = killpg(group, Signal::SIGTERM);
                    let _ = killpg(group, Signal::SIGCONT);
                    deadline = Some(Instant::now() + CANCEL_GRACE);
                }
            }
            () = async {
                if let Some(deadline) = deadline { tokio::time::sleep_until(deadline).await; }
            }, if deadline.is_some() => {
                if status.is_none() {
                    let _ = killpg(group, Signal::SIGKILL);
                }
                // A grandchild could have entered a different session with our slave.
                // Once cancellation escalates, close the output when the child is reaped.
                drained = true;
                deadline = None;
            }
        }
    }
}
