//! Captures terminal capabilities and resolves the glyph policy used by Lua and prompts.

#[cfg(target_os = "linux")]
mod foot;

use std::{
    env,
    sync::{Arc, Mutex},
};

use mlua::{Lua, LuaSerdeExt as _, Table, Value};
use serde::Deserialize;

use crate::cli::Backend;

use super::{
    State,
    symbols::{FontCoverage, Mode, Selection},
};

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct GlyphOverrides {
    nerd_font: Option<bool>,
    emoji: Option<bool>,
}

#[derive(Clone, Copy)]
enum GlyphSupport {
    Configured(bool),
    TerminalDefault,
    #[cfg(target_os = "linux")]
    FontConfig(FontCoverage),
    Unknown,
}

impl GlyphSupport {
    fn to_lua(self, lua: &Lua) -> mlua::Result<Table> {
        let (support, source) = match self {
            Self::Configured(true) => ("supported", "configured"),
            Self::Configured(false) => ("unsupported", "configured"),
            Self::TerminalDefault => ("likely", "terminal_default"),
            #[cfg(target_os = "linux")]
            Self::FontConfig(_) => ("likely", "fontconfig"),
            Self::Unknown => ("unknown", "unknown"),
        };
        lua.create_table_from([("support", support), ("source", source)])
    }
}

#[derive(Default)]
pub(super) struct Capabilities {
    term: Option<String>,
    program: Option<String>,
    locale: Option<String>,
    tty: bool,
    utf8: bool,
    layered: bool,
    nerd_font_hint: bool,
    frontend: Option<&'static str>,
    #[cfg(target_os = "linux")]
    foot: Option<foot::FontProbe>,
}

impl Capabilities {
    pub(super) fn capture(tty: bool) -> Self {
        let detected = Self::detect(tty, |name| env::var(name).ok());
        #[cfg(target_os = "linux")]
        if detected.tty
            && !detected.layered
            && !matches!(
                detected.term.as_deref(),
                Some("dumb" | "xterm-kitty" | "xterm-ghostty" | "wezterm")
            )
        {
            let mut detected = detected;
            let invocation = foot::Invocation::from_ancestors()
                .or_else(|| (detected.frontend == Some("foot")).then(foot::Invocation::default));
            if let Some(invocation) = invocation {
                detected.frontend = Some("foot");
                detected.nerd_font_hint = false;
                detected.foot = foot::FontProbe::start(invocation);
            }
            return detected;
        }
        detected
    }

    fn detect(tty: bool, read: impl Fn(&str) -> Option<String>) -> Self {
        let var = |key| read(key).filter(|value| !value.is_empty());
        let term = var("TERM");
        let program = var("TERM_PROGRAM");
        // A frontend's name may be inherited by shells behind SSH or a multiplexer.
        let layered = ["TMUX", "STY", "SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
            .iter()
            .any(|name| var(name).is_some())
            || term
                .as_deref()
                .is_some_and(|name| matches!(name.split('-').next(), Some("tmux" | "screen")));
        let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
            .iter()
            .find_map(|name| var(name));
        let utf8 = locale.as_ref().is_some_and(|locale| {
            let locale = locale.to_ascii_lowercase();
            locale.contains("utf-8") || locale.contains("utf8")
        });
        let named = |name| {
            program
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case(name))
        };
        let frontend = match term.as_deref() {
            Some("foot" | "foot-direct") => Some("foot"),
            Some("xterm-kitty") => Some("kitty"),
            Some("xterm-ghostty") => Some("ghostty"),
            Some("wezterm") => Some("wezterm"),
            _ if named("foot") => Some("foot"),
            _ if named("kitty") => Some("kitty"),
            _ if named("ghostty") => Some("ghostty"),
            _ if named("wezterm") => Some("wezterm"),
            _ if program.is_some() => None,
            _ if var("GHOSTTY_RESOURCES_DIR").is_some() => Some("ghostty"),
            _ if var("KITTY_WINDOW_ID").is_some() => Some("kitty"),
            _ => None,
        };
        let bundled = match frontend {
            Some("wezterm" | "ghostty") => true,
            Some("kitty") if named("kitty") => var("TERM_PROGRAM_VERSION").is_none_or(|version| {
                let mut numbers = version.split('.');
                let major = numbers.next().and_then(|part| part.parse::<u32>().ok());
                let minor = numbers.next().and_then(|part| part.parse::<u32>().ok());
                !matches!((major, minor), (Some(0), Some(0..=35)))
            }),
            Some("kitty") => true,
            _ => false,
        };
        // A terminal's default font fallback is only a hint about its current profile.
        let nerd_font_hint = tty && !layered && term.as_deref() != Some("dumb") && bundled;
        Self {
            term,
            program,
            locale,
            tty,
            utf8,
            layered,
            nerd_font_hint,
            frontend,
            #[cfg(target_os = "linux")]
            foot: None,
        }
    }

    fn name(&self) -> Option<&str> {
        if self.layered {
            self.term.as_deref()
        } else if self.frontend == Some("foot") {
            self.frontend
        } else {
            self.program
                .as_deref()
                .or(self.frontend)
                .or(self.term.as_deref())
        }
    }

    fn nerd_font(&self, overrides: GlyphOverrides) -> GlyphSupport {
        #[cfg(target_os = "linux")]
        if overrides.nerd_font.is_none()
            && let Some(coverage) = self.foot.as_ref().and_then(foot::FontProbe::coverage)
            && coverage.has_icons()
        {
            return GlyphSupport::FontConfig(coverage);
        }
        match overrides.nerd_font {
            Some(supported) => GlyphSupport::Configured(supported),
            None if self.nerd_font_hint => GlyphSupport::TerminalDefault,
            None => GlyphSupport::Unknown,
        }
    }

    pub(super) fn select(&self, mode: Mode, overrides: GlyphOverrides) -> Selection {
        self.select_with_support(mode, self.nerd_font(overrides))
    }

    fn select_with_support(&self, mode: Mode, support: GlyphSupport) -> Selection {
        let (mode, source) = match (mode, self.tty, self.term.as_deref(), support) {
            (mode, ..) if mode != Mode::Auto => (mode, "explicit"),
            (_, false, ..) => (Mode::Ascii, "no_terminal"),
            (_, _, Some("dumb"), _) => (Mode::Ascii, "dumb_terminal"),
            (_, _, _, GlyphSupport::Configured(true)) => (Mode::Nerd, "configured"),
            (_, _, _, GlyphSupport::TerminalDefault) => (Mode::Nerd, "terminal_default"),
            #[cfg(target_os = "linux")]
            (_, _, _, GlyphSupport::FontConfig(_)) => (Mode::Nerd, "fontconfig"),
            _ if self.utf8 => (Mode::Unicode, "locale"),
            _ => (Mode::Ascii, "fallback"),
        };
        let coverage = match (source, support) {
            ("terminal_default", _) => Some(FontCoverage::bundled()),
            #[cfg(target_os = "linux")]
            ("fontconfig", GlyphSupport::FontConfig(coverage)) => Some(coverage),
            _ => None,
        };
        Selection {
            mode,
            source,
            coverage,
        }
    }

    fn to_lua(&self, lua: &Lua, mode: Mode, overrides: GlyphOverrides) -> mlua::Result<Table> {
        let table = lua.create_table()?;
        table.set("name", self.name())?;
        table.set("term", self.term.as_deref())?;
        table.set("program", self.program.as_deref())?;
        table.set("locale", self.locale.as_deref())?;
        table.set("tty", self.tty)?;
        table.set("utf8", self.utf8)?;
        table.set("layered", self.layered)?;

        let support = self.nerd_font(overrides);
        let selected = self.select_with_support(mode, support);
        table.set(
            "symbols",
            lua.create_table_from([("mode", selected.mode.name()), ("source", selected.source)])?,
        )?;
        let glyphs = lua.create_table()?;
        glyphs.set("nerd_font", support.to_lua(lua)?)?;
        let emoji = overrides
            .emoji
            .map_or(GlyphSupport::Unknown, GlyphSupport::Configured);
        glyphs.set("emoji", emoji.to_lua(lua)?)?;
        table.set("glyphs", glyphs)?;
        Ok(table)
    }
}

pub(super) fn capabilities(lua: &Lua, state: &Mutex<State>, mode: Mode) -> mlua::Result<Table> {
    #[cfg(target_os = "linux")]
    let refresh = super::query::RefreshTarget::current(state);
    let (table, backend, color, workspace) = {
        let state = state.lock().expect("Lua session state");
        #[cfg(target_os = "linux")]
        if let (Some(foot), Some(refresh)) = (&state.terminal.foot, refresh) {
            foot.refresh_when_ready(refresh);
        }
        (
            state
                .terminal
                .to_lua(lua, mode, state.glyph_support_for_read())?,
            state.backend,
            state.color,
            state.workspace,
        )
    };
    table.set(
        "backend",
        match backend {
            Backend::Reedline => "reedline",
            Backend::Vt => "vt",
            Backend::Basic => "basic",
            Backend::Minimal => "minimal",
        },
    )?;
    table.set("color", color)?;
    table.set("workspace", workspace)?;
    if let Some((width, height)) = terminal_size::terminal_size() {
        table.set("columns", width.0)?;
        table.set("rows", height.0)?;
    }
    Ok(table)
}

pub(super) fn install(lua: &Lua, table: &Table, state: &Arc<Mutex<State>>) -> mlua::Result<()> {
    let owner = Arc::clone(state);
    table.set(
        "capabilities",
        lua.create_function(move |lua, mode: Option<String>| {
            capabilities(lua, &owner, Mode::parse(mode.as_deref())?)
        })?,
    )?;
    let owner = Arc::clone(state);
    table.set(
        "set_glyph_support",
        lua.create_function(move |lua, overrides: Table| {
            let glyph_support = lua.from_value(Value::Table(overrides))?;
            owner.lock().expect("Lua session state").glyph_support = glyph_support;
            Ok(())
        })?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detect(tty: bool, env: &[(&str, &str)]) -> Capabilities {
        Capabilities::detect(tty, |key| {
            env.iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| (*value).into())
        })
    }

    #[test]
    fn auto_uses_terminal_defaults_only_in_direct_sessions() -> mlua::Result<()> {
        let desktop = [("TERM_PROGRAM", "WezTerm"), ("LANG", "en_US.UTF-8")];
        let auto =
            |env: &[(&str, &str)]| detect(true, env).select(Mode::Auto, GlyphOverrides::default());
        assert_eq!(auto(&desktop).get("git.branch")?, "");
        for layer in [
            ("TMUX", "active"),
            ("SSH_CONNECTION", "remote"),
            ("TERM", "screen-256color"),
        ] {
            let nested = [desktop[0], desktop[1], layer];
            assert_eq!(auto(&nested).get("git.branch")?, "");
            assert_eq!(auto(&nested).get("git.ahead")?, "↑");
        }
        assert_eq!(
            auto(&[desktop[0], ("TERM", "dumb")]).get("git.ahead")?,
            "ahead:"
        );
        assert_eq!(
            detect(false, &desktop)
                .select(Mode::Auto, GlyphOverrides::default())
                .get("prompt")?,
            ">"
        );
        assert_eq!(
            auto(&[("LANG", "UTF-8"), ("LC_ALL", "C")]).get("prompt")?,
            ">"
        );
        let conservative = detect(true, &[]);
        assert_eq!(
            conservative
                .select(Mode::Nerd, GlyphOverrides::default())
                .get("git.branch")?,
            ""
        );
        assert_eq!(
            conservative
                .select(Mode::Emoji, GlyphOverrides::default())
                .get("folder")?,
            "📁"
        );
        Ok(())
    }

    #[test]
    fn kitty_and_ghostty_use_bundled_icons_with_individual_fallbacks() -> mlua::Result<()> {
        for (variable, value) in [
            ("TERM", "xterm-kitty"),
            ("KITTY_WINDOW_ID", "1"),
            ("TERM", "xterm-ghostty"),
            ("GHOSTTY_RESOURCES_DIR", "/example/ghostty"),
        ] {
            let select =
                |env: &[(&str, &str)]| detect(true, env).select(Mode::Auto, Default::default());
            let direct = select(&[(variable, value)]);
            assert_eq!(direct.get("git.branch")?, "\u{e0a0}");
            assert_eq!(direct.icon("folder", true)?, Some("\u{f07b}"));
            assert_eq!(direct.icon("drive.network", true)?, None);
            assert_eq!(direct.get("drive.network")?, "net");
            assert_eq!(
                select(&[(variable, value), ("TMUX", "active")]).get("git.branch")?,
                ""
            );
        }
        let old = detect(
            true,
            &[
                ("TERM_PROGRAM", "kitty"),
                ("TERM_PROGRAM_VERSION", "0.35.2"),
            ],
        );
        assert_eq!(
            old.select(Mode::Auto, Default::default())
                .get("git.branch")?,
            ""
        );
        let modern = detect(
            true,
            &[
                ("TERM_PROGRAM", "kitty"),
                ("TERM_PROGRAM_VERSION", "0.36.0"),
            ],
        );
        assert_eq!(
            modern
                .select(Mode::Auto, Default::default())
                .get("git.branch")?,
            "\u{e0a0}"
        );
        Ok(())
    }
}
