//! Built-in prompt modules and the Lua configuration parsed for each instance.

use std::{
    path::{Component, Path},
    time::Duration,
};

use mlua::{Function, Table, Value};
use nu_ansi_term::{Color, Style};

use super::{Context, Runtime, git, layout::literal, project::Directory};
use crate::lua::theme::apply_style_fields;
use brush_interactive::theme::StylePatch;

#[derive(Clone)]
pub(super) struct Module {
    pub name: String,
    pub priority: i32,
    pub style: StylePatch,
    symbol: Option<String>,
    icon: bool,
    when: Predicate,
    kind: Kind,
}

#[derive(Clone)]
enum Kind {
    Directory {
        max_parts: usize,
    },
    Git {
        branch: bool,
        status: bool,
        prefix_on_fallback: bool,
    },
    Status {
        show_success: bool,
    },
    Duration {
        min_ms: u64,
    },
    Character {
        success: Option<String>,
        failure: Option<String>,
        mark_failure: bool,
    },
    Time {
        format: String,
        interval: Duration,
    },
    Runtime(RuntimeKind),
    Ssh,
    Jobs,
    Text(String),
    Custom {
        argv: Option<Vec<String>>,
        render: Option<Function>,
        ttl: Duration,
        timeout: Duration,
    },
}

#[derive(Clone, Copy)]
enum RuntimeKind {
    Python,
    Node,
    Rust,
    Go,
    Nix,
}

#[derive(Clone, Default)]
pub(super) struct Predicate {
    pub files: Vec<String>,
    pub folders: Vec<String>,
    pub extensions: Vec<String>,
    pub env: Vec<String>,
    callback: Option<Function>,
    disabled: bool,
}

pub(super) enum Outcome {
    Show(String),
    Hidden(&'static str),
    Pending,
    Failed(String),
}

impl Predicate {
    pub(super) fn parse(value: Value) -> mlua::Result<Self> {
        match value {
            Value::Nil | Value::Boolean(true) => Ok(Self::default()),
            Value::Boolean(false) => Ok(Self {
                disabled: true,
                ..Self::default()
            }),
            Value::Function(callback) => Ok(Self {
                callback: Some(callback),
                ..Self::default()
            }),
            Value::Table(table) => Ok(Self {
                files: list(&table, "files")?.unwrap_or_default(),
                folders: list(&table, "folders")?.unwrap_or_default(),
                extensions: list(&table, "extensions")?.unwrap_or_default(),
                env: list(&table, "env")?.unwrap_or_default(),
                callback: table.get("test")?,
                disabled: false,
            }),
            _ => Err(mlua::Error::runtime(
                "when expects a boolean, table, or function",
            )),
        }
    }

    pub(super) fn matches(
        &self,
        rt: &Runtime,
        ctx: &Context<'_>,
    ) -> Result<Option<bool>, mlua::Error> {
        if self.disabled {
            return Ok(Some(false));
        }
        if let Some(test) = &self.callback
            && !test.call::<bool>(ctx.lua.clone())?
        {
            return Ok(Some(false));
        }
        if self
            .env
            .iter()
            .any(|name| ctx.env(name).is_some_and(|value| !value.is_empty()))
        {
            return Ok(Some(true));
        }
        if self.files.is_empty() && self.folders.is_empty() && self.extensions.is_empty() {
            return Ok(Some(self.env.is_empty()));
        }
        Ok(rt.directory(ctx).map(|dir| self.matches_directory(&dir)))
    }

    fn matches_directory(&self, dir: &Directory) -> bool {
        self.files.iter().any(|name| dir.files.contains(name))
            || self.folders.iter().any(|name| dir.folders.contains(name))
            || self
                .extensions
                .iter()
                .any(|name| dir.extensions.contains(name.trim_start_matches('.')))
    }
}

fn list(table: &Table, key: &str) -> mlua::Result<Option<Vec<String>>> {
    table
        .get::<Option<Table>>(key)?
        .map(|values| values.sequence_values().collect())
        .transpose()
}

impl Module {
    pub(super) fn parse(name: &str, options: &Table) -> mlua::Result<Self> {
        let kind = match name {
            "directory" => Kind::Directory {
                max_parts: options.get::<Option<usize>>("max_parts")?.unwrap_or(3),
            },
            "git" => Kind::Git {
                branch: options.get::<Option<bool>>("branch")?.unwrap_or(true),
                status: options.get::<Option<bool>>("status")?.unwrap_or(true),
                prefix_on_fallback: options
                    .get::<Option<bool>>("prefix_on_fallback")?
                    .unwrap_or(false),
            },
            "status" => Kind::Status {
                show_success: options
                    .get::<Option<bool>>("show_success")?
                    .unwrap_or(false),
            },
            "duration" => Kind::Duration {
                min_ms: options.get::<Option<u64>>("min_ms")?.unwrap_or(500),
            },
            "character" => Kind::Character {
                success: options.get("success")?,
                failure: options.get("failure")?,
                mark_failure: options.get::<Option<bool>>("mark_failure")?.unwrap_or(true),
            },
            "time" => Kind::Time {
                format: options
                    .get::<Option<String>>("format")?
                    .unwrap_or_else(|| "%H:%M".into()),
                interval: Duration::from_millis(
                    options
                        .get::<Option<u64>>("refresh_ms")?
                        .unwrap_or(60_000)
                        .clamp(1000, 3_600_000),
                ),
            },
            "python" => Kind::Runtime(RuntimeKind::Python),
            "node" => Kind::Runtime(RuntimeKind::Node),
            "rust" => Kind::Runtime(RuntimeKind::Rust),
            "go" => Kind::Runtime(RuntimeKind::Go),
            "nix" => Kind::Runtime(RuntimeKind::Nix),
            "ssh" => Kind::Ssh,
            "jobs" => Kind::Jobs,
            "line_break" => Kind::Text("\n".into()),
            "text" => Kind::Text(options.get("text")?),
            "custom" => {
                let argv: Option<Vec<String>> = list(options, "argv")?;
                let render: Option<Function> = options.get("render")?;
                if argv
                    .as_ref()
                    .is_some_and(|argv| argv.first().is_none_or(String::is_empty))
                    || (argv.is_none() && render.is_none())
                {
                    return Err(mlua::Error::runtime(
                        "custom requires an argv list or a render function",
                    ));
                }
                Kind::Custom {
                    argv,
                    render,
                    ttl: Duration::from_millis(
                        options
                            .get::<Option<u64>>("ttl_ms")?
                            .unwrap_or(2000)
                            .clamp(50, 3_600_000),
                    ),
                    timeout: Duration::from_millis(
                        options
                            .get::<Option<u64>>("timeout_ms")?
                            .unwrap_or(1500)
                            .clamp(10, 10_000),
                    ),
                }
            }
            _ => unreachable!("registered prompt module"),
        };
        let mut style = StylePatch::default();
        if let Some(table) = options.get::<Option<Table>>("style")? {
            apply_style_fields(&mut style, table, name)?;
        }
        let when = Predicate::parse(options.get("when")?)?;
        let priority = options
            .get::<Option<i32>>("priority")?
            .unwrap_or(match kind {
                Kind::Character { .. } | Kind::Text(_) => i32::MAX,
                Kind::Directory { .. } => 100,
                Kind::Ssh => 90,
                Kind::Git { .. } | Kind::Status { .. } => 80,
                Kind::Duration { .. } => 50,
                _ => 25,
            });
        Ok(Self {
            name: options
                .get::<Option<String>>("name")?
                .unwrap_or_else(|| name.into()),
            symbol: options.get("symbol")?,
            icon: options.get::<Option<bool>>("icon")?.unwrap_or(false),
            priority,
            style,
            kind,
            when,
        })
    }

    pub(super) fn base_style(&self, accent: bool, status: u8) -> Style {
        if !accent {
            return Style::new();
        }
        match self.kind {
            Kind::Directory { .. } => Style::new().fg(Color::Cyan).bold(),
            Kind::Ssh => Style::new().fg(Color::LightBlue),
            Kind::Git { .. } => Style::new().fg(Color::Purple),
            Kind::Status { .. } => Style::new().fg(Color::Red),
            Kind::Duration { .. } => Style::new().fg(Color::Yellow),
            Kind::Character {
                mark_failure: true, ..
            } if status != 0 => Style::new().fg(Color::Red),
            Kind::Character { .. } if self.icon => Style::new().fg(Color::LightPurple),
            Kind::Character { .. } => Style::new().fg(Color::Green),
            _ => Style::new(),
        }
    }

    pub(super) fn evaluate(&self, rt: &Runtime, ctx: &Context<'_>) -> Outcome {
        match self.when.matches(rt, ctx) {
            Ok(Some(true)) => {}
            Ok(Some(false)) => return Outcome::Hidden("condition did not match"),
            Ok(None) => return Outcome::Pending,
            Err(error) => return Outcome::Failed(error.to_string()),
        }
        let result = match &self.kind {
            Kind::Directory { max_parts } => {
                let path = directory(ctx.cwd(), ctx.home(), *max_parts);
                let text = if self.icon && self.symbol.is_none() {
                    let facts = rt.locations.lookup(
                        ctx.cwd(),
                        ctx.home(),
                        ctx.symbols.uses_icons(),
                        ctx.refresh.clone(),
                    );
                    facts.decorate(path, ctx.symbols)
                } else {
                    path
                };
                Outcome::Show(text)
            }
            Kind::Git {
                branch,
                status,
                prefix_on_fallback,
            } => self.git(rt, ctx, *branch, *status, *prefix_on_fallback),
            Kind::Status { show_success } if *show_success || ctx.status != 0 => {
                Outcome::Show(format!("exit {}", ctx.status))
            }
            Kind::Status { .. } => Outcome::Hidden("successful command"),
            Kind::Duration { min_ms } => match ctx.duration_ms {
                Some(ms) if ms >= *min_ms => Outcome::Show(format_duration(ms)),
                _ => Outcome::Hidden("duration below threshold or unavailable"),
            },
            Kind::Character {
                success,
                failure,
                mark_failure,
            } => {
                let failed = *mark_failure && ctx.status != 0;
                let text = if failed { failure } else { success };
                Outcome::Show(match text {
                    Some(text) => text.clone(),
                    None if self.icon => {
                        let key = if failed { "prompt.error" } else { "prompt" };
                        format!("{} ", ctx.glyph(key))
                    }
                    None if failed => "!> ".into(),
                    None => "> ".into(),
                })
            }
            Kind::Time { format, interval } => {
                rt.tick(ctx, *interval);
                match jiff::fmt::strtime::format(format, &jiff::ZonedDateTime::now()) {
                    Ok(value) => Outcome::Show(value),
                    Err(error) => Outcome::Failed(error.to_string()),
                }
            }
            Kind::Runtime(kind) => kind.evaluate(rt, ctx),
            Kind::Ssh => {
                if ctx.is_ssh() {
                    let text = match ctx.hostname() {
                        Some(host)
                            if self.icon && self.symbol.is_none() && !ctx.symbols.uses_icons() =>
                        {
                            format!("@{}", literal(host))
                        }
                        Some(host) => literal(host),
                        None => "ssh".into(),
                    };
                    Outcome::Show(text)
                } else {
                    Outcome::Hidden("local session")
                }
            }
            Kind::Jobs if ctx.jobs > 0 => Outcome::Show(format!("{} jobs", ctx.jobs)),
            Kind::Jobs => Outcome::Hidden("no jobs"),
            Kind::Text(text) => Outcome::Show(text.clone()),
            Kind::Custom {
                argv,
                render,
                ttl,
                timeout,
            } => {
                let stdout = if let Some(argv) = argv {
                    match rt.command(ctx, argv, *ttl, *timeout) {
                        Outcome::Show(text) => Some(text),
                        unavailable => return unavailable,
                    }
                } else {
                    None
                };
                if let Some(render) = render {
                    match render.call::<Option<String>>((ctx.lua.clone(), stdout)) {
                        Ok(Some(text)) => Outcome::Show(literal(&text)),
                        Ok(None) => Outcome::Hidden("module returned nil"),
                        Err(error) => Outcome::Failed(error.to_string()),
                    }
                } else {
                    Outcome::Show(stdout.unwrap_or_default())
                }
            }
        };
        match result {
            Outcome::Show(text) if text.is_empty() => Outcome::Hidden("empty segment"),
            Outcome::Show(text) => {
                if let Some(symbol) = &self.symbol {
                    return Outcome::Show(format!("{symbol}{text}"));
                }
                if let Some(icon) = self.decorative_icon(ctx) {
                    return Outcome::Show(format!("{icon} {text}"));
                }
                Outcome::Show(text)
            }
            other => other,
        }
    }

    fn decorative_icon(&self, ctx: &Context<'_>) -> Option<&'static str> {
        if !self.icon || !ctx.symbols.uses_icons() {
            return None;
        }
        let name = match self.kind {
            Kind::Ssh => "ssh",
            Kind::Jobs => "jobs",
            Kind::Duration { .. } => "duration",
            Kind::Time { .. } => "time",
            _ => return None,
        };
        Some(ctx.glyph(name))
    }

    fn git(
        &self,
        rt: &Runtime,
        ctx: &Context<'_>,
        branch: bool,
        status: bool,
        prefix_on_fallback: bool,
    ) -> Outcome {
        let result = match git::query(rt, ctx) {
            Ok(result) => result,
            Err(unavailable) => return unavailable,
        };
        let git = match git::status(&result) {
            Ok(git) => git,
            Err(unavailable) => return unavailable,
        };
        let mut fields = Vec::new();
        if branch {
            let branch = literal(git.branch);
            let icon = ctx.glyph("git.branch");
            fields.push(if !self.icon || (icon.is_empty() && prefix_on_fallback) {
                format!("git:{branch}")
            } else if icon.is_empty() {
                branch
            } else {
                format!("{icon}{branch}")
            });
        }
        if status {
            for (prefix, count) in [
                (ctx.glyph("git.staged"), git.staged),
                (ctx.glyph("git.modified"), git.modified),
                (ctx.glyph("git.untracked"), git.untracked),
                (ctx.glyph("git.conflict"), git.conflicts),
                (
                    if self.icon {
                        ctx.glyph("git.ahead")
                    } else {
                        "ahead:"
                    },
                    git.ahead,
                ),
                (
                    if self.icon {
                        ctx.glyph("git.behind")
                    } else {
                        "behind:"
                    },
                    git.behind,
                ),
            ] {
                if count != 0 {
                    fields.push(format!("{prefix}{count}"));
                }
            }
        }
        Outcome::Show(fields.join(" "))
    }
}

impl RuntimeKind {
    fn evaluate(self, rt: &Runtime, ctx: &Context<'_>) -> Outcome {
        if matches!(self, Self::Python)
            && let Some(venv) = ctx
                .env("VIRTUAL_ENV")
                .or_else(|| ctx.env("CONDA_DEFAULT_ENV"))
            && !venv.is_empty()
        {
            return Outcome::Show(format!(
                "py:{}",
                literal(
                    Path::new(venv)
                        .file_name()
                        .and_then(|part| part.to_str())
                        .unwrap_or(venv)
                )
            ));
        }
        if matches!(self, Self::Nix)
            && ctx
                .env("IN_NIX_SHELL")
                .is_some_and(|value| !value.is_empty())
        {
            return Outcome::Show("nix".into());
        }
        let (files, extensions, argv, label, word) = match self {
            Self::Python => (
                &["pyproject.toml", "setup.py", "requirements.txt"][..],
                &["py"][..],
                &["python", "--version"][..],
                "py",
                1,
            ),
            Self::Node => (
                &["package.json", "package-lock.json", ".nvmrc"][..],
                &["js", "ts"][..],
                &["node", "--version"][..],
                "node",
                0,
            ),
            Self::Rust => (
                &["Cargo.toml", "rust-toolchain.toml"][..],
                &["rs"][..],
                &["rustc", "--version"][..],
                "rust",
                1,
            ),
            Self::Go => (
                &["go.mod", "go.work"][..],
                &["go"][..],
                &["go", "version"][..],
                "go",
                2,
            ),
            Self::Nix => (
                &["flake.nix", "shell.nix", "default.nix"][..],
                &["nix"][..],
                &[][..],
                "nix",
                0,
            ),
        };
        let Some(dir) = rt.directory(ctx) else {
            return Outcome::Pending;
        };
        if !files.iter().any(|name| dir.files.contains(*name))
            && !extensions.iter().any(|name| dir.extensions.contains(*name))
        {
            return Outcome::Hidden("project files did not match");
        }
        if argv.is_empty() {
            return Outcome::Show(label.into());
        }
        let argv: Vec<_> = argv.iter().map(|arg| (*arg).to_owned()).collect();
        match rt.command(ctx, &argv, Duration::from_secs(30), Duration::from_secs(2)) {
            Outcome::Show(version) => Outcome::Show(
                version
                    .split_whitespace()
                    .nth(word)
                    .map_or_else(|| label.into(), |version| format!("{label}:{version}")),
            ),
            outcome => outcome,
        }
    }
}

pub(super) fn directory(cwd: &Path, home: Option<&str>, max_parts: usize) -> String {
    let abbreviated = home.and_then(|home| cwd.strip_prefix(home).ok());
    let source = abbreviated.unwrap_or(cwd);
    let mut parts = source.components().collect::<Vec<_>>();
    let normal = parts
        .iter()
        .filter(|part| matches!(part, Component::Normal(_)))
        .count();
    if max_parts > 0 && normal > max_parts {
        parts.drain(..parts.len() - max_parts);
        format!(
            "…/{}",
            literal(
                &parts
                    .iter()
                    .collect::<std::path::PathBuf>()
                    .to_string_lossy()
            )
        )
    } else if abbreviated.is_some() {
        if source.as_os_str().is_empty() {
            "~".into()
        } else {
            format!("~/{}", literal(&source.to_string_lossy()))
        }
    } else {
        literal(&source.to_string_lossy())
    }
}

fn format_duration(ms: u64) -> String {
    let seconds = ms / 1000;
    match seconds {
        0 => format!("{ms}ms"),
        1..=59 => format!("{:.1}s", ms as f64 / 1000.0),
        60..=3599 => format!("{}m{}s", seconds / 60, seconds % 60),
        _ => format!("{}h{}m", seconds / 3600, (seconds / 60) % 60),
    }
}
