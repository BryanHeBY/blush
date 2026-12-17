//! Runs Lua's native command queries asynchronously and keeps their latest results for the VM.

use std::{
    collections::VecDeque,
    io,
    path::PathBuf,
    process::{ExitStatus, Stdio},
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

use crate::{Shell, ShellRef};
use brush_core::ShellValue;
use brush_interactive::session::{InputRoundId, InputRoundSnapshot};
use mlua::{Lua, Table, Value};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _},
    process::Command,
    runtime::Handle,
    task::AbortHandle,
};

const CACHE_SIZE: usize = 16;
const OUTPUT_LIMIT: usize = 64 * 1024;
const TIME_LIMIT: Duration = Duration::from_secs(5);

/// Refreshes just the editor round that requested a result.
#[derive(Clone)]
pub(super) struct RefreshTarget {
    session: Weak<super::LiveSession>,
    round: InputRoundId,
}

impl RefreshTarget {
    pub(super) fn round(&self) -> InputRoundId {
        self.round
    }
    pub(super) fn current(state: &Mutex<super::State>) -> Option<Self> {
        let session = state.lock().unwrap().live.as_ref()?.clone();
        let round = session.upgrade()?.extensions.input_round()?;
        Some(Self { session, round })
    }

    pub(super) fn notify(&self) {
        if let Some(session) = self.session.upgrade() {
            session.extensions.request_presentation_refresh(self.round);
        }
    }
}

pub(super) fn install(
    lua: &Lua,
    shell: &Table,
    brush: Option<&ShellRef>,
    state: &Arc<Mutex<super::State>>,
) -> mlua::Result<()> {
    let brush = brush.map(Arc::downgrade).unwrap_or_default();
    let state = state.clone();
    let cache = Arc::new(QueryCache::default());
    shell.set(
        "query",
        lua.create_function(move |lua, argv: Table| {
            let (program, args) = parse_argv(argv)?;
            let query = if let Some(round) = super::round_snapshot(&state) {
                Query::from_round(&round, program, args)
            } else {
                let brush = brush
                    .upgrade()
                    .ok_or_else(|| mlua::Error::runtime("the shell session is unavailable"))?;
                let brush = brush
                    .try_lock()
                    .map_err(|_| mlua::Error::runtime("shell is busy"))?;
                Query::new(&brush, program, args)
            };
            cache
                .refresh(query, QueryPolicy::default())?
                .map(|result| encode_result(lua, &result))
                .transpose()
        })?,
    )
}

fn parse_argv(argv: Table) -> mlua::Result<(String, Vec<String>)> {
    let invalid = || mlua::Error::runtime("b.shell.query() expects a nonempty array of strings");
    let len = argv.raw_len();
    if len == 0 {
        return Err(invalid());
    }
    for pair in argv.pairs::<Value, Value>() {
        let (key, _) = pair?;
        if !matches!(key, Value::Integer(index) if usize::try_from(index).is_ok_and(|index| (1..=len).contains(&index)))
        {
            return Err(invalid());
        }
    }
    let read_arg = |index| {
        let Value::String(value) = argv.raw_get::<Value>(index)? else {
            return Err(invalid());
        };
        let value = value.to_str()?;
        Ok(value.to_owned())
    };
    let program = read_arg(1)?;
    if program.is_empty() {
        return Err(mlua::Error::runtime("query executable must not be empty"));
    }
    let args = (2..=len).map(read_arg).collect::<mlua::Result<_>>()?;
    Ok((program, args))
}

#[derive(PartialEq, Eq)]
pub(super) struct Query {
    program: String,
    args: Vec<String>,
    cwd: PathBuf,
    env: QueryEnvironment,
}

pub(super) type QueryEnvironment = Arc<[(String, String)]>;

impl Query {
    pub(super) fn from_round(
        round: &InputRoundSnapshot,
        program: String,
        args: Vec<String>,
    ) -> Self {
        Self::with_round_env(round, Self::round_env(round), program, args)
    }

    pub(super) fn round_env(round: &InputRoundSnapshot) -> QueryEnvironment {
        let mut env: Vec<_> = round
            .exported_env()
            .filter(|(key, _)| *key != "_")
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect();
        env.sort_unstable();
        env.into()
    }

    pub(super) fn with_round_env(
        round: &InputRoundSnapshot,
        env: QueryEnvironment,
        program: String,
        args: Vec<String>,
    ) -> Self {
        Self {
            program,
            args,
            cwd: round.session.working_dir.clone(),
            env,
        }
    }

    fn new(shell: &Shell, program: String, args: Vec<String>) -> Self {
        let mut env: Vec<_> = shell
            .env()
            .iter_exported()
            .filter_map(|(name, variable)| {
                // The last Bash command changes `_` independently of this native query.
                if name != "_"
                    && let ShellValue::String(value) = variable.resolve_value(shell)
                {
                    Some((name.clone(), value))
                } else {
                    None
                }
            })
            .collect();
        env.sort_unstable();
        Self {
            program,
            args,
            cwd: shell.working_dir().to_owned(),
            env: env.into(),
        }
    }
}

pub(super) struct Output {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    stderr: Vec<u8>,
}

pub(super) type QueryResult = io::Result<Output>;

#[derive(Default)]
pub(super) struct QueryCache {
    entries: Mutex<VecDeque<(Arc<Query>, Entry)>>,
}

pub(super) struct QueryPolicy {
    pub ttl: Duration,
    pub timeout: Duration,
    pub refresh: Option<RefreshTarget>,
    pub refresh_each_round: bool,
}

impl Default for QueryPolicy {
    fn default() -> Self {
        Self {
            ttl: Duration::ZERO,
            timeout: TIME_LIMIT,
            refresh: None,
            refresh_each_round: false,
        }
    }
}

#[derive(Default)]
struct Entry {
    result: Option<Arc<QueryResult>>,
    running: Option<AbortHandle>,
    completed: Option<Instant>,
    refresh: Option<RefreshTarget>,
    round: Option<InputRoundId>,
}

impl Drop for Entry {
    fn drop(&mut self) {
        if let Some(task) = self.running.take() {
            task.abort();
        }
    }
}

impl QueryCache {
    pub(super) fn refresh(
        self: &Arc<Self>,
        query: Query,
        policy: QueryPolicy,
    ) -> mlua::Result<Option<Arc<QueryResult>>> {
        let runtime = Handle::try_current().map_err(mlua::Error::external)?;
        let mut entries = self.entries.lock().expect("query cache");
        let existing = entries.iter().position(|(key, _)| **key == query);
        let (query, mut entry) = if let Some(index) = existing {
            entries.remove(index).expect("existing query")
        } else {
            if entries.len() == CACHE_SIZE {
                let idle = entries
                    .iter()
                    .position(|(_, entry)| entry.running.is_none())
                    .ok_or_else(|| mlua::Error::runtime("too many active command queries"))?;
                entries.remove(idle);
            }
            (Arc::new(query), Entry::default())
        };

        let round = policy.refresh.as_ref().map(RefreshTarget::round);
        let fresh = (!policy.refresh_each_round || entry.round == round)
            && entry
                .completed
                .is_some_and(|completed| completed.elapsed() < policy.ttl);
        if !fresh && policy.refresh.is_some() {
            entry.refresh = policy.refresh;
            entry.round = round;
        }
        if entry.running.is_none() && !fresh {
            let cache = Arc::downgrade(self);
            let request = Arc::clone(&query);
            entry.running = Some(
                runtime
                    .spawn(async move {
                        let result = tokio::time::timeout(policy.timeout, run_query(&request))
                            .await
                            .unwrap_or_else(|_| {
                                Err(io::Error::new(
                                    io::ErrorKind::TimedOut,
                                    "command query timed out",
                                ))
                            });
                        if let Some(cache) = cache.upgrade() {
                            cache.complete(&request, result);
                        }
                    })
                    .abort_handle(),
            );
        }
        let result = entry.result.clone();
        entries.push_back((query, entry));
        Ok(result)
    }

    fn complete(&self, query: &Arc<Query>, result: QueryResult) {
        let mut entries = self.entries.lock().expect("query cache");
        let notify = entries
            .iter_mut()
            .find(|(key, _)| Arc::ptr_eq(key, query))
            .and_then(|(_, entry)| {
                entry.result = Some(Arc::new(result));
                entry.running = None;
                entry.completed = Some(Instant::now());
                entry.refresh.take()
            });
        drop(entries);
        if let Some(notify) = notify {
            notify.notify();
        }
    }
}

async fn run_query(query: &Query) -> QueryResult {
    let mut command = Command::new(&query.program);
    command
        .args(&query.args)
        .current_dir(&query.cwd)
        .env_clear()
        .envs(query.env.iter().map(|(name, value)| (name, value)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Query children do not share the interactive shell's foreground process group.
    #[cfg(unix)]
    command.process_group(0);

    let mut child = command.spawn()?;
    let stdout = child.stdout.take().expect("piped query stdout");
    let stderr = child.stderr.take().expect("piped query stderr");
    let (stdout, stderr, status) =
        tokio::try_join!(read_stream(stdout), read_stream(stderr), child.wait())?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

async fn read_stream(stream: impl AsyncRead + Unpin) -> io::Result<Vec<u8>> {
    let mut output = Vec::new();
    stream
        .take(OUTPUT_LIMIT as u64 + 1)
        .read_to_end(&mut output)
        .await?;
    if output.len() > OUTPUT_LIMIT {
        return Err(io::Error::other("command query exceeded the output limit"));
    }
    Ok(output)
}

fn encode_result(lua: &Lua, result: &QueryResult) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    match result {
        Ok(output) => {
            table.set("success", output.status.success())?;
            table.set("code", output.status.code())?;
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt as _;
                table.set("signal", output.status.signal())?;
            }
            table.set("stdout", lua.create_string(&output.stdout)?)?;
            table.set("stderr", lua.create_string(&output.stderr)?)?;
        }
        Err(error) => {
            table.set("success", false)?;
            table.set("error", error.to_string())?;
        }
    }
    Ok(table)
}
