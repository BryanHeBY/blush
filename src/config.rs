//! Lua configuration values and their translation to Brush options.

use std::path::{Path, PathBuf};

use brush_core::history::HistoryWriteMode;
use brush_interactive::{HistoryNavigationDedup, UIOptions};
use etcetera::BaseStrategy as _;
use serde::{Deserialize, Serialize};

use crate::cli::{Args, has_terminal};

#[derive(Clone, Default)]
pub struct Config {
    pub ui: Ui,
    pub history: History,
    pub experimental: Experimental,
    pub windows: Windows,
}

#[derive(Clone)]
pub struct Ui {
    pub syntax_highlighting: bool,
    pub history_suggestion_navigation: bool,
    pub history_navigation_dedup: Dedup,
}

impl Default for Ui {
    fn default() -> Self {
        Self {
            syntax_highlighting: true,
            history_suggestion_navigation: false,
            history_navigation_dedup: Dedup::default(),
        }
    }
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Dedup {
    #[default]
    Unique,
    Adjacent,
    PrefixAdjacent,
}

impl From<Dedup> for HistoryNavigationDedup {
    fn from(value: Dedup) -> Self {
        match value {
            Dedup::Unique => Self::Unique,
            Dedup::Adjacent => Self::Adjacent,
            Dedup::PrefixAdjacent => Self::Bash,
        }
    }
}

#[derive(Clone, Default)]
pub struct History {
    pub append_immediately: bool,
    pub share: Option<bool>,
    pub write_mode: WriteMode,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteMode {
    #[default]
    LockedAtomicReplace,
    UnlockedInPlace,
}

impl From<WriteMode> for HistoryWriteMode {
    fn from(value: WriteMode) -> Self {
        match value {
            WriteMode::LockedAtomicReplace => Self::Portable,
            WriteMode::UnlockedInPlace => Self::Bash,
        }
    }
}

#[derive(Clone, Default)]
pub struct Experimental {
    pub zsh_hooks: bool,
    pub terminal_shell_integration: bool,
}

#[derive(Clone, Default)]
pub struct Windows {
    pub path_display_separator: PathDisplaySeparator,
    pub virtual_drive_root: Option<bool>,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(try_from = "String")]
pub enum PathDisplaySeparator {
    #[default]
    #[serde(rename = "/")]
    ForwardSlash,
    #[serde(rename = "\\")]
    Backslash,
}

impl TryFrom<String> for PathDisplaySeparator {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "/" => Ok(Self::ForwardSlash),
            "\\" => Ok(Self::Backslash),
            _ => Err("path_display_separator expects a single forward slash or backslash"),
        }
    }
}

impl Config {
    pub fn resolve_defaults(&mut self, args: &Args) {
        self.history.share.get_or_insert_with(|| {
            has_terminal() && args.is_interactive() && !args.sh_mode && !args.posix
        });
        self.windows
            .virtual_drive_root
            .get_or_insert(!args.sh_mode && !args.posix);
    }

    pub fn ui_options(&self, args: &Args) -> UIOptions {
        UIOptions::builder()
            .disable_bracketed_paste(args.disable_bracketed_paste)
            .disable_color(args.disable_color)
            .fill_submitted_input_background(!args.workspace)
            .disable_highlighting(!args.enable_highlighting && !self.ui.syntax_highlighting)
            .history_suggestion_navigation(self.ui.history_suggestion_navigation)
            .history_navigation_dedup(self.ui.history_navigation_dedup.into())
            .history_append_immediately(self.history.append_immediately)
            // Brush shares history by default only for interactive Bash-mode terminal sessions.
            .history_share(self.history.share.unwrap_or_else(|| {
                has_terminal() && args.is_interactive() && !args.sh_mode && !args.posix
            }))
            .history_write_mode(self.history.write_mode.into())
            .terminal_shell_integration(
                args.enable_terminal_integration || self.experimental.terminal_shell_integration,
            )
            .zsh_style_hooks(args.enable_zsh_hooks || self.experimental.zsh_hooks)
            .build()
    }

    pub fn apply_windows(&self, shell: &mut crate::Shell, args: &Args) {
        let options = shell.options_mut();
        options.windows_forward_slashes = cfg!(windows)
            && matches!(
                self.windows.path_display_separator,
                PathDisplaySeparator::ForwardSlash
            );
        options.windows_virtual_root = cfg!(windows)
            && self
                .windows
                .virtual_drive_root
                .unwrap_or(!args.sh_mode && !args.posix);
    }
}

pub fn default_paths() -> Vec<PathBuf> {
    let Ok(strategy) = etcetera::choose_base_strategy() else {
        return Vec::new();
    };
    let path_in = |directory: &Path| directory.join("blush").join("blush.lua");
    let home = strategy.home_dir().join(".blush").join("blush.lua");
    let system = path_in(&strategy.config_dir());
    #[cfg(not(windows))]
    let paths = vec![home, system];
    #[cfg(windows)]
    let paths = {
        // Keep Brush's XDG-style lookup ahead of AppData on Windows.
        let preferred = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| strategy.home_dir().join(".config"));
        let preferred = path_in(&preferred);
        if preferred == system {
            vec![home, preferred]
        } else {
            vec![home, preferred, system]
        }
    };
    paths
}
