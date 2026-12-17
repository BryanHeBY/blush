//! Adapts BrushX launch and job-control hooks to Blush's per-command PTYs.

use std::{
    collections::HashMap,
    io,
    os::{
        fd::AsRawFd,
        unix::{ffi::OsStrExt, net::UnixStream},
    },
    process::Child,
    sync::{Arc, Mutex, Weak, atomic::AtomicU64},
    time::Duration,
};

use brush_core::{
    ExecutionResult,
    extensions::{DefaultProcessLauncher, ProcessLauncher},
    processes::{ChildProcess, ExecutionId, LaunchRequest, ManagedJobControl, ProcessGroup},
    traps::TrapSignal,
};
use brush_interactive::session::CommandIo;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use tokio::sync::{mpsc, oneshot, watch};

use super::{
    protocol::{ProcessEvent, Program, Request, Response},
    pty::{self, Pty, Size},
    supervisor,
};

#[derive(Clone, Default)]
pub(crate) struct Launcher(Arc<Mutex<HostState>>);

#[derive(Default)]
struct HostState {
    terminals: HashMap<ExecutionId, Weak<Terminal>>,
    focus: Option<(ExecutionId, i32)>,
    closed: bool,
}

pub(super) struct Terminal {
    pub pty: Pty,
    id: ExecutionId,
    host: Weak<Mutex<HostState>>,
    supervisor: Mutex<Option<Supervisor>>,
}

struct Supervisor {
    socket: UnixStream,
    children: HashMap<i32, ChildStatus>,
}

struct ChildStatus {
    stopped: mpsc::UnboundedSender<i32>,
    exited: oneshot::Sender<(ExecutionResult, Option<i32>)>,
    pgid: i32,
    kill_on_drop: bool,
}

impl Launcher {
    pub(super) fn open(
        &self,
        id: ExecutionId,
        size: Size,
        shutdown: watch::Receiver<bool>,
        redraw: Arc<AtomicU64>,
    ) -> io::Result<(Arc<Terminal>, CommandIo)> {
        let (pty, slave) = Pty::open(size, shutdown, redraw)?;
        let terminal = Arc::new(Terminal {
            id,
            pty,
            host: Arc::downgrade(&self.0),
            supervisor: Mutex::new(None),
        });
        let mut host = self.0.lock().unwrap();
        host.terminals
            .retain(|_, terminal| terminal.strong_count() > 0);
        host.terminals.insert(id, Arc::downgrade(&terminal));
        Ok((terminal, pty::inherited_io(slave, true)?))
    }

    pub(super) fn foreground(&self) -> Option<(ExecutionId, Arc<Terminal>)> {
        let host = self.0.lock().unwrap();
        let (id, _) = host.focus?;
        Some((id, host.terminals.get(&id)?.upgrade()?))
    }

    pub(super) fn close(&self) {
        let mut state = self.0.lock().unwrap();
        state.closed = true;
        state.focus = None;
        let terminals = std::mem::take(&mut state.terminals);
        drop(state);
        for terminal in terminals
            .into_values()
            .filter_map(|terminal| terminal.upgrade())
        {
            terminal.supervisor.lock().unwrap().take();
        }
    }

    fn launch(&self, request: LaunchRequest) -> io::Result<ChildProcess> {
        if !request.host_owns_terminal || request.execution_id.is_none() {
            return DefaultProcessLauncher.spawn(request);
        }
        let terminal = request
            .execution_id
            .and_then(|id| self.0.lock().unwrap().terminals.get(&id)?.upgrade());
        terminal.ok_or(io::ErrorKind::BrokenPipe)?.spawn(request)
    }
}

impl ProcessLauncher for Launcher {
    fn spawn(&self, request: LaunchRequest) -> io::Result<ChildProcess> {
        self.launch(request)
    }

    async fn spawn_async(&self, request: LaunchRequest) -> io::Result<ChildProcess> {
        if request.host_owns_terminal && request.execution_id.is_some() {
            let launcher = self.clone();
            tokio::task::spawn_blocking(move || launcher.launch(request)).await?
        } else {
            DefaultProcessLauncher.spawn_async(request).await
        }
    }

    fn exec(&self, request: LaunchRequest) -> io::Error {
        if request.host_owns_terminal {
            return io::Error::new(
                io::ErrorKind::Unsupported,
                "exec would replace the workspace",
            );
        }
        DefaultProcessLauncher.exec(request)
    }
}

impl Terminal {
    fn spawn(self: Arc<Self>, request: LaunchRequest) -> io::Result<ChildProcess> {
        let foreground =
            !request.in_background && !matches!(request.process_group, ProcessGroup::Join(_));
        let mut targets = Vec::new();
        let mut descriptors = Vec::new();
        for (target, file) in request.open_files.iter_fds() {
            targets.push(target);
            descriptors.push(
                file.try_borrow_as_fd()
                    .map_err(io::Error::other)?
                    .as_raw_fd(),
            );
        }
        let program = Program {
            path: request.program.as_os_str().as_bytes().to_vec(),
            cwd: request.working_dir.as_os_str().as_bytes().to_vec(),
            argv0: request.argv0,
            args: request.args,
            env: request.env,
            fds: targets,
            join: match request.process_group {
                ProcessGroup::Join(pgid) => Some(pgid),
                _ => None,
            },
            foreground,
            ignored_signals: request
                .ignored_signals
                .into_iter()
                .filter_map(|signal| i32::try_from(signal).ok())
                .collect(),
        };
        let mut guard = self.supervisor.lock().unwrap();
        if self
            .host
            .upgrade()
            .is_none_or(|host| host.lock().unwrap().closed)
        {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if guard.is_none() {
            let slave = self.pty.slave.upgrade().ok_or(io::ErrorKind::BrokenPipe)?;
            let (socket, child) = supervisor::start(&slave)?;
            *guard = Some(Supervisor {
                socket,
                children: HashMap::new(),
            });
            let terminal = self.clone();
            tokio::runtime::Handle::current().spawn_blocking(move || terminal.monitor(child));
        }
        let supervisor = guard.as_mut().unwrap();
        let Response::Started { pid, pgid } =
            supervisor::exchange(&supervisor.socket, &Request::Start(program), &descriptors)?
        else {
            return Err(io::Error::other("missing terminal launch acknowledgement"));
        };
        let (stop_tx, stop_rx) = mpsc::unbounded_channel();
        let (exit_tx, exit_rx) = oneshot::channel();
        supervisor.children.insert(
            pid,
            ChildStatus {
                stopped: stop_tx,
                exited: exit_tx,
                pgid,
                kill_on_drop: request.kill_on_drop,
            },
        );
        if foreground {
            self.focus(pgid, true);
        }
        drop(guard);

        let job = Arc::new(JobControl {
            terminal: self,
            pgid,
        });
        Ok(ChildProcess::from_managed(
            async move {
                exit_rx
                    .await
                    .map_err(|_| io::Error::other("terminal supervisor lost child status"))
            },
            stop_rx,
            job,
            Some(pid),
            Some(pgid),
        ))
    }

    fn focus(&self, pgid: i32, foreground: bool) {
        if let Some(host) = self.host.upgrade() {
            let mut host = host.lock().unwrap();
            let owner = (self.id, pgid);
            if foreground {
                host.focus = Some(owner);
            } else if host.focus == Some(owner) {
                host.focus = None;
            }
        }
    }

    fn monitor(&self, mut child: Child) {
        loop {
            let keep_running = self.collect();
            if !keep_running {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let _ = child.wait();
    }

    fn collect(&self) -> bool {
        let mut guard = self.supervisor.lock().unwrap();
        let Some(supervisor) = guard.as_mut() else {
            return false;
        };
        let result = supervisor::exchange(&supervisor.socket, &Request::Collect, &[]);
        if let Ok(Response::Statuses(events)) = result {
            for event in events {
                match event {
                    ProcessEvent::Stopped { pid, signal } => {
                        if let Some(child) = supervisor.children.get(&pid) {
                            let _ = child.stopped.send(signal);
                        }
                    }
                    ProcessEvent::Exited { pid, code, signal } => {
                        if let Some(child) = supervisor.children.remove(&pid) {
                            let _ = child.exited.send((ExecutionResult::new(code), signal));
                        }
                    }
                    ProcessEvent::Continued { pid: _ } => {}
                }
            }
            for (&pid, child) in &mut supervisor.children {
                if child.kill_on_drop && child.exited.is_closed() {
                    let _ = nix::sys::signal::kill(Pid::from_raw(pid), Signal::SIGKILL);
                    child.kill_on_drop = false;
                }
            }
            if !supervisor.children.is_empty() || self.pty.slave.strong_count() != 0 {
                return true;
            }
        }
        if let Some(host) = self.host.upgrade() {
            let mut host = host.lock().unwrap();
            if host.focus.is_some_and(|(id, _)| id == self.id) {
                host.focus = None;
            }
        }
        *guard = None; // Closing the control socket releases the supervisor's slave.
        false
    }
}

struct JobControl {
    terminal: Arc<Terminal>,
    pgid: i32,
}

impl ManagedJobControl for JobControl {
    fn set_foreground(&self, foreground: bool) -> io::Result<()> {
        let guard = self.terminal.supervisor.lock().unwrap();
        if let Some(supervisor) = guard.as_ref() {
            // Multiple process groups can belong to commands on the same input line.
            // A late release must never steal the PTY from a newer foreground group.
            let owns_focus = self.terminal.host.upgrade().is_some_and(|host| {
                host.lock().unwrap().focus == Some((self.terminal.id, self.pgid))
            });
            if foreground || owns_focus {
                let pgid = if foreground { self.pgid } else { 0 };
                supervisor::exchange(&supervisor.socket, &Request::Foreground(pgid), &[])?;
            }
        } else if foreground {
            return Err(io::Error::from_raw_os_error(nix::libc::ESRCH));
        }
        self.terminal.focus(self.pgid, foreground);
        Ok(())
    }

    fn resume(&self) -> io::Result<()> {
        Ok(killpg(Pid::from_raw(self.pgid), Signal::SIGCONT)?)
    }

    fn signal(&self, signal: TrapSignal) -> io::Result<()> {
        let number = i32::try_from(signal).map_err(|_| io::ErrorKind::InvalidInput)?;
        Ok(killpg(Pid::from_raw(self.pgid), Signal::try_from(number)?)?)
    }

    fn check_signalable(&self) -> io::Result<()> {
        let guard = self.terminal.supervisor.lock().unwrap();
        if guard.as_ref().is_some_and(|supervisor| {
            supervisor
                .children
                .values()
                .any(|child| child.pgid == self.pgid)
        }) {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(nix::libc::ESRCH))
        }
    }
}
