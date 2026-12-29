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
    /// Absent when the caller has explicitly declared or requested Nerd glyphs.
    pub(super) coverage: Option<FontCoverage>,
}

const NERD_POINTS: [char; 13] = [
    '\u{e0a0}', '\u{f015}', '\u{f07b}', '\u{f07c}', '\u{f0a0}', '\u{f6ff}', '\u{f15b}', '\u{f15c}',
    '\u{f0c1}', '\u{f071}', '\u{f120}', '\u{f085}', '\u{f017}',
];

#[derive(Clone, Copy, Default)]
pub(super) struct GlyphMask(u16);

impl GlyphMask {
    pub(super) fn matching(mut has: impl FnMut(char) -> bool) -> Self {
        Self(
            NERD_POINTS
                .iter()
                .enumerate()
                .fold(0, |bits, (index, &point)| {
                    bits | (u16::from(has(point)) << index)
                }),
        )
    }

    #[cfg(target_os = "linux")]
    pub(super) fn merge(&mut self, other: Self) {
        self.0 |= other.0;
    }

    fn contains(self, point: char) -> bool {
        NERD_POINTS
            .iter()
            .position(|&known| known == point)
            .is_some_and(|index| self.0 & (1 << index) != 0)
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct FontCoverage {
    pub(super) regular: GlyphMask,
    pub(super) bold: GlyphMask,
}

impl FontCoverage {
    pub(super) fn bundled() -> Self {
        // The default symbols fonts cover the common glyphs. U+F6FF is not in
        // the bundled Nerd Font symbol ranges used for automatic selection.
        let available = GlyphMask::matching(|point| point != '\u{f6ff}');
        Self {
            regular: available,
            bold: available,
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn has_icons(self) -> bool {
        self.regular.0 != 0 || self.bold.0 != 0
    }
}

struct Glyph {
    ascii: &'static str,
    unicode: &'static str,
    nerd: &'static str,
    emoji: Option<&'static str>,
}

impl Glyph {
    fn lookup(name: &str) -> mlua::Result<Self> {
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
        Ok(Self {
            ascii,
            unicode,
            nerd,
            emoji,
        })
    }
}

impl Selection {
    pub(super) fn get(self, name: &str) -> mlua::Result<&'static str> {
        let glyph = Glyph::lookup(name)?;
        Ok(match self.mode {
            Mode::Ascii | Mode::Auto => glyph.ascii,
            Mode::Unicode => glyph.unicode,
            Mode::Nerd | Mode::Emoji => self.icon_for(&glyph, false).unwrap_or(glyph.unicode),
        })
    }

    pub(super) fn icon(self, name: &str, bold: bool) -> mlua::Result<Option<&'static str>> {
        Ok(self.icon_for(&Glyph::lookup(name)?, bold))
    }

    fn icon_for(self, glyph: &Glyph, bold: bool) -> Option<&'static str> {
        match self.mode {
            Mode::Nerd if glyph.nerd != glyph.unicode => {
                if let Some(coverage) = self.coverage {
                    let available = if bold {
                        coverage.bold
                    } else {
                        coverage.regular
                    };
                    if !glyph.nerd.chars().all(|point| available.contains(point)) {
                        return None;
                    }
                }
                Some(glyph.nerd)
            }
            Mode::Emoji => glyph.emoji,
            _ => None,
        }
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
    let owner = state.clone();
    api.set(
        "icon",
        lua.create_function(
            move |_, (name, mode, bold): (String, Option<String>, Option<bool>)| {
                let mode = Mode::parse(mode.as_deref())?;
                let state = owner.lock().expect("Lua session state");
                state
                    .terminal
                    .select(mode, state.glyph_support_for_read())
                    .icon(&name, bold.unwrap_or(false))
            },
        )?,
    )?;
    let package: Table = lua.globals().get("package")?;
    let loaded: Table = package.get("loaded")?;
    loaded.set("blush.symbols", api)
}
