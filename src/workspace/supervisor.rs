//! Runs external processes inside one controlling terminal session and reaps
//! them on behalf of BrushX. Builtins and shell state stay in Blush.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    io,
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::{ffi::OsStrExt, net::UnixStream, process::CommandExt as _},
    },
    path::Path,
    process::{Child, Command, Stdio},
};

use command_fds::{CommandFdExt as _, FdMapping};
use nix::{
    errno::Errno,
    fcntl::{FcntlArg, fcntl},
    libc,
    sys::{
        signal::{Signal, killpg},
        wait::{WaitPidFlag, WaitStatus, waitpid},
    },
    unistd::{Pid, getpid, setsid, tcsetpgrp},
};

use super::protocol::{self, ProcessEvent, Program, Request, Response};

pub(crate) const SUPERVISOR_ARG: &str = "--blush-internal-pty-supervisor";

/// Starts a private copy of this binary with only the socket and slave inherited.
pub(super) fn start(slave: &std::fs::File) -> io::Result<(UnixStream, Child)> {
    let (host, worker) = UnixStream::pair()?;
    let socket: OwnedFd = worker.into();
    let mut child = Command::new(std::env::current_exe()?)
        .arg(SUPERVISOR_ARG)
        .stdin(Stdio::from(socket))
        .stdout(Stdio::null())
        .stderr(Stdio::from(slave.try_clone()?))
        .spawn()?;
    match receive(&host) {
        Ok(Response::Ready) => Ok((host, child)),
        result => {
            let _ = child.kill();
            let _ = child.wait();
            result.and(Err(io::Error::other("invalid supervisor handshake")))
        }
    }
}

fn receive(socket: &UnixStream) -> io::Result<Response> {
    match protocol::receive(socket)? {
        Some((Response::Error { errno, message }, _)) => {
            Err(errno.map_or_else(|| io::Error::other(message), io::Error::from_raw_os_error))
        }
        Some((response, fds)) if fds.is_empty() => Ok(response),
        _ => Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "terminal supervisor disconnected",
        )),
    }
}

pub(super) fn exchange(
    socket: &UnixStream,
    request: &Request,
    fds: &[i32],
) -> io::Result<Response> {
    protocol::send(socket, request, fds)?;
    receive(socket)
}

/// This entry point runs before creating Tokio threads or installing BrushX signals.
pub(crate) fn run_supervisor() -> io::Result<()> {
    let socket = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    let stderr = io::stderr();
    let tty = stderr.as_fd();
    let setup = (|| -> io::Result<()> {
        setsid()?;
        // The inherited slave belongs to this new process session.
        Errno::result(unsafe { libc::ioctl(tty.as_raw_fd(), libc::TIOCSCTTY, 0) })?;
        // The supervisor hands foreground ownership to groups other than its own.
        unsafe {
            nix::sys::signal::signal(Signal::SIGTTOU, nix::sys::signal::SigHandler::SigIgn)?;
            // Master hangup can arrive before the control socket is closed.
            nix::sys::signal::signal(Signal::SIGHUP, nix::sys::signal::SigHandler::SigIgn)?;
        }
        Ok(())
    })();
    if let Err(error) = setup {
        return protocol::send(&socket, &Response::from(error), &[]);
    }
    protocol::send(&socket, &Response::Ready, &[])?;

    let mut children = HashMap::new();
    let result = serve(&socket, tty, &mut children);
    // A closed host socket ends this workspace's ownership of these groups.
    for pgid in children.into_values().collect::<HashSet<_>>() {
        let _ = killpg(Pid::from_raw(pgid), Signal::SIGHUP);
        let _ = killpg(Pid::from_raw(pgid), Signal::SIGCONT);
    }
    result
}

fn serve(
    socket: &UnixStream,
    tty: std::os::fd::BorrowedFd<'_>,
    children: &mut HashMap<i32, i32>,
) -> io::Result<()> {
    // A finished leader stays waitable until the current launch batch is
    // handed off. This keeps its process group available for the next stage.
    let mut exited_leaders = HashSet::new();
    while let Some((request, fds)) = protocol::receive(socket)? {
        let result = match request {
            Request::Start(program) => {
                if program.join.is_none() {
                    reap_leaders(&mut exited_leaders);
                }
                start_program(program, fds, tty).map(|(pid, pgid)| {
                    children.insert(pid, pgid);
                    Response::Started { pid, pgid }
                })
            }
            Request::Foreground(pgid) => {
                let target = if pgid == 0 {
                    getpid()
                } else {
                    Pid::from_raw(pgid)
                };
                tcsetpgrp(tty, target)
                    .map(|()| {
                        if pgid == 0 {
                            reap_leaders(&mut exited_leaders);
                        }
                        Response::Ready
                    })
                    .map_err(Into::into)
            }
            Request::Collect => collect(children, &mut exited_leaders).map(Response::Statuses),
        };
        protocol::send(socket, &result.unwrap_or_else(Response::from), &[])?;
    }
    Ok(())
}

fn start_program(
    program: Program,
    fds: Vec<OwnedFd>,
    tty: std::os::fd::BorrowedFd<'_>,
) -> io::Result<(i32, i32)> {
    if fds.len() != program.fds.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid supervisor descriptor table",
        ));
    }
    let cwd = Path::new(OsStr::from_bytes(&program.cwd));
    let path = cwd.join(OsStr::from_bytes(&program.path));
    let mut command = Command::new(path);
    command
        .arg0(program.argv0)
        .args(program.args)
        .env_clear()
        .envs(program.env)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(program.join.unwrap_or(0));

    if program.foreground {
        // Keep the slave available before exec, including when stdin is a pipe.
        let above_targets = program.fds.iter().copied().max().unwrap_or(2).max(2) + 1;
        let fd = fcntl(tty, FcntlArg::F_DUPFD_CLOEXEC(above_targets))?;
        // F_DUPFD_CLOEXEC returned a fresh descriptor.
        let terminal = unsafe { std::os::fd::FromRawFd::from_raw_fd(fd) };
        let terminal: OwnedFd = terminal;
        // The hook only uses async-signal-safe terminal and signal operations.
        unsafe {
            command.pre_exec(move || Ok(tcsetpgrp(&terminal, getpid())?));
        }
    }
    let signals = program.ignored_signals;
    // Reset the supervisor's own dispositions, then honor BrushX's ignored signals.
    unsafe {
        command.pre_exec(move || {
            libc::signal(libc::SIGTTOU, libc::SIG_DFL);
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            libc::signal(libc::SIGHUP, libc::SIG_DFL);
            for &signal in &signals {
                if libc::signal(signal, libc::SIG_IGN) == libc::SIG_ERR {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    command
        .fd_mappings(
            fds.into_iter()
                .zip(program.fds)
                .map(|(parent_fd, child_fd)| FdMapping {
                    parent_fd,
                    child_fd,
                })
                .collect(),
        )
        .map_err(io::Error::other)?;
    let pid = command.spawn()?.id() as i32;
    Ok((pid, program.join.unwrap_or(pid)))
}

fn reap_leaders(leaders: &mut HashSet<i32>) {
    for pid in leaders.drain() {
        let _ = waitpid(Pid::from_raw(pid), Some(WaitPidFlag::WNOHANG));
    }
}

fn collect(
    children: &mut HashMap<i32, i32>,
    exited_leaders: &mut HashSet<i32>,
) -> io::Result<Vec<ProcessEvent>> {
    let mut events = Vec::new();
    let mut result = Ok(());
    children.retain(|&pid, group| {
        let observed = child_event(pid, pid == *group);
        match observed {
            Ok(Some(event @ ProcessEvent::Exited { .. })) => {
                if pid == *group {
                    exited_leaders.insert(pid);
                }
                events.push(event);
                false
            }
            Ok(Some(event)) => {
                events.push(event);
                true
            }
            Ok(None) => true,
            Err(error) => {
                result = Err(error);
                true
            }
        }
    });
    result.map(|()| events)
}

fn child_event(pid: i32, leader: bool) -> io::Result<Option<ProcessEvent>> {
    // Check leader exits without reaping first. A separate wait consumes stop
    // and continue notifications so a continued child can be stopped again.
    let status = if leader {
        let flags = WaitPidFlag::WNOHANG | WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT;
        let status = nix::sys::wait::waitid(nix::sys::wait::Id::Pid(Pid::from_raw(pid)), flags)?;
        if status == WaitStatus::StillAlive {
            nix::sys::wait::waitid(
                nix::sys::wait::Id::Pid(Pid::from_raw(pid)),
                WaitPidFlag::WNOHANG | WaitPidFlag::WSTOPPED | WaitPidFlag::WCONTINUED,
            )?
        } else {
            status
        }
    } else {
        waitpid(
            Pid::from_raw(pid),
            Some(WaitPidFlag::WNOHANG | WaitPidFlag::WUNTRACED | WaitPidFlag::WCONTINUED),
        )?
    };
    Ok(match status {
        WaitStatus::Stopped(_, signal) => Some(ProcessEvent::Stopped {
            pid,
            signal: signal as i32,
        }),
        WaitStatus::Continued(_) => Some(ProcessEvent::Continued { pid }),
        WaitStatus::Exited(_, code) => Some(ProcessEvent::Exited {
            pid,
            code: code as u8,
            signal: None,
        }),
        WaitStatus::Signaled(_, signal, _) => Some(ProcessEvent::Exited {
            pid,
            code: 128 + signal as u8,
            signal: Some(signal as i32),
        }),
        _ => None,
    })
}
