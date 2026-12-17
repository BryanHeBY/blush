//! Serves one interactive Lua session and dispatches remote edits at round boundaries.

use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use blush::session_protocol::{self as rpc, Operation, Reply, Request, SessionInfo};
use brush_core::{ShellValue, ShellVariable};
use brush_interactive::session::{RestartDraft, SessionExtensions};
use tokio::{
    net::{UnixListener, UnixStream},
    sync::Semaphore,
    task::JoinHandle,
};

use super::LiveSession;
use crate::ShellRef;

const MAX_PENDING: usize = 16;
const MAX_RESULTS: usize = 64;

pub(crate) async fn start_if_available(
    live: Option<&Arc<LiveSession>>,
    shell: &ShellRef,
) -> Option<Endpoint> {
    match Endpoint::start(live?, shell).await {
        Ok(endpoint) => Some(endpoint),
        Err(error) => {
            eprintln!("blush: local session endpoint unavailable: {error:#}");
            None
        }
    }
}

pub(crate) struct Endpoint {
    path: PathBuf,
    accept: JoinHandle<()>,
}

struct Service {
    id: String,
    extensions: SessionExtensions,
    queue: Mutex<Queue>,
}

#[derive(Default)]
struct Queue {
    next: u64,
    waiting: VecDeque<(u64, String, Vec<String>)>,
    results: BTreeMap<u64, Option<rpc::Evaluation>>,
}

impl Endpoint {
    pub(crate) async fn start(live: &Arc<LiveSession>, shell: &ShellRef) -> Result<Self> {
        let time = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let id = format!("{:x}-{time:x}", std::process::id());
        let path = rpc::session_socket(&id)?;
        let listener = UnixListener::bind(&path)?;
        let service = Arc::new(Service {
            id: id.clone(),
            extensions: live.extensions.clone(),
            queue: Mutex::default(),
        });
        let accept = tokio::spawn(serve(listener, service.clone()));
        let endpoint = Self { path, accept };
        fs::set_permissions(&endpoint.path, fs::Permissions::from_mode(0o600))?;
        {
            let mut shell = shell.lock().await;
            export(&mut shell, rpc::SESSION_ENV, id)?;
            export(
                &mut shell,
                rpc::SOCKET_ENV,
                endpoint.path.to_string_lossy().into_owned(),
            )?;
        }
        // The handler runs once at the round boundary, outside the Shell mutex.
        let pending = Arc::downgrade(&service);
        *live.round_work.lock().unwrap() = Some(Arc::new(move |live| {
            if let Some(service) = pending.upgrade() {
                service.apply_pending(live);
            }
        }));
        Ok(endpoint)
    }
}

fn export(shell: &mut crate::Shell, name: &str, value: String) -> Result<()> {
    let mut variable = ShellVariable::new(ShellValue::String(value));
    variable.export();
    shell.set_env_global(name, variable)?;
    Ok(())
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.accept.abort();
        remove_socket(&self.path);
    }
}

fn remove_socket(path: &Path) {
    let _ = fs::remove_file(path);
}

async fn serve(listener: UnixListener, service: Arc<Service>) {
    let clients = Arc::new(Semaphore::new(32));
    while let Ok((stream, _)) = listener.accept().await {
        if let Ok(permit) = clients.clone().try_acquire_owned() {
            let service = service.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let _ =
                    tokio::time::timeout(Duration::from_secs(3), handle(stream, &service)).await;
            });
        }
    }
}

async fn handle(mut stream: UnixStream, service: &Service) -> Result<()> {
    rpc::verify_peer(&stream)?;
    let Some(request) = rpc::receive::<Request>(&mut stream).await? else {
        return Ok(());
    };
    let answer = if request.version == rpc::VERSION {
        service.respond(request.op)
    } else {
        Reply::Error("incompatible Blush session protocol".into())
    };
    rpc::send(&mut stream, &answer).await?;
    Ok(())
}

impl Service {
    fn respond(&self, operation: Operation) -> Reply {
        match operation {
            Operation::Info => {
                let round = self.extensions.round_snapshot();
                Reply::Info(SessionInfo {
                    id: self.id.clone(),
                    round: round.as_ref().map(|round| round.round),
                    cwd: round.map(|round| round.session.working_dir.clone()),
                })
            }
            Operation::Eval {
                code,
                args,
                restart,
            } => {
                let id = {
                    let mut queue = self.queue.lock().unwrap();
                    if queue
                        .results
                        .values()
                        .filter(|result| result.is_none())
                        .count()
                        >= MAX_PENDING
                    {
                        return Reply::Error("Blush session queue is full".into());
                    }
                    queue.next += 1;
                    let id = queue.next;
                    queue.waiting.push_back((id, code, args));
                    queue.results.insert(id, None);
                    id
                };
                let restarting = restart
                    && self.extensions.input_round().is_some_and(|round| {
                        matches!(
                            self.extensions
                                .request_input_restart(round, RestartDraft::Keep),
                            brush_interactive::session::EditRequest::Queued(_)
                        )
                    });
                Reply::Queued { id, restarting }
            }
            Operation::Result(id) => match self.queue.lock().unwrap().results.get(&id) {
                Some(Some(result)) => Reply::Result(result.clone()),
                Some(None) => Reply::Pending,
                None => Reply::Error(format!("unknown or expired request {id}")),
            },
        }
    }

    fn apply_pending(&self, live: &LiveSession) {
        let pending = std::mem::take(&mut self.queue.lock().unwrap().waiting);
        for (id, code, args) in pending {
            let result = live.evaluate_chunk(&code, &args);
            let mut queue = self.queue.lock().unwrap();
            queue.results.insert(
                id,
                Some(rpc::Evaluation {
                    stdout: result.stdout,
                    error: result.error,
                }),
            );
            let evict = queue.results.len().saturating_sub(MAX_RESULTS);
            let expired: Vec<_> = queue
                .results
                .iter()
                .filter(|(_, result)| result.is_some())
                .take(evict)
                .map(|(id, _)| *id)
                .collect();
            for id in expired {
                queue.results.remove(&id);
            }
        }
    }
}
