//! Exposes the shared glyph catalog using the terminal's current symbol policy.

use std::sync::{Arc, Mutex};

use mlua::{Lua, Table};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Mode {
    #[default]
    Auto,
    Ascii,
    Unicode,
    Nerd,
    Emoji,
}

impl Mode {
    pub(super) fn parse(name: Option<&str>) -> mlua::Result<Self> {
        match name.unwrap_or("auto") {
            "auto" => Ok(Self::Auto),
            "ascii" => Ok(Self::Ascii),
            "unicode" => Ok(Self::Unicode),
            "nerd" => Ok(Self::Nerd),
            "emoji" => Ok(Self::Emoji),
            _ => Err(mlua::Error::runtime(
                "symbol mode must be auto, ascii, unicode, nerd, or emoji",
            )),
        }
    }

    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Ascii => "ascii",
            Self::Unicode => "unicode",
            Self::Nerd => "nerd",
            Self::Emoji => "emoji",
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Selection {
    pub(super) mode: Mode,
    pub(super) source: &'static str,
}

impl Selection {
    pub(super) fn get(self, name: &str) -> mlua::Result<&'static str> {
        // Each row lists ASCII, Unicode text, Nerd Fonts, and optional emoji.
        // An empty value is intentional when a label would duplicate nearby text.
        let (ascii, unicode, nerd, emoji) = match name {
            "git.branch" => ("", "", "", None),
            "git.staged" => ("+", "+", "+", None),
            "git.modified" => ("~", "~", "~", None),
            "git.untracked" => ("?", "?", "?", None),
            "git.conflict" => ("!", "!", "!", None),
            "git.clean" => ("ok", "✓", "✓", None),
            "git.deleted" => ("-", "−", "−", None),
            "git.renamed" => ("R", "→", "→", None),
            "git.stashed" => ("$", "$", "$", None),
            "git.ahead" => ("ahead:", "↑", "↑", None),
            "git.behind" => ("behind:", "↓", "↓", None),
            "home" => ("~", "~", "\u{f015}", Some("🏠")),
            "folder" => ("dir", "dir", "\u{f07b}", Some("📁")),
            "folder.open" => ("dir", "dir", "\u{f07c}", Some("📂")),
            "drive.external" => ("disk", "disk", "\u{f0a0}", None),
            "drive.network" => ("net", "net", "\u{f6ff}", Some("🌐")),
            "file" => ("file", "file", "\u{f15b}", Some("📄")),
            "file.document" => ("doc", "doc", "\u{f15c}", Some("📄")),
            "file.link" => ("link", "link", "\u{f0c1}", Some("🔗")),
            "prompt" => (">", "›", "›", None),
            "prompt.error" => ("!>", "!›", "!›", None),
            "success" => ("ok", "✓", "✓", None),
            "warning" => ("!", "!", "\u{f071}", Some("⚠️")),
            "error" => ("!", "×", "×", None),
            "ssh" => ("ssh", "ssh", "\u{f120}", None),
            "jobs" => ("jobs", "jobs", "\u{f085}", None),
            "duration" | "time" => ("time", "time", "\u{f017}", None),
            _ => return Err(mlua::Error::runtime(format!("unknown symbol: {name}"))),
        };
        Ok(match self.mode {
            Mode::Ascii | Mode::Auto => ascii,
            Mode::Unicode => unicode,
            Mode::Nerd => nerd,
            Mode::Emoji => emoji.unwrap_or(unicode),
        })
    }

    pub(super) const fn uses_icons(self) -> bool {
        matches!(self.mode, Mode::Nerd | Mode::Emoji)
    }
}

pub(super) fn install(lua: &Lua, state: &Arc<Mutex<super::State>>) -> mlua::Result<()> {
    let api = lua.create_table()?;
    let owner = state.clone();
    api.set(
        "get",
        lua.create_function(move |_, (name, mode): (String, Option<String>)| {
            let mode = Mode::parse(mode.as_deref())?;
            let state = owner.lock().expect("Lua session state");
            state
                .terminal
                .select(mode, state.glyph_support_for_read())
                .get(&name)
        })?,
    )?;
    let package: Table = lua.globals().get("package")?;
    let loaded: Table = package.get("loaded")?;
    loaded.set("blush.symbols", api)
}
