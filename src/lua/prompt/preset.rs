//! Renders the default two-line prompt and its compact submission marker.

use std::borrow::Cow;

use mlua::{Lua, Table};
use nu_ansi_term::{Color, Style};

use super::{
    Context, Runtime, git,
    layout::{self, Layout, Segment},
    modules::{self, Module, Outcome},
    status_modules, symbol_mode, symbols,
};

const COMPACT_WIDTH: usize = 48;
const MUTED: Color = Color::DarkGray;
const PINNED: i32 = i32::MAX;

pub(super) struct DefaultPrompt {
    symbols: symbols::Mode,
    character: String,
    transient: bool,
    right: Vec<Module>,
}

impl DefaultPrompt {
    pub(super) fn parse(lua: &Lua, options: Table, workspace: bool) -> mlua::Result<Self> {
        let character = options
            .get::<Option<String>>("character")?
            .unwrap_or_else(|| "$".into());
        if character.trim().is_empty() || character.chars().any(char::is_control) {
            return Err(mlua::Error::runtime(
                "prompt character must be nonempty printable text",
            ));
        }
        Ok(Self {
            symbols: symbol_mode(&options)?,
            character: format!("{} ", character.trim_end()),
            transient: options
                .get::<Option<bool>>("transient")?
                .unwrap_or(workspace),
            right: status_modules(lua)?,
        })
    }

    pub(super) fn render(&self, lua: &Lua, rt: &Runtime, context: Table) -> mlua::Result<Table> {
        let ctx = rt.context(&context, self.symbols)?;
        let compact = ctx.width.is_some_and(|width| width < COMPACT_WIDTH);
        let mut left = vec![Segment::new("#".into(), PINNED, Color::Blue.bold())];
        let account = (!compact)
            .then(|| rt.locations.username(ctx.refresh.clone()))
            .flatten();
        let username = account.as_deref().and_then(Option::as_deref);
        left.extend(identity(&ctx, username, compact));
        left.push(directory(rt, &ctx, username.is_none()));
        left.extend(git_segment(rt, &ctx));
        if !compact && let Some(clock) = &ctx.round_clock {
            left.push(Segment::new(format!("[{clock}]"), 0, Style::new()));
        }
        for segment in &mut left {
            segment.set_background(ctx.prompt_header_background);
        }
        left.push(Segment::new("\n".into(), PINNED, Style::new()));
        left.push(Segment::new(
            self.character.clone(),
            PINNED,
            Color::LightRed.bold().on(ctx.input_background),
        ));

        let right = self
            .right
            .iter()
            .filter_map(|module| match module.evaluate(rt, &ctx) {
                Outcome::Show(text) => Some(Segment::new(
                    text,
                    module.priority,
                    module
                        .base_style(true, ctx.status)
                        .on(ctx.prompt_header_background),
                )),
                _ => None,
            })
            .collect::<Vec<_>>();
        let mut layout = Layout { left, right };
        layout.fit(ctx.width, " ", |_| {});
        let header_style = Style::new().on(ctx.prompt_header_background);
        let separator = if ctx.color {
            Cow::Owned(header_style.paint(" ").to_string())
        } else {
            Cow::Borrowed(" ")
        };
        let mut left = layout::format(&layout.left, &separator, ctx.color);
        if ctx.color {
            layout::fill_header(&mut left, header_style);
        }
        let result = lua.create_table()?;
        result.set("left", left)?;
        result.set(
            "right",
            layout::format(&layout.right, &separator, ctx.color),
        )?;
        if self.transient {
            result.set(
                "transient",
                layout::format(
                    &[Segment::new(
                        self.character.clone(),
                        PINNED,
                        MUTED.on(ctx.input_background),
                    )],
                    " ",
                    ctx.color,
                ),
            )?;
        }
        Ok(result)
    }
}

fn identity(ctx: &Context<'_>, username: Option<&str>, compact: bool) -> Option<Segment> {
    let connection = ctx.connection();
    let remote = connection.is_ssh();
    if compact && !remote {
        return None;
    }
    let host = connection.hostname().or(remote.then_some("ssh"));
    let mut parts = Vec::new();
    if let Some(username) = username {
        parts.push((username.to_owned(), Color::Cyan.normal()));
    }
    if let Some(host) = host {
        if username.is_some() {
            parts.push((" @ ".into(), Style::new()));
        } else if remote {
            parts.push(("@".into(), Style::new()));
        }
        let color = if remote {
            Color::LightBlue
        } else {
            Color::Green
        };
        parts.push((layout::literal(host), color.normal()));
    }
    (!parts.is_empty()).then(|| Segment::group(parts, if remote { 90 } else { 60 }))
}

fn directory(rt: &Runtime, ctx: &Context<'_>, show_home_username: bool) -> Segment {
    let path = modules::directory(ctx.cwd(), ctx.home(), 3);
    let location = rt.locations.lookup(
        ctx.cwd(),
        ctx.home(),
        show_home_username && ctx.icon("home", true).is_some(),
        ctx.refresh.clone(),
    );
    Segment::group(
        [
            ("in ".into(), Style::new()),
            (location.decorate(path, ctx.symbols), Color::Yellow.bold()),
        ],
        PINNED,
    )
}

fn git_segment(rt: &Runtime, ctx: &Context<'_>) -> Option<Segment> {
    let output = git::query(rt, ctx).ok()?;
    let status = git::status(&output).ok()?;
    let mut parts = vec![
        ("on ".into(), Style::new()),
        ("git:".into(), Color::Blue.normal()),
        (layout::literal(status.branch), Color::Cyan.normal()),
    ];
    if status.conflicts != 0 {
        parts.push((" conflict".into(), Color::Red.normal()));
    } else if status.staged != 0 || status.modified != 0 || status.untracked != 0 {
        parts.push((" x".into(), Color::Red.normal()));
    }
    for (key, count) in [("git.ahead", status.ahead), ("git.behind", status.behind)] {
        if count != 0 {
            parts.push((format!(" {}{count}", ctx.glyph(key)), MUTED.normal()));
        }
    }
    Some(Segment::group(parts, 80))
}
