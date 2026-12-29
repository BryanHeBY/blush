//! Rust implementation of the independent blush.prompt Lua module.

mod connection;
mod git;
mod layout;
mod location;
mod modules;
mod preset;
mod probe;
mod project;
mod runtime_info;

use std::{
    borrow::Cow,
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant, SystemTime},
};

use brush_interactive::{
    session::{InputRoundId, InputRoundSnapshot},
    theme::{Color, StylePatch},
};
use mlua::{Function, Lua, Table, UserData, Value};

use super::{
    State, presentation,
    query::{Query, QueryCache, QueryEnvironment, QueryPolicy, QueryResult, RefreshTarget},
    symbols,
    theme::{apply_style_fields, input_background, prompt_header_background},
};
use layout::{Layout, Segment};
use modules::{Module, Outcome, Predicate};

struct Runtime {
    state: Weak<Mutex<State>>,
    queries: Arc<QueryCache>,
    projects: Arc<probe::Cache<PathBuf, project::Directory>>,
    locations: location::Cache,
    environment: Mutex<Option<(u64, QueryEnvironment)>>,
    timer: Mutex<Option<Timer>>,
}

struct Timer {
    round: InputRoundId,
    deadline: Instant,
    task: tokio::task::AbortHandle,
}

impl Drop for Timer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct LuaModule(Module);

impl UserData for LuaModule {}

struct Context<'a> {
    lua: &'a Table,
    round: Option<Arc<InputRoundSnapshot>>,
    refresh: Option<RefreshTarget>,
    fallback_cwd: PathBuf,
    status: u8,
    duration_ms: Option<u64>,
    jobs: usize,
    width: Option<usize>,
    color: bool,
    input_background: Color,
    prompt_header_background: Color,
    symbols: symbols::Selection,
    round_clock: Option<Arc<str>>,
}

impl Context<'_> {
    fn cwd(&self) -> &Path {
        self.round
            .as_ref()
            .map_or(self.fallback_cwd.as_path(), |round| {
                &round.session.working_dir
            })
    }

    fn env(&self, name: &str) -> Option<&str> {
        self.round.as_ref()?.env(name)
    }

    fn home(&self) -> Option<&str> {
        self.round.as_deref().and_then(round_home)
    }

    fn connection(&self) -> connection::Connection<'_> {
        connection::Connection::new(self.round.as_deref())
    }

    fn glyph(&self, name: &'static str) -> &'static str {
        self.symbols.get(name).expect("built-in prompt symbol")
    }

    fn icon(&self, name: &'static str, bold: bool) -> Option<&'static str> {
        self.symbols
            .icon(name, bold)
            .expect("built-in prompt symbol")
    }
}

fn round_home(round: &InputRoundSnapshot) -> Option<&str> {
    let home = round.env("HOME").filter(|home| !home.is_empty());
    #[cfg(windows)]
    let home = home.or_else(|| round.env("USERPROFILE").filter(|home| !home.is_empty()));
    home
}

impl Runtime {
    fn context<'a>(&self, lua: &'a Table, symbols: symbols::Mode) -> mlua::Result<Context<'a>> {
        let state = self
            .state
            .upgrade()
            .ok_or_else(|| mlua::Error::runtime("Blush session ended"))?;
        let round = super::round_snapshot(&state);
        let refresh = RefreshTarget::current(&state);
        let (color, symbols, round_clock, input_background, prompt_header_background) = {
            let state = state.lock().unwrap();
            let theme = state.active_theme.as_ref().unwrap_or(&state.theme);
            (
                state.color,
                state
                    .terminal
                    .select(symbols, state.glyph_support_for_read()),
                state.round_clock.clone(),
                input_background(theme),
                prompt_header_background(theme),
            )
        };
        let width = match lua.get::<Option<Table>>("terminal")? {
            Some(terminal) => terminal.get("columns")?,
            None => None,
        };
        Ok(Context {
            round,
            refresh,
            fallback_cwd: lua
                .get::<Option<String>>("cwd")?
                .map(PathBuf::from)
                .unwrap_or_default(),
            status: lua
                .get::<Option<u8>>("last_exit_status")?
                .unwrap_or_default(),
            duration_ms: lua.get("last_command_duration_ms")?,
            jobs: lua.get::<Option<usize>>("jobs")?.unwrap_or_default(),
            width,
            color,
            input_background,
            prompt_header_background,
            symbols,
            round_clock,
            lua,
        })
    }

    fn directory(&self, ctx: &Context<'_>) -> Option<Arc<project::Directory>> {
        self.projects.get(
            ctx.cwd().to_path_buf(),
            project::TTL,
            ctx.refresh.clone(),
            |path| project::scan(path),
        )
    }

    fn query(
        &self,
        ctx: &Context<'_>,
        argv: &[String],
        ttl: Duration,
        timeout: Duration,
        refresh_each_round: bool,
    ) -> mlua::Result<Option<Arc<QueryResult>>> {
        let Some(round) = &ctx.round else {
            return Ok(None);
        };
        let Some((program, args)) = argv.split_first() else {
            return Ok(None);
        };
        let env = {
            let mut cached = self.environment.lock().unwrap();
            if cached.as_ref().is_none_or(|(id, _)| *id != round.round) {
                *cached = Some((round.round, Query::round_env(round)));
            }
            // Built-in and custom probes share the captured environment on all redraws.
            cached.as_ref().unwrap().1.clone()
        };
        self.queries.refresh(
            Query::with_round_env(round, env, program.clone(), args.to_vec()),
            QueryPolicy {
                ttl,
                timeout,
                refresh: ctx.refresh.clone(),
                refresh_each_round,
            },
        )
    }

    fn command(
        &self,
        ctx: &Context<'_>,
        argv: &[String],
        ttl: Duration,
        timeout: Duration,
    ) -> Outcome {
        match self.query(ctx, argv, ttl, timeout, false) {
            Ok(Some(result)) => match result.as_ref() {
                Ok(output) if output.status.success() => Outcome::Show(layout::literal(
                    String::from_utf8_lossy(&output.stdout).trim(),
                )),
                Ok(output) => Outcome::Failed(format!("command {}", output.status)),
                Err(error) => Outcome::Failed(error.to_string()),
            },
            Ok(None) => Outcome::Pending,
            Err(error) => Outcome::Failed(error.to_string()),
        }
    }

    fn tick(&self, ctx: &Context<'_>, interval: Duration) {
        let Some(refresh) = ctx.refresh.clone() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let elapsed = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        let delay = Duration::from_millis(
            (interval.as_millis() - elapsed.as_millis() % interval.as_millis()) as u64,
        );
        let deadline = Instant::now() + delay;
        let mut timer = self.timer.lock().unwrap();
        if timer.as_ref().is_some_and(|timer| {
            timer.round == refresh.round()
                && timer.deadline > Instant::now()
                && timer.deadline <= deadline
                && !timer.task.is_finished()
        }) {
            return;
        }
        let round = refresh.round();
        let task = runtime
            .spawn(async move {
                tokio::time::sleep_until(deadline.into()).await;
                refresh.notify();
            })
            .abort_handle();
        *timer = Some(Timer {
            round,
            deadline,
            task,
        });
    }
}

#[derive(Default)]
struct LayoutSpec {
    left: Vec<Module>,
    right: Vec<Module>,
    continuation: Option<Vec<Module>>,
    transient: Option<Vec<Module>>,
}

struct Spec {
    base: LayoutSpec,
    profiles: Vec<(Predicate, LayoutSpec)>,
    separator: String,
    separator_style: StylePatch,
    accent: bool,
    paint_prompt_background: bool,
    palette: HashMap<String, StylePatch>,
    symbols: symbols::Mode,
}

impl Spec {
    fn classic_layout(lua: &Lua, options: Table) -> mlua::Result<Self> {
        let with_icon = |name| Module::parse(name, &lua.create_table_from([("icon", true)])?);
        let plain = |name| Module::parse(name, &lua.create_table()?);
        let git = lua.create_table_from([("icon", true), ("prefix_on_fallback", true)])?;
        let transient = lua.create_table_from([("icon", true), ("mark_failure", false)])?;
        transient.set("style", lua.create_table_from([("fg", "bright_black")])?)?;
        Ok(Self {
            base: LayoutSpec {
                left: vec![
                    with_icon("ssh")?,
                    with_icon("directory")?,
                    Module::parse("git", &git)?,
                    plain("line_break")?,
                    with_icon("character")?,
                ],
                right: status_modules(lua)?,
                transient: Some(vec![Module::parse("character", &transient)?]),
                continuation: None,
            },
            profiles: Vec::new(),
            separator: " ".into(),
            separator_style: StylePatch::default(),
            accent: true,
            paint_prompt_background: true,
            palette: HashMap::new(),
            symbols: symbol_mode(&options)?,
        })
    }

    fn parse(lua: &Lua, table: Table) -> mlua::Result<Self> {
        let preset: Option<String> = table.get("preset")?;
        let accent = match preset.as_deref() {
            Some("plain") => false,
            Some("accent") | None => true,
            Some(_) => {
                return Err(mlua::Error::runtime(
                    "prompt preset must be plain or accent",
                ));
            }
        };
        let mut palette = HashMap::new();
        if let Some(styles) = table.get::<Option<Table>>("palette")? {
            for entry in styles.pairs::<String, Table>() {
                let (name, style) = entry?;
                let mut patch = StylePatch::default();
                apply_style_fields(&mut patch, style, &name)?;
                palette.insert(name, patch);
            }
        }
        let mut profiles = Vec::new();
        if let Some(profiles_table) = table.get::<Option<Table>>("profiles")? {
            for profile in profiles_table.sequence_values::<Table>() {
                let profile = profile?;
                profiles.push((
                    Predicate::parse(profile.get("when")?)?,
                    LayoutSpec::parse(lua, &profile)?,
                ));
            }
        }
        let mut separator_style = StylePatch::default();
        if let Some(fields) = table.get::<Option<Table>>("separator_style")? {
            apply_style_fields(&mut separator_style, fields, "separator_style")?;
        }
        Ok(Self {
            base: LayoutSpec::parse(lua, &table)?,
            profiles,
            separator: table
                .get::<Option<String>>("separator")?
                .unwrap_or_else(|| " ".into()),
            separator_style,
            accent,
            paint_prompt_background: false,
            palette,
            symbols: symbol_mode(&table)?,
        })
    }

    fn render(
        &self,
        lua: &Lua,
        rt: &Runtime,
        context: Table,
        explain: bool,
    ) -> mlua::Result<Table> {
        let ctx = rt.context(&context, self.symbols)?;
        let selected = self
            .profiles
            .iter()
            .find(|(when, _)| matches!(when.matches(rt, &ctx), Ok(Some(true))))
            .map_or(&self.base, |(_, spec)| spec);
        let mut diagnostics = Vec::new();
        let mut layout = Layout {
            left: self.collect(rt, &ctx, &selected.left, &mut diagnostics, explain),
            right: self.collect(rt, &ctx, &selected.right, &mut diagnostics, explain),
        };
        layout.fit(ctx.width, &self.separator, |index| {
            let (_, status, detail) = &mut diagnostics[index];
            *status = "hidden";
            *detail = "terminal width".into();
        });
        let header_style = nu_ansi_term::Style::new().on(ctx.prompt_header_background);
        let paint_header = self.paint_prompt_background && ctx.color;
        let separator_style = if paint_header {
            header_style
        } else {
            self.separator_style.apply(nu_ansi_term::Style::new())
        };
        let separator = if ctx.color && separator_style != nu_ansi_term::Style::new() {
            Cow::Owned(separator_style.paint(&self.separator).to_string())
        } else {
            Cow::Borrowed(self.separator.as_str())
        };
        let mut left = layout::format(&layout.left, &separator, ctx.color);
        if paint_header {
            layout::fill_header(&mut left, header_style);
        }
        let result = lua.create_table()?;
        result.set("left", left)?;
        result.set(
            "right",
            layout::format(&layout.right, &separator, ctx.color),
        )?;
        for (name, modules) in [
            ("continuation", &selected.continuation),
            ("transient", &selected.transient),
        ] {
            if let Some(modules) = modules {
                let segments = self.collect(rt, &ctx, modules, &mut diagnostics, explain);
                result.set(name, layout::format(&segments, &separator, ctx.color))?;
            }
        }
        if explain {
            let entries = diagnostics
                .into_iter()
                .map(|(name, status, detail)| {
                    lua.create_table_from([
                        ("module", name),
                        ("status", status.into()),
                        ("detail", detail),
                    ])
                })
                .collect::<mlua::Result<Vec<_>>>()?;
            result.set("modules", lua.create_sequence_from(entries)?)?;
        }
        Ok(result)
    }

    fn collect(
        &self,
        rt: &Runtime,
        ctx: &Context<'_>,
        modules: &[Module],
        diagnostics: &mut Vec<(String, &'static str, String)>,
        explain: bool,
    ) -> Vec<Segment> {
        let mut segments = Vec::new();
        for module in modules {
            let module_style = || {
                let mut style = module.base_style(self.accent, ctx.status);
                if self.paint_prompt_background {
                    style.background = Some(if module.name == "character" {
                        ctx.input_background
                    } else {
                        ctx.prompt_header_background
                    });
                }
                if let Some(palette) = self.palette.get(&module.name) {
                    style = palette.apply(style);
                }
                module.style.apply(style)
            };
            let (status, detail) = match module.evaluate(rt, ctx) {
                Outcome::Show(text) => {
                    let detail = if explain { text.clone() } else { String::new() };
                    let mut segment = Segment::new(text, module.priority, module_style());
                    segment.diagnostic_index = explain.then_some(diagnostics.len());
                    segments.push(segment);
                    ("shown", detail)
                }
                Outcome::Fragments(fragments) => {
                    let detail = if explain {
                        fragments.iter().map(|(text, _)| text.as_str()).collect()
                    } else {
                        String::new()
                    };
                    let style = module_style();
                    let parts = fragments
                        .into_iter()
                        .map(|(text, patch)| (text, patch.apply(style)));
                    let mut segment = Segment::group(parts, module.priority);
                    segment.diagnostic_index = explain.then_some(diagnostics.len());
                    segments.push(segment);
                    ("shown", detail)
                }
                Outcome::Hidden(reason) => (
                    "hidden",
                    if explain {
                        reason.into()
                    } else {
                        String::new()
                    },
                ),
                Outcome::Pending => ("pending", String::new()),
                Outcome::Failed(error) => ("failed", error),
            };
            if explain {
                diagnostics.push((module.name.clone(), status, detail));
            }
        }
        segments
    }
}

fn status_modules(lua: &Lua) -> mlua::Result<Vec<Module>> {
    let duration = lua.create_table_from([("min_ms", 1000)])?;
    duration.set("icon", true)?;
    Ok(vec![
        Module::parse("jobs", &lua.create_table_from([("icon", true)])?)?,
        Module::parse("duration", &duration)?,
        Module::parse("status", &lua.create_table()?)?,
    ])
}

fn symbol_mode(options: &Table) -> mlua::Result<symbols::Mode> {
    symbols::Mode::parse(options.get::<Option<String>>("symbols")?.as_deref())
}

impl LayoutSpec {
    fn parse(lua: &Lua, table: &Table) -> mlua::Result<Self> {
        Ok(Self {
            left: parse_modules(lua, table.get("left")?)?.unwrap_or_default(),
            right: parse_modules(lua, table.get("right")?)?.unwrap_or_default(),
            continuation: parse_modules(lua, table.get("continuation")?)?,
            transient: parse_modules(lua, table.get("transient")?)?,
        })
    }
}

fn parse_modules(lua: &Lua, value: Value) -> mlua::Result<Option<Vec<Module>>> {
    let parse = |element| match element {
        Value::UserData(module) => Ok(module.borrow::<LuaModule>()?.0.clone()),
        Value::String(text) => Module::parse("text", &lua.create_table_from([("text", text)])?),
        _ => Err(mlua::Error::runtime(
            "expected a prompt module or literal text",
        )),
    };
    match value {
        Value::Nil => Ok(None),
        Value::Table(list) => list
            .sequence_values::<Value>()
            .map(|item| parse(item?))
            .collect::<mlua::Result<_>>()
            .map(Some),
        element => Ok(Some(vec![parse(element)?])),
    }
}

fn default_provider(
    lua: &Lua,
    runtime: Arc<Runtime>,
    options: Option<Table>,
    workspace: bool,
) -> mlua::Result<Function> {
    let spec = preset::DefaultPrompt::parse(
        lua,
        options.map_or_else(|| lua.create_table(), Ok)?,
        workspace,
    )?;
    lua.create_function(move |lua, context: Table| {
        if context.get::<Option<bool>>("at_windows_virtual_root")? == Some(true) {
            return Ok(None);
        }
        spec.render(lua, &runtime, context).map(Some)
    })
}

fn classic_provider(
    lua: &Lua,
    runtime: Arc<Runtime>,
    options: Option<Table>,
) -> mlua::Result<Function> {
    let spec = Spec::classic_layout(lua, options.map_or_else(|| lua.create_table(), Ok)?)?;
    lua.create_function(move |lua, context: Table| {
        if context.get::<Option<bool>>("at_windows_virtual_root")? == Some(true) {
            return Ok(None);
        }
        spec.render(lua, &runtime, context, false).map(Some)
    })
}

pub(super) fn install(lua: &Lua, state: &Arc<Mutex<State>>) -> mlua::Result<()> {
    let package: Table = lua.globals().get("package")?;
    let loaded: Table = package.get("loaded")?;
    let module = lua.create_table()?;
    let runtime = Arc::new(Runtime {
        state: Arc::downgrade(state),
        queries: Arc::default(),
        projects: Arc::default(),
        locations: location::Cache::default(),
        environment: Mutex::new(None),
        timer: Mutex::new(None),
    });
    for name in [
        "directory",
        "git",
        "status",
        "duration",
        "character",
        "time",
        "ssh",
        "jobs",
        "python",
        "node",
        "rust",
        "go",
        "nix",
        "custom",
        "text",
        "line_break",
    ] {
        module.set(
            name,
            lua.create_function(move |lua, options: Option<Table>| {
                let options = options.map_or_else(|| lua.create_table(), Ok)?;
                lua.create_userdata(LuaModule(Module::parse(name, &options)?))
            })?,
        )?;
    }
    let render = runtime.clone();
    module.set(
        "connection",
        lua.create_function(move |lua, ()| {
            let Some(round) = render
                .state
                .upgrade()
                .and_then(|state| super::round_snapshot(&state))
            else {
                return Ok(None);
            };
            connection::Connection::new(Some(&round))
                .to_lua(lua)
                .map(Some)
        })?,
    )?;
    let render = runtime.clone();
    module.set(
        "location",
        lua.create_function(move |lua, options: Option<Table>| {
            let Some(state) = render.state.upgrade() else {
                return Ok(None);
            };
            let Some(round) = super::round_snapshot(&state) else {
                return Ok(None);
            };
            let cwd = &round.session.working_dir;
            let home = round_home(&round);
            let refresh = RefreshTarget::current(&state);
            let (account, max_parts) = match options {
                Some(options) => (
                    options.get::<Option<bool>>("account")?.unwrap_or(false),
                    options.get::<Option<usize>>("max_parts")?.unwrap_or(3),
                ),
                None => (false, 3),
            };
            let facts = render.locations.lookup(cwd, home, true, refresh.clone());
            let table = lua.create_table()?;
            table.set("path", cwd.to_string_lossy().as_ref())?;
            table.set("short_path", modules::directory(cwd, home, max_parts))?;
            table.set("home", home)?;
            table.set("at_home", facts.at_home)?;
            table.set("username", facts.username())?;
            if account {
                if facts.at_home {
                    table.set("account", facts.username())?;
                } else {
                    let account = render.locations.username(refresh);
                    table.set("account", account.as_deref().and_then(Option::as_deref))?;
                }
            }
            if let Some(volume) = facts.volume.as_deref() {
                table.set("volume", volume.kind.name())?;
                table.set("volume_type", volume.kind.volume_type())?;
                table.set("filesystem", volume.filesystem.as_deref())?;
                table.set(
                    "mount_point",
                    volume
                        .mount_point
                        .as_ref()
                        .map(|path| path.to_string_lossy()),
                )?;
            }
            Ok(Some(table))
        })?,
    )?;
    let render = runtime.clone();
    module.set(
        "project",
        lua.create_function(move |lua, context: Table| {
            let ctx = render.context(&context, symbols::Mode::Auto)?;
            let Some(project) = render.directory(&ctx) else {
                return Ok(None);
            };
            let table = lua.create_table()?;
            table.set("path", ctx.cwd().to_string_lossy().as_ref())?;
            table.set("readable", project.readable)?;
            table.set("truncated", project.truncated)?;
            for (key, items) in [
                ("files", &project.files),
                ("folders", &project.folders),
                ("extensions", &project.extensions),
            ] {
                table.set(
                    key,
                    lua.create_table_from(items.iter().map(|item| (item.as_str(), true)))?,
                )?;
            }
            Ok(Some(table))
        })?,
    )?;
    let render = runtime.clone();
    module.set(
        "runtime_info",
        lua.create_function(move |lua, (context, name): (Table, String)| {
            let kind = runtime_info::RuntimeKind::parse(&name)?;
            let ctx = render.context(&context, symbols::Mode::Auto)?;
            let (info, state) = kind.info(lua, &render, &ctx)?;
            if let Some(info) = &info {
                info.set("kind", name)?;
            }
            Ok((info, state))
        })?,
    )?;
    let render = runtime.clone();
    module.set(
        "git_status",
        lua.create_function(move |lua, context: Table| {
            let ctx = render.context(&context, symbols::Mode::Auto)?;
            let Ok(result) = git::query(&render, &ctx) else {
                return Ok(None);
            };
            let Ok(status) = git::status(&result) else {
                return Ok(None);
            };
            let table = lua.create_table()?;
            table.set("branch", layout::literal(status.branch))?;
            table.set("staged", status.staged)?;
            table.set("modified", status.modified)?;
            table.set("untracked", status.untracked)?;
            table.set("conflicts", status.conflicts)?;
            table.set("ahead", status.ahead)?;
            table.set("behind", status.behind)?;
            Ok(Some(table))
        })?,
    )?;
    let render = runtime.clone();
    module.set(
        "compose",
        lua.create_function(move |lua, options: Table| {
            let spec = Spec::parse(lua, options)?;
            let render = render.clone();
            lua.create_function(move |lua, context: Table| {
                spec.render(lua, &render, context, false)
            })
        })?,
    )?;
    let (workspace, use_default_prompt) = {
        let state = state.lock().unwrap();
        (state.workspace, state.use_default_prompt)
    };
    for (name, classic) in [("default", false), ("classic", true)] {
        let render = runtime.clone();
        module.set(
            name,
            lua.create_function(move |lua, options: Option<Table>| {
                if classic {
                    classic_provider(lua, render.clone(), options)
                } else {
                    default_provider(lua, render.clone(), options, workspace)
                }
            })?,
        )?;
    }
    if use_default_prompt {
        let provider = classic_provider(lua, runtime.clone(), None)?;
        state.lock().unwrap().providers.default_prompt = Some(presentation::prompt_provider(
            lua,
            provider,
            Vec::new(),
            true,
        ));
    }
    module.set(
        "explain",
        lua.create_function(move |lua, (options, context): (Table, Table)| {
            Spec::parse(lua, options)?.render(lua, &runtime, context, true)
        })?,
    )?;
    loaded.set("blush.prompt", module)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classic_prompt_uses_a_tint_of_the_input_background() -> mlua::Result<()> {
        let lua = Lua::new();
        let state = Arc::new(Mutex::new(State {
            color: true,
            ..State::default()
        }));
        let ui = lua.create_table()?;
        super::super::theme::install(&lua, &ui, &state)?;
        lua.globals().set("theme", ui.get::<Table>("theme")?)?;
        install(&lua, &state)?;
        lua.load(
            r##"
local prompt = require("blush.prompt").classic { symbols = "ascii" }
local function check(header_color, input_color)
    local rendered = prompt({ cwd = "/project", jobs = 1, last_exit_status = 1 })
    local header, marker = rendered.left:match("^(.-)\n(.*)$")
    assert(header:find("/project", 1, true))
    assert(header:find("\027[48;2;" .. header_color .. "m\027[K\027[0m", 1, true))
    assert(marker:find("48;2;" .. input_color, 1, true) and marker:find("m!> \027[0m", 1, true))
    assert(rendered.right:find("\027[48;2;" .. header_color .. "m \027[0m", 1, true))
    assert(rendered.transient:find("48;2;" .. input_color, 1, true))
end
check("54;58;80", "43;47;64")
theme.patch("input.background", "#000000")
check("23;23;23", "0;0;0")
theme.patch("input.background", "#332449")
assert(theme.get("prompt.continuation.bg") == "#332449")
check("69;56;89", "51;36;73")
theme.patch("input.background", "#f4efff")
check("222;217;232", "244;239;255")
theme.patch("prompt.left.bg", "#123456")
check("18;52;86", "244;239;255")
"##,
        )
        .exec()
    }

    #[test]
    fn composes_profiles_and_explains_hidden_modules() -> mlua::Result<()> {
        let lua = Lua::new();
        let state = Arc::new(Mutex::new(State::default()));
        install(&lua, &state)?;
        lua.load(
            r#"
local p = require("blush.prompt")
local options = {
    preset = "plain",
    left = "fallback",
    profiles = {{
        when = function(ctx) return ctx.cwd == "/project" end,
        left = {
            "work",
            p.custom { name = "lua", render = function(ctx) return ctx.cwd end },
            p.text { name = "disabled", text = "hidden", when = false },
            p.character(),
        },
        right = { p.text { name = "right", text = "extra", priority = 0 } },
        continuation = "more> ",
        transient = "cmd> ",
    }},
}
local provider = p.compose(options)
assert(provider({ cwd = "/other" }).left == "fallback")
local context = { cwd = "/project", last_exit_status = 1, terminal = { columns = 19 } }
local rendered = provider(context)
assert(rendered.left == "work /project !> " and rendered.right == "")
assert(rendered.continuation == "more> " and rendered.transient == "cmd> ")
local report = p.explain(options, context)
assert(report.modules[2].module == "lua" and report.modules[2].status == "shown")
assert(report.modules[3].module == "disabled" and report.modules[3].status == "hidden")
assert(report.modules[5].module == "right" and report.modules[5].detail == "terminal width")
"#,
        )
        .exec()
    }
}
