//! Registers the Lua namespaces and routes option calls to Rust session state.

use std::sync::{Arc, Mutex};

use crate::ShellRef;
use mlua::{IntoLua, Lua, LuaSerdeExt as _, MultiValue, Table, Value, serde::SerializeOptions};
use serde::{Serialize, de::DeserializeOwned};

use super::{LiveSession, NativePrompt, State};
use crate::config::{Config, WriteMode};

pub(super) fn install(
    lua: &Lua,
    state: &Arc<Mutex<State>>,
    brush: Option<&ShellRef>,
) -> mlua::Result<()> {
    let api = lua.create_table()?;
    let ui = lua.create_table()?;
    let history = lua.create_table()?;
    let shell = lua.create_table()?;
    let windows = lua.create_table()?;
    let terminal = lua.create_table()?;
    super::theme::install(lua, &ui, state)?;
    super::input::install(lua, &ui, state)?;
    super::terminal::install(lua, &terminal, state)?;

    super::presentation::install(lua, &ui, state)?;
    super::ansi::install(lua)?;
    super::symbols::install(lua, state)?;
    super::prompt::install(lua, state)?;
    shell.set(
        "original_prompt",
        lua.create_function(|lua, ()| {
            let prompt = lua.app_data_ref::<NativePrompt>().ok_or_else(|| {
                mlua::Error::runtime(
                    "b.shell.original_prompt() is only available in a prompt callback",
                )
            })?;
            lua.create_string(&prompt.0)
        })?,
    )?;
    super::query::install(lua, &shell, brush, state)?;
    let brush = brush.map(Arc::downgrade).unwrap_or_default();
    let round_state = state.clone();
    shell.set(
        "env",
        lua.create_function(move |_, mut args: MultiValue| {
            let Some(Value::String(name)) = args.pop_front() else {
                return Err(mlua::Error::runtime(
                    "b.shell.env() expects one variable name",
                ));
            };
            if !args.is_empty() {
                return Err(mlua::Error::runtime(
                    "b.shell.env() expects one variable name",
                ));
            }
            let name = name.to_str()?;
            if let Some(snapshot) = super::round_snapshot(&round_state) {
                return Ok(snapshot.env(&name).map(str::to_owned));
            }
            let brush = brush
                .upgrade()
                .ok_or_else(|| mlua::Error::runtime("the shell session is unavailable"))?;
            let brush = brush
                .try_lock()
                .map_err(|_| mlua::Error::runtime("shell is busy"))?;
            Ok(brush.env_str(&name).map(std::borrow::Cow::into_owned))
        })?,
    )?;

    // Only mark an option live when the underlying Brush interface can apply it.
    register_toggle(
        lua,
        &ui,
        state,
        "syntax_highlighting",
        |c| &mut c.ui.syntax_highlighting,
        Some(|session, value: &bool| session.set_highlighting(*value)),
    )?;
    register_toggle(
        lua,
        &ui,
        state,
        "history_suggestion_navigation",
        |c| &mut c.ui.history_suggestion_navigation,
        None,
    )?;
    register(
        lua,
        &ui,
        state,
        "history_navigation_dedup",
        |c| &mut c.ui.history_navigation_dedup,
        None,
    )?;
    register_toggle(
        lua,
        &history,
        state,
        "immediate_append",
        |c| &mut c.history.append_immediately,
        None,
    )?;
    register_toggle(
        lua,
        &history,
        state,
        "sharing",
        |c| &mut c.history.share,
        None,
    )?;
    register(
        lua,
        &history,
        state,
        "write_mode",
        |c| &mut c.history.write_mode,
        Some(|session, value: &WriteMode| session.set_history_write_mode((*value).into())),
    )?;
    register_toggle(
        lua,
        &shell,
        state,
        "precmd_preexec_hooks",
        |c| &mut c.experimental.zsh_hooks,
        None,
    )?;
    register(
        lua,
        &windows,
        state,
        "path_display_separator",
        |c| &mut c.windows.path_display_separator,
        None,
    )?;
    register_toggle(
        lua,
        &windows,
        state,
        "virtual_drive_root",
        |c| &mut c.windows.virtual_drive_root,
        None,
    )?;
    register_toggle(
        lua,
        &terminal,
        state,
        "shell_integration",
        |c| &mut c.experimental.terminal_shell_integration,
        None,
    )?;

    shell.set("windows", windows)?;
    api.set("ui", ui)?;
    api.set("history", history)?;
    api.set("shell", shell)?;
    api.set("terminal", terminal)?;

    // Register the built-in module before require can search for the user's blush.lua.
    let package: Table = lua.globals().get("package")?;
    let loaded: Table = package.get("loaded")?;
    loaded.set("blush", api)
}

type LiveUpdate<T> = fn(&LiveSession, &T) -> mlua::Result<()>;

fn register_toggle<T: Copy + From<bool> + IntoLua + Send + 'static>(
    lua: &Lua,
    namespace: &Table,
    state: &Arc<Mutex<State>>,
    name: &str,
    field: fn(&mut Config) -> &mut T,
    update: Option<LiveUpdate<T>>,
) -> mlua::Result<()> {
    let getter_name = format!("{name}_enabled");
    let getter_state = Arc::clone(state);
    let getter = lua.create_function(move |_, args: MultiValue| {
        if !args.is_empty() {
            return Err(mlua::Error::runtime(format!(
                "{getter_name} expects no arguments"
            )));
        }
        Ok(*field(
            getter_state
                .lock()
                .expect("Lua session state")
                .settings_for_read(),
        ))
    })?;
    namespace.set(format!("{name}_enabled"), getter)?;

    let setter_name = format!("enable_{name}");
    let setter_key = setter_name.clone();
    let setter_state = Arc::clone(state);
    let setter = lua.create_function(move |_, mut args: MultiValue| {
        let enabled = match (args.pop_front(), args.is_empty()) {
            (None, true) => true,
            (Some(Value::Boolean(value)), true) => value,
            _ => {
                return Err(mlua::Error::runtime(format!(
                    "{setter_name} expects zero arguments or one boolean"
                )));
            }
        };
        set_option(&setter_state, &setter_name, field, update, T::from(enabled))
    })?;
    namespace.set(setter_key, setter)
}

fn register<T: Clone + DeserializeOwned + Serialize + Send + 'static>(
    lua: &Lua,
    namespace: &Table,
    state: &Arc<Mutex<State>>,
    name: &'static str,
    field: fn(&mut Config) -> &mut T,
    update: Option<LiveUpdate<T>>,
) -> mlua::Result<()> {
    let state = Arc::clone(state);
    let option = lua.create_function(move |lua, mut args: MultiValue| {
        let Some(value) = args.pop_front() else {
            let value = field(state.lock().expect("Lua session state").settings_for_read()).clone();
            return lua.to_value_with(
                &value,
                SerializeOptions::new().serialize_none_to_null(false),
            );
        };
        if !args.is_empty() {
            return Err(mlua::Error::runtime(format!(
                "{name} expects zero or one argument"
            )));
        }
        let value = lua.from_value::<T>(value)?;
        set_option(&state, name, field, update, value)?;
        Ok(Value::Nil)
    })?;
    namespace.set(name, option)
}

fn set_option<T>(
    state: &Mutex<State>,
    name: &str,
    field: fn(&mut Config) -> &mut T,
    update: Option<LiveUpdate<T>>,
    value: T,
) -> mlua::Result<()> {
    let mut state = state.lock().expect("Lua session state");
    if let Some(session) = &state.live {
        let update =
            update.ok_or_else(|| mlua::Error::runtime(format!("{name} is a startup option")))?;
        let session = session
            .upgrade()
            .ok_or_else(|| mlua::Error::runtime("the shell session has ended"))?;
        update(&session, &value)?;
    }
    *field(&mut state.settings) = value;
    Ok(())
}
