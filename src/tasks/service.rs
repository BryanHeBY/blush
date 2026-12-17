//! Owns the task queue, running processes, and replayable PTY output across clients.

use std::{
    collections::{BTreeMap, VecDeque},
    fs::{self, File},
    io,
    os::unix::fs::{FileTypeExt as _, OpenOptionsExt as _, PermissionsExt as _},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result, anyhow, ensure};
use nix::fcntl::{Flock, FlockArg};
use tokio::{
    io::AsyncReadExt as _,
    net::{UnixListener, UnixStream},
    signal::unix::{SignalKind, signal},
    sync::{Notify, Semaphore, watch},
};

use super::{
    Paths, process,
    protocol::{self, Invocation, Operation, Output, Phase, Reply, Request, TaskInfo},
    uid,
};

const PARALLEL: usize = 2;
const MAX_QUEUE: usize = 64;
const MAX_FINISHED: usize = 128;
const OUTPUT_CAPACITY: usize = 256 * 1024;
const OUTPUT_CHUNK: usize = 16 * 1024;

struct Service {
    state: Mutex<Schedule>,
    stop: Notify,
    idle: Notify,
    generation: u64,
}

#[derive(Default)]
struct Schedule {
    tasks: BTreeMap<String, Arc<Task>>,
    queue: VecDeque<(Arc<Task>, Invocation)>,
    running: usize,
    sequence: u64,
    stopping: bool,
}

struct Task {
    data: Mutex<TaskData>,
    updates: watch::Sender<()>,
    cancel: watch::Sender<bool>,
}

struct TaskData {
    info: TaskInfo,
    output: VecDeque<u8>,
    offset: u64,
}

impl Task {
    fn new(id: String, command: String) -> Self {
        Self {
            data: Mutex::new(TaskData {
                info: TaskInfo {
                    id,
                    command,
                    phase: Phase::Queued,
                    submitted_ms: now_ms(),
                    started_ms: None,
                    finished_ms: None,
                },
                output: VecDeque::new(),
                offset: 0,
            }),
            updates: watch::channel(()).0,
            cancel: watch::channel(false).0,
        }
    }

    fn info(&self) -> TaskInfo {
        self.data.lock().unwrap().info.clone()
    }

    fn set_phase(&self, phase: Phase) {
        let mut data = self.data.lock().unwrap();
        if phase == Phase::Running {
            data.info.started_ms = Some(now_ms());
        }
        if phase.finished() {
            data.info.finished_ms = Some(now_ms());
        }
        data.info.phase = phase;
        self.updates.send_replace(());
    }

    fn append(&self, bytes: &[u8]) {
        let mut data = self.data.lock().unwrap();
        data.offset += bytes.len() as u64;
        data.output.extend(bytes);
        let excess = data.output.len().saturating_sub(OUTPUT_CAPACITY);
        data.output.drain(..excess);
        self.updates.send_replace(());
    }

    async fn read(&self, offset: u64, follow: bool) -> Output {
        let mut updates = self.updates.subscribe();
        loop {
            let output = {
                let data = self.data.lock().unwrap();
                let first = data.offset - data.output.len() as u64;
                let start = offset.clamp(first, data.offset);
                let index = (start - first) as usize;
                let count = (data.output.len() - index).min(OUTPUT_CHUNK);
                let next = start + count as u64;
                Output {
                    start,
                    next,
                    bytes: data.output.range(index..index + count).copied().collect(),
                    finished: data.info.phase.finished() && next == data.offset,
                }
            };
            if !follow || !output.bytes.is_empty() || output.finished {
                return output;
            }
            // A subscription made before reading the snapshot also sees concurrent writes.
            let _ = updates.changed().await;
        }
    }

    async fn wait(&self) -> TaskInfo {
        let mut updates = self.updates.subscribe();
        loop {
            let info = self.info();
            if info.phase.finished() {
                return info;
            }
            let _ = updates.changed().await;
        }
    }
}

impl Service {
    fn new() -> Self {
        let generation = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        Self {
            state: Mutex::new(Schedule::default()),
            stop: Notify::new(),
            idle: Notify::new(),
            generation,
        }
    }

    fn submit(self: &Arc<Self>, invocation: Invocation) -> Result<TaskInfo> {
        invocation.validate()?;
        let mut state = self.state.lock().unwrap();
        ensure!(!state.stopping, "task service is stopping");
        ensure!(state.queue.len() < MAX_QUEUE, "task queue is full");
        state.sequence += 1;
        let id = format!("{:016x}-{:016x}", self.generation, state.sequence);
        let task = Arc::new(Task::new(id.clone(), invocation.label()));
        state.tasks.insert(id, task.clone());
        state.queue.push_back((task.clone(), invocation));
        self.dispatch(&mut state);
        Ok(task.info())
    }

    fn dispatch(self: &Arc<Self>, state: &mut Schedule) {
        while !state.stopping && state.running < PARALLEL {
            let Some((task, invocation)) = state.queue.pop_front() else {
                break;
            };
            state.running += 1;
            task.set_phase(Phase::Running);
            let service = self.clone();
            tokio::spawn(async move {
                let phase = process::execute(invocation, task.cancel.subscribe(), |bytes| {
                    task.append(bytes)
                })
                .await;
                service.completed(&task, phase);
            });
        }
    }

    fn completed(self: &Arc<Self>, task: &Task, phase: Phase) {
        let mut state = self.state.lock().unwrap();
        let phase = if task.info().phase == Phase::Cancelling {
            Phase::Cancelled
        } else {
            phase
        };
        task.set_phase(phase);
        state.running -= 1;
        state.prune();
        self.dispatch(&mut state);
        if state.running == 0 {
            self.idle.notify_one();
        }
    }

    fn task(&self, id: &str) -> Result<Arc<Task>> {
        self.state
            .lock()
            .unwrap()
            .tasks
            .get(id)
            .cloned()
            .ok_or_else(|| anyhow!("unknown task {id}"))
    }

    fn cancel(&self, id: &str) -> Result<TaskInfo> {
        let mut state = self.state.lock().unwrap();
        let task = state
            .tasks
            .get(id)
            .cloned()
            .ok_or_else(|| anyhow!("unknown task {id}"))?;
        match task.info().phase {
            Phase::Queued => {
                state
                    .queue
                    .retain(|(queued, _)| !Arc::ptr_eq(queued, &task));
                task.set_phase(Phase::Cancelled);
                state.prune();
            }
            Phase::Running => {
                task.set_phase(Phase::Cancelling);
                task.cancel.send_replace(true);
            }
            _ => {}
        }
        Ok(task.info())
    }

    fn request_stop(&self) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        ensure!(
            state.running == 0 && state.queue.is_empty(),
            "task service still has active tasks"
        );
        state.stopping = true;
        Ok(())
    }

    async fn terminate(&self) {
        {
            let mut state = self.state.lock().unwrap();
            state.stopping = true;
            for (task, _) in state.queue.drain(..) {
                task.set_phase(Phase::Cancelled);
            }
            for task in state
                .tasks
                .values()
                .filter(|task| task.info().phase == Phase::Running)
            {
                task.set_phase(Phase::Cancelling);
                task.cancel.send_replace(true);
            }
        }
        loop {
            let notified = self.idle.notified();
            if self.state.lock().unwrap().running == 0 {
                break;
            }
            notified.await;
        }
    }

    async fn handle(self: &Arc<Self>, op: Operation) -> Result<Reply> {
        Ok(match op {
            Operation::Submit(invocation) => Reply::Task(self.submit(invocation)?),
            Operation::List => Reply::Tasks(
                self.state
                    .lock()
                    .unwrap()
                    .tasks
                    .values()
                    .map(|task| task.info())
                    .collect(),
            ),
            Operation::Status(id) => Reply::Task(self.task(&id)?.info()),
            Operation::Wait(id) => Reply::Task(self.task(&id)?.wait().await),
            Operation::Read { id, offset, follow } => {
                Reply::Output(self.task(&id)?.read(offset, follow).await)
            }
            Operation::Cancel(id) => Reply::Task(self.cancel(&id)?),
            Operation::Stop => {
                self.request_stop()?;
                Reply::Stopping
            }
        })
    }
}

impl Schedule {
    fn prune(&mut self) {
        let finished: Vec<_> = self
            .tasks
            .iter()
            .filter(|(_, task)| task.info().phase.finished())
            .map(|(id, _)| id.clone())
            .collect();
        let count = finished.len().saturating_sub(MAX_FINISHED);
        for id in finished.into_iter().take(count) {
            self.tasks.remove(&id);
        }
    }
}

async fn serve_connection(mut conn: UnixStream, service: Arc<Service>) -> Result<()> {
    ensure!(
        conn.peer_cred()?.uid() == uid(),
        "task service peer UID does not match"
    );
    while let Some(request) = protocol::receive::<Request>(&mut conn).await? {
        let reply = if request.version == protocol::VERSION {
            // Free a waiting connection when its client exits. Clients send
            // the next request after reading this reply.
            let mut unexpected = [0; 1];
            tokio::select! {
                biased;
                result = service.handle(request.operation) => {
                    result.unwrap_or_else(|error| Reply::Error(error.to_string()))
                }
                _ = conn.read(&mut unexpected) => return Ok(()),
            }
        } else {
            Reply::Error("incompatible task service protocol version".into())
        };
        let sent = protocol::send(&mut conn, &reply).await;
        if matches!(reply, Reply::Stopping) {
            service.stop.notify_one();
            return Ok(sent?);
        }
        sent?;
    }
    Ok(())
}

pub(super) async fn serve(paths: Paths) -> Result<()> {
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(&paths.lock)?;
    let _lock = match Flock::lock(lock, FlockArg::LockExclusiveNonblock) {
        Ok(lock) => lock,
        Err((_, error)) if error == nix::errno::Errno::EWOULDBLOCK => return Ok(()),
        Err((_, error)) => return Err(error.into()),
    };
    // Only the lock owner may remove a socket left by a previous process.
    match fs::symlink_metadata(&paths.socket) {
        Ok(metadata) => {
            ensure!(
                metadata.file_type().is_socket(),
                "task socket path is not a socket"
            );
            fs::remove_file(&paths.socket).context("removing stale task service socket")?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("checking the task service socket path"),
    }
    let listener = UnixListener::bind(&paths.socket).context("binding the task service socket")?;
    let _socket = SocketCleanup(&paths.socket);
    fs::set_permissions(&paths.socket, fs::Permissions::from_mode(0o600))?;
    let service = Arc::new(Service::new());
    let clients = Arc::new(Semaphore::new(128));
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    loop {
        tokio::select! {
            biased;
            () = service.stop.notified() => break,
            _ = terminate.recv() => break,
            _ = interrupt.recv() => break,
            accepted = listener.accept() => {
                let (conn, _) = accepted?;
                if let Ok(permit) = clients.clone().try_acquire_owned() {
                    let service = service.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let _ = serve_connection(conn, service).await;
                    });
                }
            }
        }
    }
    service.terminate().await;
    Ok(())
}

struct SocketCleanup<'a>(&'a std::path::Path);

impl Drop for SocketCleanup<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0);
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
