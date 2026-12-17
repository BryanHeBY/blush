//! Selects terminal glyphs once per session and exposes the shared catalog to Lua.

use std::{
    env,
    sync::{Arc, Mutex},
};

use mlua::{Lua, Table};

#[derive(Clone, Copy, Default)]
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

    const fn name(self) -> &'static str {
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
    mode: Mode,
    source: &'static str,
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

pub(super) struct Capabilities {
    terminal: Option<String>,
    auto: Mode,
    source: &'static str,
}

impl Default for Capabilities {
    fn default() -> Self {
        Self {
            terminal: None,
            auto: Mode::Ascii,
            source: "fallback",
        }
    }
}

impl Capabilities {
    pub(super) fn capture(tty: bool) -> Self {
        Self::detect(tty, |name| env::var(name).ok())
    }

    fn detect(tty: bool, read: impl Fn(&str) -> Option<String>) -> Self {
        let var = |key| read(key).filter(|value| !value.is_empty());
        let term = var("TERM");
        let program = var("TERM_PROGRAM");
        // TERM_PROGRAM can survive a reconnect or be inherited from the outer pane.
        let layered = ["TMUX", "STY", "SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
            .iter()
            .any(|name| var(name).is_some())
            || term
                .as_deref()
                .is_some_and(|name| matches!(name.split('-').next(), Some("tmux" | "screen")));
        let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
            .iter()
            .find_map(|name| var(name));
        let utf8 = locale.is_some_and(|locale| {
            let locale = locale.to_ascii_lowercase();
            locale.contains("utf-8") || locale.contains("utf8")
        });
        let wezterm = program
            .as_deref()
            .is_some_and(|p| p.eq_ignore_ascii_case("wezterm"))
            || term.as_deref() == Some("wezterm");
        // WezTerm ships with a Nerd Font fallback. Treat that as a documented
        // default for direct sessions, since a profile can override the fonts.
        let (auto, source) = match (tty, term.as_deref(), layered, wezterm, utf8) {
            (false, ..) => (Mode::Ascii, "no_terminal"),
            (_, Some("dumb"), ..) => (Mode::Ascii, "dumb_terminal"),
            (_, _, false, true, _) => (Mode::Nerd, "terminal_default"),
            (_, _, _, _, true) => (Mode::Unicode, "locale"),
            _ => (Mode::Ascii, "fallback"),
        };
        Self {
            terminal: if layered { term } else { program.or(term) },
            auto,
            source,
        }
    }

    pub(super) fn select(&self, mode: Mode) -> Selection {
        match mode {
            Mode::Auto => Selection {
                mode: self.auto,
                source: self.source,
            },
            mode => Selection {
                mode,
                source: "explicit",
            },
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
            owner.lock().unwrap().symbols.select(mode).get(&name)
        })?,
    )?;
    let owner = state.clone();
    api.set(
        "capabilities",
        lua.create_function(move |lua, mode: Option<String>| {
            let mode = Mode::parse(mode.as_deref())?;
            let state = owner.lock().unwrap();
            let selected = state.symbols.select(mode);
            let capabilities = lua.create_table()?;
            capabilities.set("mode", selected.mode.name())?;
            capabilities.set("source", selected.source)?;
            capabilities.set("terminal", state.symbols.terminal.as_deref())?;
            Ok(capabilities)
        })?,
    )?;
    let package: Table = lua.globals().get("package")?;
    let loaded: Table = package.get("loaded")?;
    loaded.set("blush.symbols", api)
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
        let auto = |env: &[(&str, &str)]| detect(true, env).select(Mode::Auto);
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
            detect(false, &desktop).select(Mode::Auto).get("prompt")?,
            ">"
        );
        assert_eq!(
            auto(&[("LANG", "UTF-8"), ("LC_ALL", "C")]).get("prompt")?,
            ">"
        );
        let conservative = detect(true, &[]);
        assert_eq!(conservative.select(Mode::Nerd).get("git.branch")?, "");
        assert_eq!(conservative.select(Mode::Emoji).get("folder")?, "📁");
        Ok(())
    }
}
