//! Loads Lua scripts and attaches their Rust state to a Brush session.

mod api;
use std::{
    fs,
    io::ErrorKind,
    path::Path,
    sync::{Arc, Mutex, Weak},
};

use anyhow::{Context as _, Result};
use brush_core::history::HistoryWriteMode;
use brush_interactive::{
    InputCapabilities,
    session::{DisplaySettings, InputRoundSnapshot, InputRoundVariables, SessionExtensions},
};
use mlua::{Lua, Table, Value};

use crate::{
    ShellRef,
    cli::Args,
    config::{Config, default_paths},
};

pub struct LuaRuntime {
    state: Arc<Mutex<State>>,
    lua: Option<Lua>,
}

#[derive(Default)]
struct State {
    settings: Config,
    active_settings: Option<Config>,
    // The session owns the VM. API functions hold a weak session handle to avoid a cycle.
    live: Option<Weak<LiveSession>>,
}

impl State {
    fn settings_for_read(&mut self) -> &mut Config {
        self.active_settings.as_mut().unwrap_or(&mut self.settings)
    }
}

fn round_snapshot(state: &Mutex<State>) -> Option<Arc<InputRoundSnapshot>> {
    let live = state.lock().unwrap().live.as_ref()?.upgrade()?;
    live.extensions.round_snapshot()
}

pub(crate) struct LiveSession {
    pub(crate) extensions: SessionExtensions,
    _lua: Lua,
    state: Arc<Mutex<State>>,
    input_capabilities: InputCapabilities,
}

impl LiveSession {
    fn prepare_round(&self) {
        let mut state = self.state.lock().unwrap();
        state.active_settings = Some(state.settings.clone());
    }

    fn set_highlighting(&self, enabled: bool) -> mlua::Result<()> {
        if !(self.input_capabilities.live_display && self.input_capabilities.highlight_styles) {
            return Err(mlua::Error::runtime(
                "live syntax highlighting requires Reedline with color enabled",
            ));
        }
        let mut display = DisplaySettings::default();
        display.syntax_highlighting = Some(enabled);
        self.extensions.set_next_input_display(display);
        Ok(())
    }

    fn set_history_write_mode(&self, mode: HistoryWriteMode) -> mlua::Result<()> {
        self.extensions.set_next_history_write_mode(mode);
        Ok(())
    }
}

impl LuaRuntime {
    fn defaults(args: &Args) -> Self {
        let mut state = State::default();
        state.settings.resolve_defaults(args);
        Self {
            state: Arc::new(Mutex::new(state)),
            lua: None,
        }
    }

    pub fn load(args: &Args, shell: &ShellRef) -> Result<Self> {
        if args.no_config {
            return Ok(Self::defaults(args));
        }
        if let Some(path) = &args.config {
            let source = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
            return Self::evaluate(path, &source, args, Some(shell));
        }
        // Commands invoked by tools such as ssh must keep their streams to themselves.
        if !args.reads_terminal() {
            return Ok(Self::defaults(args));
        }
        for path in default_paths() {
            match fs::read(&path) {
                Ok(source) => match Self::evaluate(&path, &source, args, Some(shell)) {
                    Ok(config) => return Ok(config),
                    Err(error) => {
                        eprintln!("blush: {error:#}");
                        break;
                    }
                },
                // A broken symlink is an existing config worth reporting.
                Err(error)
                    if error.kind() == ErrorKind::NotFound
                        && fs::symlink_metadata(&path).is_err() => {}
                Err(error) => {
                    eprintln!("blush: reading {}: {error}", path.display());
                    break;
                }
            }
        }
        Ok(Self::defaults(args))
    }

    pub fn settings(&self) -> Config {
        self.state
            .lock()
            .expect("Lua session state")
            .settings
            .clone()
    }

    fn evaluate(path: &Path, source: &[u8], args: &Args, shell: Option<&ShellRef>) -> Result<Self> {
        let mut runtime = Self::defaults(args);
        let lua = Lua::new();
        api::install(&lua, &runtime.state, shell)?;

        // Resolve local Lua modules relative to the configuration, regardless of cwd.
        let absolute_path = std::path::absolute(path)?;
        if let Some(directory) = absolute_path.parent() {
            let package: Table = lua.globals().get("package")?;
            let existing: String = package.get("path")?;
            let directory = directory.display();
            package.set(
                "path",
                format!("{directory}/lua/?.lua;{directory}/lua/?/init.lua;{directory}/?.lua;{directory}/?/init.lua;{existing}"),
            )?;
        }

        let value: Value = lua
            .load(source)
            .set_name(format!("@{}", path.display()))
            .eval()
            .with_context(|| format!("evaluating {}", path.display()))?;
        anyhow::ensure!(
            value.is_nil(),
            "{}: startup script must finish without returning a value. Use require(\"blush\") to set options directly",
            path.display()
        );
        runtime
            .state
            .lock()
            .expect("Lua session state")
            .settings
            .resolve_defaults(args);
        runtime.lua = Some(lua);
        Ok(runtime)
    }

    pub fn attach(
        self,
        shell: &ShellRef,
        input_capabilities: InputCapabilities,
    ) -> mlua::Result<Arc<LiveSession>> {
        let lua = match self.lua {
            Some(lua) => lua,
            None => {
                let lua = Lua::new();
                api::install(&lua, &self.state, Some(shell))?;
                lua
            }
        };
        let live = Arc::new(LiveSession {
            // Lua reads shell variables and runs background probes with the round's environment.
            extensions: SessionExtensions::with_input_round_snapshots(InputRoundVariables::Scalars),
            _lua: lua,
            state: self.state.clone(),
            input_capabilities,
        });
        let weak = Arc::downgrade(&live);
        live.extensions
            .set_input_round_handler(Some(Arc::new(move |_| {
                if let Some(live) = weak.upgrade() {
                    live.prepare_round();
                }
            })));
        let mut state = self.state.lock().expect("Lua session state");
        state.live = Some(Arc::downgrade(&live));
        Ok(live)
    }
}

#[cfg(test)]
mod tests {
    use brush_interactive::HistoryNavigationDedup;

    use super::*;

    #[test]
    fn maps_lua_settings_to_brush_options() -> Result<()> {
        let args = Args::parse(&[])?;
        let runtime = LuaRuntime::evaluate(
            Path::new("blush.lua"),
            br#"
                local b = require("blush")
                assert(b.ui.syntax_highlighting_enabled() == true)
                assert(b.ui.syntax_highlighting == nil and b.shell.zsh_hooks == nil)
                assert(b.ui.italics == nil)
                assert(b.shell.windows.virtual_root_prompt == nil)
                b.ui.enable_syntax_highlighting(false)
                assert(b.ui.syntax_highlighting_enabled() == false)
                assert(not pcall(b.ui.syntax_highlighting_enabled, true))
                assert(not pcall(b.ui.enable_syntax_highlighting, nil))
                assert(not pcall(b.ui.enable_syntax_highlighting, true, false))
                assert(b.ui.syntax_highlighting_enabled() == false)
                b.ui.enable_history_suggestion_navigation()
                assert(b.ui.history_suggestion_navigation_enabled())
                b.ui.history_navigation_dedup("adjacent")
                assert(b.ui.history_navigation_dedup() == "adjacent")
                b.ui.history_navigation_dedup("prefix_adjacent")
                assert(b.ui.history_navigation_dedup() == "prefix_adjacent")
                b.history.enable_immediate_append()
                assert(b.history.immediate_append_enabled())
                b.history.enable_sharing()
                assert(b.history.sharing_enabled())
                assert(b.history.write_mode() == "locked_atomic_replace")
                b.history.write_mode("unlocked_in_place")
                assert(b.history.write_mode() == "unlocked_in_place")
                b.shell.enable_precmd_preexec_hooks()
                assert(b.shell.precmd_preexec_hooks_enabled())
                b.terminal.enable_shell_integration()
                assert(b.terminal.shell_integration_enabled())
                assert(b.shell.windows.forward_slashes == nil)
                local separator = b.shell.windows.path_display_separator
                assert(separator() == "/")
                separator("\\")
                assert(separator() == "\\")
                local ok, err = pcall(separator, "\\\\")
                assert(not ok and tostring(err):find("expects a single forward slash or backslash", 1, true))
                assert(not pcall(separator, { ["/"] = true }))
                assert(not pcall(separator, nil))
                assert(separator() == "\\")
                separator("/")
                assert(separator() == "/")
                separator("\\")
                b.shell.windows.enable_virtual_drive_root()
                assert(b.shell.windows.virtual_drive_root_enabled())
            "#,
            &args,
            None,
        )?;
        let config = runtime.settings();
        let ui = config.ui_options(&args);
        assert!(ui.disable_highlighting);
        assert!(ui.history_suggestion_navigation);
        assert_eq!(ui.history_navigation_dedup, HistoryNavigationDedup::Bash);
        assert!(ui.history_append_immediately);
        assert!(ui.history_share);
        assert_eq!(ui.history_write_mode, HistoryWriteMode::Bash);
        assert!(ui.zsh_style_hooks);
        assert!(ui.terminal_shell_integration);

        let args = Args::parse(&["--enable-highlighting".into()])?;
        assert!(!config.ui_options(&args).disable_highlighting);

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let mut shell = crate::build_shell("blush".into(), &args).await?;
                config.apply_windows(&mut shell, &args);
                let options = shell.options();
                assert!(!options.windows_forward_slashes);
                assert_eq!(options.windows_virtual_root, cfg!(windows));
                Config::default().apply_windows(&mut shell, &args);
                assert_eq!(shell.options().windows_forward_slashes, cfg!(windows));
                Ok(())
            })
    }

    #[test]
    fn empty_scripts_keep_defaults_and_invalid_settings_fail() -> Result<()> {
        let args = Args::parse(&[])?;
        let path = Path::new("blush.lua");
        let config = LuaRuntime::evaluate(path, b"", &args, None)?;
        let ui = config.settings().ui_options(&args);
        assert!(!ui.disable_highlighting);
        assert_eq!(ui.history_navigation_dedup, HistoryNavigationDedup::Unique);
        assert_eq!(ui.history_write_mode, HistoryWriteMode::Portable);

        assert!(LuaRuntime::evaluate(path, b"return {}", &args, None).is_err());
        for source in [
            r#"require("blush").history.write_mode("typo")"#,
            r#"require("blush").history.write_mode("portable")"#,
            r#"require("blush").history.write_mode("bash")"#,
            r#"require("blush").ui.history_navigation_dedup("bash")"#,
        ] {
            assert!(LuaRuntime::evaluate(path, source.as_bytes(), &args, None).is_err());
        }
        Ok(())
    }

    #[test]
    fn live_options_are_staged_and_startup_options_reject_writes() -> Result<()> {
        let args = Args::parse(&[])?;
        let runtime = LuaRuntime::evaluate(Path::new("blush.lua"), b"", &args, None)?;
        let lua = runtime.lua.as_ref().expect("script VM").clone();
        let shell = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(crate::build_shell("blush".into(), &args))?;
        let shell = Arc::new(tokio::sync::Mutex::new(shell));
        let mut capabilities = InputCapabilities::default();
        capabilities.live_display = true;
        capabilities.highlight_styles = true;
        let live = runtime.attach(&shell, capabilities)?;

        lua.load(
            r#"
            local b = require("blush")
            b.history.write_mode("unlocked_in_place")
            assert(b.history.write_mode() == "unlocked_in_place")
            b.ui.enable_syntax_highlighting(false)
            assert(b.ui.syntax_highlighting_enabled() == false)
            b.ui.enable_syntax_highlighting()
            assert(b.ui.syntax_highlighting_enabled() == true)
            local hooks_enabled = b.shell.precmd_preexec_hooks_enabled()
            local ok, err = pcall(b.shell.enable_precmd_preexec_hooks)
            assert(not ok and tostring(err):find("startup option"))
            assert(b.shell.precmd_preexec_hooks_enabled() == hooks_enabled)
        "#,
        )
        .exec()?;
        assert_eq!(
            shell.try_lock()?.history_write_mode(),
            HistoryWriteMode::Portable
        );

        drop(live);
        assert!(
            lua.load(r#"require("blush").history.write_mode("locked_atomic_replace")"#)
                .exec()
                .is_err()
        );
        assert_eq!(
            shell.try_lock()?.history_write_mode(),
            HistoryWriteMode::Portable
        );
        Ok(())
    }
}
