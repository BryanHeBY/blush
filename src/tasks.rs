//! Implements the explicit standalone task command and Linux service discovery.

mod process;
mod protocol;
mod service;

use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Write as _},
    os::unix::{
        ffi::{OsStrExt as _, OsStringExt as _},
        fs::{DirBuilderExt as _, MetadataExt as _},
        process::CommandExt as _,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context as _, Result, bail, ensure};
use nix::{errno::Errno, libc};
use tokio::{net::UnixStream, time::Instant};

use protocol::{Invocation, Operation, Phase, Reply, Request, TaskInfo};

const SERVICE_ARG: &str = "--blush-internal-task-service";
const START_TIMEOUT: Duration = Duration::from_secs(3);
const HELP: &str = "Usage: blush --task submit -- PROGRAM [ARGS...]
       blush --task list
       blush --task status ID
       blush --task logs ID [--follow]
       blush --task wait ID
       blush --task cancel ID
       blush --task serve
       blush --task stop";

pub(crate) fn recognizes(first: Option<&OsString>) -> bool {
    first.is_some_and(|arg| arg == "--task" || arg == SERVICE_ARG)
}

pub(crate) fn run(args: &[OsString]) -> Result<u8> {
    if matches!(args, [arg] if arg == SERVICE_ARG) {
        return runtime()?
            .block_on(async { service::serve(Paths::resolve()?).await })
            .map(|()| 0);
    }
    let action = Action::parse(&args[1..])?;
    if matches!(action, Action::Help) {
        println!("{HELP}");
        return Ok(0);
    }
    runtime()?.block_on(action.run(Paths::resolve()?))
}

fn runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

enum Action<'a> {
    Help,
    Serve,
    Submit(&'a [OsString]),
    List,
    Status(&'a str),
    Logs { id: &'a str, follow: bool },
    Wait(&'a str),
    Cancel(&'a str),
    Stop,
}

fn task_id(id: &OsStr) -> Result<&str> {
    id.to_str()
        .filter(|id| !id.is_empty())
        .context("invalid task ID")
}

impl<'a> Action<'a> {
    fn parse(args: &'a [OsString]) -> Result<Self> {
        let action = args.first().and_then(|arg| arg.to_str());
        Ok(match (action, args.get(1..).unwrap_or_default()) {
            (None | Some("help" | "--help" | "-h"), []) => Self::Help,
            (Some("serve"), []) => Self::Serve,
            (Some("submit"), [separator, argv @ ..]) if separator == "--" && !argv.is_empty() => {
                Self::Submit(argv)
            }
            (Some("list"), []) => Self::List,
            (Some("status"), [id]) => Self::Status(task_id(id)?),
            (Some("logs"), [id]) => Self::Logs {
                id: task_id(id)?,
                follow: false,
            },
            (Some("logs"), [id, flag]) if flag == "--follow" => Self::Logs {
                id: task_id(id)?,
                follow: true,
            },
            (Some("wait"), [id]) => Self::Wait(task_id(id)?),
            (Some("cancel"), [id]) => Self::Cancel(task_id(id)?),
            (Some("stop"), []) => Self::Stop,
            _ => bail!("{HELP}"),
        })
    }

    async fn run(self, paths: Paths) -> Result<u8> {
        let auto_start = matches!(self, Self::Submit(_));
        let operation = match self {
            Self::Help => unreachable!(),
            Self::Serve => {
                service::serve(paths).await?;
                return Ok(0);
            }
            Self::Submit(argv) => Operation::Submit(Invocation {
                argv: argv.iter().map(|arg| arg.as_bytes().to_vec()).collect(),
                cwd: env::current_dir()?.into_os_string().into_vec(),
                env: env::vars_os()
                    .map(|(key, value)| (key.into_vec(), value.into_vec()))
                    .collect(),
            }),
            Self::List => Operation::List,
            Self::Status(id) => Operation::Status(id.to_owned()),
            Self::Logs { id, follow } => {
                let mut conn = connect(&paths.socket, false).await?;
                logs(&mut conn, id, follow).await?;
                return Ok(0);
            }
            Self::Wait(id) => Operation::Wait(id.to_owned()),
            Self::Cancel(id) => Operation::Cancel(id.to_owned()),
            Self::Stop => Operation::Stop,
        };
        let mut conn = match connect(&paths.socket, auto_start).await {
            Ok(conn) => conn,
            Err(error) if matches!(self, Self::List | Self::Stop) && unavailable(&error) => {
                return Ok(0);
            }
            Err(error) => return Err(error.into()),
        };
        match exchange(&mut conn, operation).await? {
            Reply::Task(task) if auto_start => println!("{}", task.id),
            Reply::Task(task) if matches!(self, Self::Wait(_)) => {
                return task.phase.status().context("task has not finished");
            }
            Reply::Task(task) => print_task(&task),
            Reply::Tasks(tasks) => {
                for task in &tasks {
                    print_task(task);
                }
            }
            Reply::Stopping => {}
            _ => bail!("unexpected task service response"),
        }
        Ok(0)
    }
}

async fn logs(conn: &mut UnixStream, id: &str, follow: bool) -> Result<()> {
    let mut next = 0;
    let mut stdout = io::stdout().lock();
    loop {
        let Reply::Output(output) = exchange(
            conn,
            Operation::Read {
                id: id.to_owned(),
                offset: next,
                follow,
            },
        )
        .await?
        else {
            bail!("unexpected task service response");
        };
        if next < output.start {
            eprintln!(
                "blush: {} earlier output bytes expired",
                output.start - next
            );
        }
        stdout.write_all(&output.bytes)?;
        stdout.flush()?;
        next = output.next;
        if output.finished || (!follow && output.bytes.is_empty()) {
            return Ok(());
        }
    }
}

fn print_task(task: &TaskInfo) {
    let phase = match &task.phase {
        Phase::Queued => "queued".into(),
        Phase::Running => "running".into(),
        Phase::Cancelling => "cancelling".into(),
        Phase::Exited {
            code: Some(code), ..
        } => format!("exit {code}"),
        Phase::Exited {
            signal: Some(signal),
            ..
        } => format!("signal {signal}"),
        Phase::Exited { .. } => "exited".into(),
        Phase::Failed { message, .. } => format!("failed ({message})"),
        Phase::Cancelled => "cancelled".into(),
    };
    println!("{}\t{}\t{}", task.id, phase, task.command);
}

async fn exchange(conn: &mut UnixStream, operation: Operation) -> Result<Reply> {
    protocol::send(
        conn,
        &Request {
            version: protocol::VERSION,
            operation,
        },
    )
    .await?;
    match protocol::receive(conn).await? {
        Some(Reply::Error(error)) => bail!("{error}"),
        Some(reply) => Ok(reply),
        None => bail!("task service disconnected"),
    }
}

async fn connect(socket: &Path, auto_start: bool) -> io::Result<UnixStream> {
    match verified_connect(socket).await {
        Err(error) if auto_start && unavailable(&error) => {}
        Err(error) if unavailable(&error) => {
            return Err(io::Error::new(error.kind(), "task service is not running"));
        }
        result => return result,
    }

    let mut command = Command::new(env::current_exe()?);
    command
        .arg(SERVICE_ARG)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Detach the service from the submitting terminal before running any service code.
    unsafe {
        command.pre_exec(|| {
            Errno::result(libc::setsid())?;
            Ok(())
        });
    }
    let mut process = command.spawn()?;
    let deadline = Instant::now() + START_TIMEOUT;
    while Instant::now() < deadline {
        match verified_connect(socket).await {
            Ok(conn) => {
                // A racing invocation might have started the service instead.
                let _ = process.try_wait();
                return Ok(conn);
            }
            Err(error) if unavailable(&error) => {}
            Err(error) => return Err(error),
        }
        if process.try_wait()?.is_some_and(|status| !status.success()) {
            return Err(io::Error::other("task service failed to start"));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "task service did not start",
    ))
}

async fn verified_connect(socket: &Path) -> io::Result<UnixStream> {
    let peer = UnixStream::connect(socket).await?;
    if peer.peer_cred()?.uid() != uid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "task service peer UID does not match",
        ));
    }
    Ok(peer)
}

fn unavailable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

pub(super) struct Paths {
    socket: PathBuf,
    lock: PathBuf,
}

impl Paths {
    fn resolve() -> Result<Self> {
        let dir = match env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty()) {
            Some(dir) => {
                let path = PathBuf::from(dir);
                ensure!(path.is_absolute(), "XDG_RUNTIME_DIR must be absolute");
                verify_directory(&path, 0o022)?;
                path.join("blush-tasks")
            }
            None => PathBuf::from("/tmp").join(format!("blush-tasks-{}", uid())),
        };
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).with_context(|| format!("creating {}", dir.display())),
        }
        verify_directory(&dir, 0o077)?;
        Ok(Self {
            socket: dir.join("service.sock"),
            lock: dir.join("service.lock"),
        })
    }
}

fn verify_directory(dir: &Path, forbidden_mode: u32) -> Result<()> {
    let metadata =
        fs::symlink_metadata(dir).with_context(|| format!("opening {}", dir.display()))?;
    ensure!(
        metadata.is_dir() && metadata.uid() == uid() && metadata.mode() & forbidden_mode == 0,
        "task runtime directory has unsafe ownership or permissions: {}",
        dir.display()
    );
    Ok(())
}

pub(super) fn uid() -> u32 {
    // geteuid has no preconditions and returns the effective UID for peer credentials.
    unsafe { libc::geteuid() }
}
