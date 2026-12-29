//! Lua requests for active editor rounds and fallback key callbacks.

use std::sync::{Arc, Mutex, Weak};

use brush_core::interfaces::{Key, KeyStroke};
use brush_interactive::session::{
    EditAction, EditRequest, EditSnapshot, HostError, HostKeyBinding, KeyDecision, RestartDraft,
    SessionContributions, SessionExtensions, UpdateStatus,
};
use mlua::{Function, Lua, Table, UserData, UserDataMethods, Value};
use serde::Deserialize;
use tokio::sync::oneshot::{Receiver, error::TryRecvError};

use super::{LiveSession, State};

pub(super) fn install(lua: &Lua, ui: &Table, state: &Arc<Mutex<State>>) -> mlua::Result<()> {
    let api = lua.create_table()?;
    let owner = Arc::clone(state);
    api.set(
        "capabilities",
        lua.create_function(move |lua, ()| {
            let Some(live) = live_session(&owner) else {
                return Ok(None);
            };
            let caps = live.input_capabilities;
            lua.create_table_from([
                ("right_prompt", caps.right_prompt),
                ("live_display", caps.live_display),
                ("editing", caps.editing),
                ("raw_submission", caps.raw_submission),
                ("restore_draft", caps.restore_draft),
                ("highlight_styles", caps.highlight_styles),
                ("completion", caps.completion),
                ("host_keys", caps.host_keys),
                ("host_key_sequences", caps.host_key_sequences),
                ("restart_input", caps.restart_input),
                ("input_presentation", caps.input_presentation),
            ])
            .map(Some)
        })?,
    )?;
    let owner = Arc::clone(state);
    api.set(
        "restart",
        lua.create_function(move |_, options: Option<Table>| {
            let draft = parse_restart(options)?;
            let Some(live) = live_session(&owner) else {
                return Ok((None, Some("not_editing")));
            };
            if !live.input_capabilities.restart_input {
                return Ok((None, Some("unsupported")));
            }
            let Some(round) = live.extensions.input_round() else {
                return Ok((None, Some("not_editing")));
            };
            Ok(ticket(live.extensions.request_input_restart(round, draft)))
        })?,
    )?;

    let owner = Arc::clone(state);
    api.set(
        "update",
        lua.create_function(move |lua, (change, options): (Value, Value)| {
            update(lua, &owner, change, options)
        })?,
    )?;

    let owner = Arc::clone(state);
    api.set(
        "bind",
        lua.create_function(move |lua, (key, callback): (Table, Option<Function>)| {
            use mlua::LuaSerdeExt as _;
            let key: LuaKey = lua.from_value(Value::Table(key))?;
            let stroke = key.stroke()?;
            let mut state = owner.lock().expect("Lua session state");
            let mut bindings = state.keys.clone();
            match (
                bindings.iter().position(|binding| binding.key == stroke),
                callback,
            ) {
                (Some(index), None) => {
                    bindings.remove(index);
                }
                (None, None) => return Ok(()),
                (index, Some(callback)) => {
                    let binding = HostKeyBinding {
                        key: stroke,
                        handler: Arc::new(move |_| {
                            callback
                                .call::<()>(())
                                .map_err(|error| HostError(error.to_string()))?;
                            Ok(KeyDecision::Resume)
                        }),
                    };
                    if let Some(index) = index {
                        bindings[index] = binding;
                    } else {
                        bindings.push(binding);
                    }
                }
            }
            if let Some(live) = state.live.as_ref().and_then(Weak::upgrade) {
                publish_keys(&live.extensions, &mut state.key_registration, &bindings)?;
            }
            state.keys = bindings;
            Ok(())
        })?,
    )?;
    ui.set("input", api)
}

fn live_session(state: &Mutex<State>) -> Option<Arc<LiveSession>> {
    state
        .lock()
        .expect("Lua session state")
        .live
        .as_ref()
        .and_then(Weak::upgrade)
}

fn update(
    lua: &Lua,
    state: &Mutex<State>,
    change: Value,
    options: Value,
) -> mlua::Result<(Option<EditTicket>, Option<&'static str>)> {
    let change = match change {
        Value::Table(table) => InputChange::Fields(DraftFields::parse(table)?),
        Value::Function(callback) => InputChange::Transform(callback),
        _ => {
            return Err(mlua::Error::runtime(
                "input.update expects a table or a function",
            ));
        }
    };
    let restart = parse_update_options(options)?;
    let Some(live) = live_session(state) else {
        return Ok((None, Some("not_editing")));
    };
    let extensions = &live.extensions;
    let capabilities = live.input_capabilities;
    if !capabilities.editing || (restart && !capabilities.restart_input) {
        return Ok((None, Some("unsupported")));
    }
    let configuration = extensions.active_config_version();
    let (round, snapshot) = if restart {
        let Some((round, snapshot)) = extensions.input_round_snapshot() else {
            return Ok((None, Some("not_editing")));
        };
        (Some(round), snapshot)
    } else {
        let Some(snapshot) = extensions.edit_snapshot() else {
            return Ok((None, Some("not_editing")));
        };
        (None, snapshot)
    };
    // Lua receives a copy and runs without any editor or Blush state lock held.
    let Some(fields) = change.evaluate(lua, &snapshot)? else {
        return Ok((None, Some("skipped")));
    };
    let draft = fields.resolve(Some(&snapshot.text))?;
    let request = if let Some(round) = round {
        extensions.request_input_restart_at(round, snapshot.version, draft)
    } else {
        let action = match draft {
            RestartDraft::Replace { text, cursor } => EditAction::Replace { text, cursor },
            RestartDraft::MoveCursor { cursor } => EditAction::MoveCursor { cursor },
            _ => return Ok((None, Some("skipped"))),
        };
        extensions.request_edit(configuration, snapshot.version, action)
    };
    Ok(ticket(request))
}

enum InputChange {
    Fields(DraftFields),
    Transform(Function),
}

impl InputChange {
    fn evaluate(self, lua: &Lua, snapshot: &EditSnapshot) -> mlua::Result<Option<DraftFields>> {
        match self {
            Self::Fields(fields) => Ok(Some(fields)),
            Self::Transform(callback) => {
                let draft = lua.create_table()?;
                draft.set("text", snapshot.text.as_str())?;
                draft.set("cursor", snapshot.cursor)?;
                match callback.call::<Value>(draft)? {
                    Value::Nil => Ok(None),
                    Value::Table(fields) => DraftFields::parse(fields).map(Some),
                    _ => Err(mlua::Error::runtime(
                        "input.update callback must return a table or nil",
                    )),
                }
            }
        }
    }
}

fn parse_update_options(options: Value) -> mlua::Result<bool> {
    match options {
        Value::Nil => Ok(false),
        Value::Boolean(restart) => Ok(restart),
        Value::Table(options) => {
            for pair in options.pairs::<Value, Value>() {
                let (key, _) = pair?;
                if !matches!(key, Value::String(key) if key.as_bytes() == b"restart") {
                    return Err(mlua::Error::runtime(
                        "input.update accepts only the restart option",
                    ));
                }
            }
            match options.raw_get::<Value>("restart")? {
                Value::Nil => Ok(false),
                Value::Boolean(restart) => Ok(restart),
                _ => Err(mlua::Error::runtime(
                    "input.update restart must be a boolean",
                )),
            }
        }
        _ => Err(mlua::Error::runtime(
            "input.update options must be a boolean or table",
        )),
    }
}

pub(super) fn publish_keys(
    extensions: &SessionExtensions,
    registration: &mut Option<brush_interactive::session::ContributionId>,
    keys: &[HostKeyBinding],
) -> mlua::Result<()> {
    let mut bundle = SessionContributions::default();
    bundle.keys = keys.to_vec();
    if let Some(registration) = *registration {
        extensions
            .replace(extensions.config_version(), registration, bundle)
            .map_err(mlua::Error::external)?;
    } else if !keys.is_empty() {
        *registration = Some(
            extensions
                .register(extensions.config_version(), bundle)
                .map_err(mlua::Error::external)?,
        );
    }
    Ok(())
}

fn parse_restart(options: Option<Table>) -> mlua::Result<RestartDraft> {
    let Some(options) = options else {
        return Ok(RestartDraft::Keep);
    };
    for pair in options.pairs::<Value, Value>() {
        let (key, _) = pair?;
        if !matches!(key, Value::String(key) if key.to_str()?.as_ref() == "draft") {
            return Err(mlua::Error::runtime(
                "input.restart accepts only the draft option",
            ));
        }
    }
    match options.raw_get::<Value>("draft")? {
        Value::Nil => Ok(RestartDraft::Keep),
        Value::String(mode) if mode.as_bytes() == b"keep" => Ok(RestartDraft::Keep),
        Value::String(mode) if mode.as_bytes() == b"clear" => Ok(RestartDraft::Clear),
        Value::Table(draft) => DraftFields::parse(draft)?.resolve(None),
        _ => Err(mlua::Error::runtime(
            "draft must be 'keep', 'clear', or a table with text and an optional cursor",
        )),
    }
}

struct DraftFields {
    text: Option<String>,
    cursor: Option<usize>,
}

impl DraftFields {
    fn parse(draft: Table) -> mlua::Result<Self> {
        for pair in draft.pairs::<Value, Value>() {
            let (key, _) = pair?;
            if !matches!(key, Value::String(key) if matches!(key.as_bytes().as_ref(), b"text" | b"cursor"))
            {
                return Err(mlua::Error::runtime(
                    "a draft change accepts only text and cursor",
                ));
            }
        }
        let text = match draft.raw_get::<Value>("text")? {
            Value::Nil => None,
            Value::String(text) => Some(text.to_str()?.to_owned()),
            _ => return Err(mlua::Error::runtime("draft.text must be a UTF-8 string")),
        };
        let cursor = match draft.raw_get::<Value>("cursor")? {
            Value::Nil => None,
            Value::Integer(cursor) => Some(usize::try_from(cursor).map_err(|_| invalid_cursor())?),
            _ => return Err(invalid_cursor()),
        };
        Ok(Self { text, cursor })
    }

    fn resolve(self, current: Option<&str>) -> mlua::Result<RestartDraft> {
        if let Some(text) = self.text {
            let cursor = self.cursor.unwrap_or(text.len());
            if !text.is_char_boundary(cursor) {
                return Err(invalid_cursor());
            }
            return Ok(RestartDraft::Replace { text, cursor });
        }
        let current =
            current.ok_or_else(|| mlua::Error::runtime("draft.text must be a UTF-8 string"))?;
        match self.cursor {
            None => Ok(RestartDraft::Keep),
            Some(cursor) if current.is_char_boundary(cursor) => {
                Ok(RestartDraft::MoveCursor { cursor })
            }
            Some(_) => Err(invalid_cursor()),
        }
    }
}

fn invalid_cursor() -> mlua::Error {
    mlua::Error::runtime("draft.cursor must be a zero-based byte offset at a UTF-8 boundary")
}

fn ticket(request: EditRequest) -> (Option<EditTicket>, Option<&'static str>) {
    match request {
        EditRequest::Queued(response) => (
            Some(EditTicket(Mutex::new(TicketState::Pending(response)))),
            None,
        ),
        EditRequest::Rejected(status) => (None, Some(status_name(status))),
    }
}

fn status_name(status: UpdateStatus) -> &'static str {
    match status {
        UpdateStatus::Applied => "applied",
        UpdateStatus::Stale => "stale",
        UpdateStatus::Unsupported => "unsupported",
        UpdateStatus::Failed => "busy",
        _ => "failed",
    }
}

enum TicketState {
    Pending(Receiver<UpdateStatus>),
    Finished(&'static str),
}

struct EditTicket(Mutex<TicketState>);

impl UserData for EditTicket {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("status", |_, ticket, ()| {
            let mut state = ticket.0.lock().expect("input edit ticket");
            let status = match &mut *state {
                TicketState::Finished(status) => return Ok(*status),
                TicketState::Pending(response) => match response.try_recv() {
                    Ok(status) => status_name(status),
                    Err(TryRecvError::Empty) => return Ok("queued"),
                    Err(TryRecvError::Closed) => "stale",
                },
            };
            *state = TicketState::Finished(status);
            Ok(status)
        });
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LuaKey {
    key: char,
    #[serde(default)]
    alt: bool,
    #[serde(default)]
    control: bool,
    #[serde(default)]
    shift: bool,
}

impl LuaKey {
    fn stroke(self) -> mlua::Result<KeyStroke> {
        if self.key.is_control() || (!self.alt && !self.control) {
            return Err(mlua::Error::runtime(
                "input.bind expects an Alt or Control character key",
            ));
        }
        Ok(KeyStroke {
            key: Key::Character(self.key),
            alt: self.alt,
            control: self.control,
            shift: self.shift,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_replacement_validates_text_and_cursor() -> mlua::Result<()> {
        let lua = Lua::new();
        let parse = |value| parse_restart(Some(lua.load(value).eval()?));

        assert_eq!(
            parse(r#"{ draft = { text = "猫X", cursor = 0 } }"#)?,
            RestartDraft::Replace {
                text: "猫X".to_owned(),
                cursor: 0,
            }
        );
        for invalid in [
            r#"{ draft = {} }"#,
            r#"{ draft = { text = 1 } }"#,
            r#"{ draft = { text = "\255" } }"#,
            r#"{ draft = { text = "猫X", cursor = 1 } }"#,
            r#"{ draft = { text = "X", cursor = 2 } }"#,
            r#"{ draft = { text = "X", cursor = -1 } }"#,
            r#"{ draft = { text = "X", cursor = 0.5 } }"#,
            r#"{ draft = { text = "X", cursor = "0" } }"#,
            r#"{ draft = { text = "X", extra = true } }"#,
        ] {
            assert!(parse(invalid).is_err(), "accepted {invalid}");
        }
        Ok(())
    }
}
