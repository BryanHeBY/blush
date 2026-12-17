//! Executes a blua chunk inside the current session, with invocation-scoped output.

use std::{
    io::Write as _,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::Result;
use brush_core::{
    ExecutionResult,
    builtins::{HostCommandEntry, HostCommandOutcome},
};
use mlua::{Error, Function, HookTriggers, Lua, MultiValue, Table, Value, VmState};

use super::LiveSession;
use crate::ShellRef;

const OUTPUT_LIMIT: usize = 64 * 1024;

pub(super) struct Evaluation {
    pub stdout: String,
    pub error: Option<String>,
}

impl LiveSession {
    pub(crate) async fn install_builtin(self: &Arc<Self>, shell: &ShellRef) -> Result<()> {
        let session = Arc::downgrade(self);
        shell
            .lock()
            .await
            .builtins_mut()
            .register_host_commands(vec![HostCommandEntry {
                name: "blua".into(),
                execute: Arc::new(move |context, args| {
                    let session = session.clone();
                    Box::pin(async move {
                        if !context.shell.options().interactive || context.shell.is_subshell() {
                            writeln!(
                                context.stderr(),
                                "blua: use the builtin in the foreground interactive shell"
                            )?;
                            return Ok(HostCommandOutcome::Completed(ExecutionResult::new(2)));
                        }
                        let args: Vec<String> = args.into_iter().map(String::from).collect();
                        let [flag, code, rest @ ..] = args.as_slice() else {
                            writeln!(context.stderr(), "usage: builtin blua -e CODE [-- ARGS...]")?;
                            return Ok(HostCommandOutcome::Completed(ExecutionResult::new(2)));
                        };
                        if flag != "-e" || rest.first().is_some_and(|arg| arg != "--") {
                            writeln!(context.stderr(), "usage: builtin blua -e CODE [-- ARGS...]")?;
                            return Ok(HostCommandOutcome::Completed(ExecutionResult::new(2)));
                        }
                        let session = session
                            .upgrade()
                            .ok_or_else(|| std::io::Error::other("Lua session ended"))?;
                        let result =
                            session.evaluate_chunk(code, rest.get(1..).unwrap_or_default());
                        write!(context.stdout(), "{}", result.stdout)?;
                        let code = if let Some(error) = result.error {
                            writeln!(context.stderr(), "blua: {error}")?;
                            1
                        } else {
                            0
                        };
                        Ok(HostCommandOutcome::Completed(ExecutionResult::new(code)))
                    })
                }),
            }])?;
        Ok(())
    }

    pub(super) fn evaluate_chunk(&self, code: &str, args: &[String]) -> Evaluation {
        let output = Arc::new(Mutex::new(String::new()));
        let result = run(&self.lua, code, args, &output);
        let stdout = std::mem::take(&mut *output.lock().unwrap());
        Evaluation {
            stdout,
            error: result
                .err()
                .map(|error| error.to_string().chars().take(4096).collect()),
        }
    }
}

fn run(lua: &Lua, code: &str, args: &[String], output: &Arc<Mutex<String>>) -> mlua::Result<()> {
    let globals = lua.globals();
    let env = lua.create_table()?;
    let metatable = lua.create_table()?;
    metatable.set("__index", globals.clone())?;
    metatable.set("__newindex", globals.clone())?;
    env.set_metatable(Some(metatable))?;

    let argv = lua.create_sequence_from(args.iter().cloned())?;
    argv.set(0, "blua")?;
    env.raw_set("arg", argv)?;
    let stdout = Arc::downgrade(output);
    let print = lua.create_function(move |lua, values: MultiValue| {
        let output = stdout
            .upgrade()
            .ok_or_else(|| Error::runtime("blua output is no longer available"))?;
        let tostring: Function = lua.globals().get("tostring")?;
        let rendered: Vec<String> = values
            .into_iter()
            .map(|value| tostring.call(value))
            .collect::<mlua::Result<_>>()?;
        append(&output, &rendered.join("\t"))?;
        append(&output, "\n")
    })?;
    env.raw_set("print", print)?;

    // Protect the interactive process from os.exit in a blua chunk.
    let os = lua.create_table()?;
    let os_meta = lua.create_table()?;
    os_meta.set("__index", globals.get::<Table>("os")?)?;
    os.set_metatable(Some(os_meta))?;
    os.raw_set(
        "exit",
        lua.create_function(|_, _: MultiValue| {
            Err::<(), _>(Error::runtime(
                "os.exit is unavailable in the Blush session",
            ))
        })?,
    )?;
    env.raw_set("os", os)?;

    let function = lua
        .load(code)
        .set_name("=blua")
        .set_environment(env)
        .into_function()?;
    let thread = lua.create_thread(function)?;
    let deadline = Instant::now() + Duration::from_millis(500);
    thread.set_hook(
        HookTriggers::new().every_nth_instruction(10_000),
        move |_, _| {
            if Instant::now() >= deadline {
                Err(Error::runtime("blua execution timed out"))
            } else {
                Ok(VmState::Continue)
            }
        },
    )?;
    let varargs = args
        .iter()
        .map(|arg| lua.create_string(arg).map(Value::String))
        .collect::<mlua::Result<MultiValue>>()?;
    let values: MultiValue = thread.resume(varargs)?;
    if thread.status() == mlua::thread::ThreadStatus::Resumable {
        return Err(Error::runtime("blua chunks must return synchronously"));
    }
    if !values.is_empty() {
        let rendered: Vec<String> = values
            .iter()
            .map(|value| match value {
                Value::String(text) => text.to_string_lossy(),
                Value::Integer(value) => value.to_string(),
                Value::Number(value) => value.to_string(),
                Value::Boolean(value) => value.to_string(),
                Value::Nil => "nil".into(),
                other => format!("<{}>", other.type_name()),
            })
            .collect();
        append(output, &rendered.join("\t"))?;
        append(output, "\n")?;
    }
    Ok(())
}

fn append(output: &Mutex<String>, text: &str) -> mlua::Result<()> {
    let mut output = output.lock().unwrap();
    if output.len() + text.len() > OUTPUT_LIMIT {
        return Err(Error::runtime("blua output exceeds 64 KiB"));
    }
    output.push_str(text);
    Ok(())
}
