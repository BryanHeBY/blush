//! Registers Lua prompt and highlight providers and converts frame data to Lua values.

mod ast;

use std::sync::{Arc, Mutex, Weak};

use brush_interactive::{
    highlighting::{HighlightKind, HighlightSpan},
    presentation::{
        HighlightAnalysis, HighlightContext, HighlightOverride, HighlightPatch,
        HighlightPresentation, PresentationInput, PromptContext, PromptPresentation, RefreshReason,
        SyntaxAnalysis,
    },
    session::{
        ContributionId, HostError, InputRoundSnapshot, PromptOverride, SessionContributions,
        SessionExtensions, SessionSnapshot,
    },
};
use mlua::{Function, Lua, LuaSerdeExt as _, Table, Value};
use serde::Deserialize;

use super::{LiveSession, NativePrompt, State, symbols::Mode, terminal};

const TRIGGERS: &[(RefreshReason, &str)] = &[
    (RefreshReason::InputStarted, "input_started"),
    (RefreshReason::InputChanged, "input_changed"),
    (RefreshReason::CursorMoved, "cursor_moved"),
    (RefreshReason::PreviewChanged, "preview_changed"),
    (RefreshReason::SelectionChanged, "selection_changed"),
    (RefreshReason::HostRequested, "host_requested"),
];

#[derive(Clone, Default)]
pub(super) struct Providers {
    prompt: Option<PromptPresentation>,
    pub(super) default_prompt: Option<PromptPresentation>,
    highlight: Option<HighlightPresentation>,
    registration: Option<ContributionId>,
}

impl Providers {
    pub(super) fn publish(&mut self, extensions: &SessionExtensions) -> mlua::Result<()> {
        let version = extensions.config_version();
        let prompt = self.prompt.as_ref().or(self.default_prompt.as_ref());
        if prompt.is_none() && self.highlight.is_none() {
            if let Some(id) = self.registration {
                extensions
                    .unregister(version, id)
                    .map_err(mlua::Error::external)?;
                self.registration = None;
            }
        } else {
            let mut bundle = SessionContributions::default();
            bundle.prompt_presentations.extend(prompt.cloned());
            bundle
                .highlight_presentations
                .extend(self.highlight.clone());
            if let Some(id) = self.registration {
                extensions
                    .replace(version, id, bundle)
                    .map_err(mlua::Error::external)?;
            } else {
                self.registration = Some(
                    extensions
                        .register(version, bundle)
                        .map_err(mlua::Error::external)?,
                );
            }
        }
        Ok(())
    }
}

pub(super) fn install(lua: &Lua, ui: &Table, owner: &Arc<Mutex<State>>) -> mlua::Result<()> {
    for (namespace, highlight) in [("prompt", false), ("highlight", true)] {
        let api = lua.create_table()?;
        let owner = owner.clone();
        api.set(
            "set_provider",
            lua.create_function(
                move |lua, (function, options): (Option<Function>, Option<Table>)| {
                    let (triggers, with_ast) = parse_options(options, highlight)?;
                    let mut state = owner.lock().expect("Lua session state");
                    let mut providers = state.providers.clone();
                    if highlight {
                        providers.highlight = function.map(|function| {
                            let lua = lua.weak();
                            HighlightPresentation {
                                triggers,
                                with_ast,
                                callback: Arc::new(move |context| {
                                    let lua = lua
                                        .try_upgrade()
                                        .ok_or_else(|| HostError("Lua session ended".into()))?;
                                    highlight_callback(&lua, &function, context, with_ast)
                                        .map_err(host_error)
                                }),
                            }
                        });
                    } else {
                        providers.prompt = function
                            .map(|function| prompt_provider(lua, function, triggers, false));
                    }
                    if let Some(session) = state.live.as_ref().and_then(Weak::upgrade) {
                        providers.publish(&session.extensions)?;
                    }
                    state.providers = providers;
                    Ok(())
                },
            )?,
        )?;
        ui.set(namespace, api)?;
    }
    Ok(())
}

pub(super) fn prompt_provider(
    lua: &Lua,
    function: Function,
    mut triggers: Vec<RefreshReason>,
    only_for_default_ps1: bool,
) -> PromptPresentation {
    if !triggers.contains(&RefreshReason::HostRequested) {
        triggers.push(RefreshReason::HostRequested);
    }
    let lua = lua.weak();
    PromptPresentation {
        triggers,
        callback: Arc::new(move |context| {
            let lua = lua
                .try_upgrade()
                .ok_or_else(|| HostError("Lua session ended".into()))?;
            if only_for_default_ps1
                && !active_round(&lua).is_some_and(|round| round.has_default_primary_prompt)
            {
                return Ok(PromptOverride::default());
            }
            prompt_callback(&lua, &function, context).map_err(host_error)
        }),
    }
}

fn host_error(error: mlua::Error) -> HostError {
    HostError(error.to_string())
}

fn parse_options(
    options: Option<Table>,
    highlight: bool,
) -> mlua::Result<(Vec<RefreshReason>, bool)> {
    let Some(options) = options else {
        return Ok((Vec::new(), false));
    };
    let mut reasons = Vec::new();
    let mut ast = false;
    for pair in options.pairs::<Value, Value>() {
        match pair? {
            (Value::String(key), Value::Table(triggers)) if key.as_bytes() == b"triggers" => {
                for item in array(&triggers, "triggers")? {
                    let Value::String(name) = item else {
                        return Err(mlua::Error::runtime("trigger must be a string"));
                    };
                    let name = name.to_str()?;
                    let reason = TRIGGERS
                        .iter()
                        .find_map(|(kind, value)| (*value == name.as_ref()).then_some(*kind))
                        .ok_or_else(|| {
                            mlua::Error::runtime(format!("unsupported refresh trigger {name:?}"))
                        })?;
                    if !reasons.contains(&reason) {
                        reasons.push(reason);
                    }
                }
            }
            (Value::String(key), Value::Boolean(enabled))
                if highlight && key.as_bytes() == b"ast" =>
            {
                ast = enabled
            }
            _ => return Err(mlua::Error::runtime("invalid provider option")),
        }
    }
    Ok((reasons, ast))
}

fn array(table: &Table, name: &str) -> mlua::Result<Vec<Value>> {
    let len = table.raw_len();
    let invalid = || {
        mlua::Error::runtime(format!(
            "{name} must be an array without gaps or named fields"
        ))
    };
    for pair in table.pairs::<Value, Value>() {
        let (key, _) = pair?;
        if !matches!(key, Value::Integer(index) if usize::try_from(index).is_ok_and(|i| (1..=len).contains(&i)))
        {
            return Err(invalid());
        }
    }
    (1..=len)
        .map(|index| {
            let value = table.raw_get::<Value>(index)?;
            if value.is_nil() {
                Err(invalid())
            } else {
                Ok(value)
            }
        })
        .collect()
}

fn active_round(lua: &Lua) -> Option<Arc<InputRoundSnapshot>> {
    live_session(lua)?.extensions.round_snapshot()
}

fn live_session(lua: &Lua) -> Option<Arc<LiveSession>> {
    lua.app_data_ref::<Weak<LiveSession>>()?.upgrade()
}

fn context_table(
    lua: &Lua,
    live: Option<&LiveSession>,
    session: &SessionSnapshot,
    input: Option<&PresentationInput>,
    reasons: &[RefreshReason],
) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.set("cwd", session.working_dir.to_string_lossy().as_ref())?;
    table.set("last_exit_status", session.last_exit_status)?;
    if let Some(live) = live {
        table.set(
            "terminal",
            terminal::capabilities(lua, &live.state, Mode::Auto)?,
        )?;
    }
    if let Some(round) = live.and_then(|live| live.extensions.round_snapshot()) {
        table.set(
            "last_command_duration_ms",
            round
                .last_command_duration
                .map(|elapsed| elapsed.as_millis().try_into().unwrap_or(u64::MAX)),
        )?;
        table.set("jobs", round.job_count)?;
    }
    table.set("session_id", session.session.get())?;
    table.set("at_windows_virtual_root", session.at_windows_virtual_root)?;
    let reasons = reasons
        .iter()
        .filter_map(|reason| {
            TRIGGERS
                .iter()
                .find_map(|(kind, name)| (kind == reason).then_some(*name))
        })
        .map(|kind| lua.create_table_from([("kind", kind)]));
    let reasons = reasons.collect::<mlua::Result<Vec<_>>>()?;
    table.set("reasons", lua.create_sequence_from(reasons)?)?;
    if let Some(input) = input {
        table.set("text", input.text.as_str())?;
        table.set("cursor", input.cursor)?;
        if let Some(selection) = &input.selection {
            table.set(
                "selection",
                lua.create_table_from([("start", selection.start), ("stop", selection.end)])?,
            )?;
        }
        if let Some(preview) = &input.preview {
            let edit = lua.create_table()?;
            edit.set("start", preview.replacement.start)?;
            edit.set("stop", preview.replacement.end)?;
            edit.set("text", preview.text.as_str())?;
            let proposed = lua.create_table()?;
            proposed.set("source", "history")?;
            proposed.set("edit", edit)?;
            proposed.set("text", preview.apply(&input.text))?;
            table.set("preview", proposed)?;
        }
    }
    Ok(table)
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PromptFields {
    left: Option<String>,
    right: Option<String>,
    continuation: Option<String>,
    transient: Option<String>,
}

fn prompt_callback(
    lua: &Lua,
    function: &Function,
    context: &PromptContext<'_>,
) -> mlua::Result<PromptOverride> {
    let live = live_session(lua);
    let arguments = context_table(
        lua,
        live.as_deref(),
        context.session,
        context.input,
        context.reasons,
    )?;
    if let Some(live) = live {
        let (use_default_prompt, round_clock) = {
            let state = live.state.lock().expect("Lua session state");
            (state.use_default_prompt, state.round_clock.clone())
        };
        arguments.set("round_time", round_clock.as_deref())?;
        arguments.set(
            "uses_builtin_prompt",
            use_default_prompt
                && !context.session.at_windows_virtual_root
                && live
                    .extensions
                    .round_snapshot()
                    .is_some_and(|round| round.has_default_primary_prompt),
        )?;
    }
    let default = lua.create_table()?;
    default.set("left", context.default.left)?;
    default.set("right", context.default.right)?;
    default.set("continuation", context.default.continuation)?;
    arguments.set("default", default)?;
    // Keep the shell getter scoped to this native prompt, including on callback errors.
    let value: Value = lua.scope(|_| {
        let previous = lua.set_app_data(NativePrompt(context.default.left.to_owned()));
        let result = function.call(arguments);
        if let Some(previous) = previous {
            lua.set_app_data(previous);
        } else {
            lua.remove_app_data::<NativePrompt>();
        }
        result
    })?;
    let fields = match value {
        Value::Nil => PromptFields::default(),
        Value::String(left) => PromptFields {
            left: Some(left.to_str()?.to_owned()),
            ..PromptFields::default()
        },
        Value::Table(_) => lua.from_value(value)?,
        _ => {
            return Err(mlua::Error::runtime(
                "prompt provider must return a string, table, or nil",
            ));
        }
    };
    let mut result = PromptOverride::default();
    // Returning the native left prompt leaves Brush's terminal decoration intact.
    result.left = fields.left.filter(|left| left != context.default.left);
    result.right = fields.right;
    result.continuation = fields.continuation;
    result.transient = fields.transient;
    Ok(result)
}

fn highlight_callback(
    lua: &Lua,
    function: &Function,
    context: &HighlightContext<'_>,
    with_ast: bool,
) -> mlua::Result<HighlightOverride> {
    let live = live_session(lua);
    let arguments = context_table(
        lua,
        live.as_deref(),
        context.session,
        Some(context.input),
        context.reasons,
    )?;
    let default = lua.create_table()?;
    default.set("spans", span_list(lua, &context.analysis.draft.spans)?)?;
    arguments.set("default", default)?;
    set_syntax(lua, &arguments, &context.analysis.draft, with_ast)?;
    if let Some(analysis) = &context.analysis.preview {
        let preview: Table = arguments.get("preview")?;
        preview.set("spans", span_list(lua, &analysis.spans)?)?;
        set_syntax(lua, &preview, analysis, with_ast)?;
    }
    match function.call::<Value>(arguments)? {
        Value::Nil => Ok(HighlightOverride::default()),
        Value::Table(table) => {
            if !table.raw_get::<Value>("draft")?.is_nil()
                || !table.raw_get::<Value>("preview")?.is_nil()
            {
                for pair in table.pairs::<Value, Value>() {
                    if !matches!(pair?.0, Value::String(key) if matches!(key.as_bytes().as_ref(), b"draft" | b"preview"))
                    {
                        return Err(mlua::Error::runtime(
                            "highlight result accepts only draft and preview lists",
                        ));
                    }
                }
                Ok(HighlightOverride {
                    draft: patches(table.raw_get("draft")?)?,
                    preview: patches(table.raw_get("preview")?)?,
                })
            } else {
                Ok(HighlightOverride {
                    draft: patches(Some(table))?,
                    preview: Vec::new(),
                })
            }
        }
        _ => Err(mlua::Error::runtime(
            "highlight provider must return a table or nil",
        )),
    }
}

fn patches(table: Option<Table>) -> mlua::Result<Vec<HighlightPatch>> {
    let Some(table) = table else {
        return Ok(Vec::new());
    };
    array(&table, "highlight spans")?
        .into_iter()
        .map(|item| {
            let Value::Table(span) = item else {
                return Err(mlua::Error::runtime("highlight span must be a table"));
            };
            let offset = |name| match span.raw_get::<Value>(name)? {
                Value::Integer(value) => usize::try_from(value).map_err(mlua::Error::external),
                _ => Err(mlua::Error::runtime("highlight offsets must be integers")),
            };
            let mut style = brush_interactive::theme::StylePatch::default();
            super::theme::apply_style_fields(&mut style, span.raw_get("style")?, "highlight")?;
            Ok(HighlightPatch {
                range: offset("start")?..offset("stop")?,
                style,
            })
        })
        .collect()
}

fn set_syntax(
    lua: &Lua,
    table: &Table,
    analysis: &HighlightAnalysis,
    enabled: bool,
) -> mlua::Result<()> {
    if !enabled {
        return Ok(());
    }
    match &analysis.syntax {
        Some(SyntaxAnalysis::Complete(program)) => {
            table.set("parse_status", "complete")?;
            table.set("ast", ast::program(lua, program)?)?;
        }
        Some(SyntaxAnalysis::Incomplete) => table.set("parse_status", "incomplete")?,
        Some(SyntaxAnalysis::Invalid(error)) => {
            table.set("parse_status", "invalid")?;
            table.set("parse_error", error.as_str())?;
        }
        _ => {}
    }
    Ok(())
}

fn span_list(lua: &Lua, spans: &[HighlightSpan]) -> mlua::Result<Table> {
    let spans = spans
        .iter()
        .map(|span| {
            let table = lua.create_table()?;
            table.set("start", span.range.start)?;
            table.set("stop", span.range.end)?;
            table.set("kind", kind_name(span.kind))?;
            Ok(table)
        })
        .collect::<mlua::Result<Vec<_>>>()?;
    lua.create_sequence_from(spans)
}

fn kind_name(kind: HighlightKind) -> &'static str {
    use HighlightKind::*;
    match kind {
        Default => "default",
        Comment => "comment",
        Arithmetic => "arithmetic",
        Parameter => "parameter",
        CommandSubstitution => "command_substitution",
        Quoted => "quoted",
        Operator => "operator",
        Assignment => "assignment",
        HyphenOption => "hyphen_option",
        Function => "function",
        Keyword => "keyword",
        Builtin => "builtin",
        Alias => "alias",
        ExternalCommand => "external_command",
        NotFoundCommand => "not_found_command",
        UnknownCommand => "unknown_command",
    }
}
