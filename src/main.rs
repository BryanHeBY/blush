//! Blush entry point. Starts the Brush interpreter, selects an input backend,
//! and attaches Lua session providers after loading the shell's startup files.

mod cli;
mod config;
mod lua;
#[cfg(target_os = "linux")]
mod pty;
#[cfg(target_os = "linux")]
mod tasks;
#[cfg(target_os = "linux")]
mod workspace;

use std::{env, ffi::OsStr, path::Path, process::ExitCode, sync::Arc};

use anyhow::{Context as _, Result};
use brush_builtins::{BuiltinSet, ShellBuilderExt as _};
use brush_core::{ProfileLoadBehavior, RcLoadBehavior};
use brush_interactive::{InputBackend, InteractiveOptions, InteractiveShell};
use tokio::sync::Mutex;

use crate::{
    cli::{Args, Backend},
    lua::LuaRuntime,
};

#[cfg(target_os = "linux")]
type Launcher = workspace::Launcher;
#[cfg(not(target_os = "linux"))]
type Launcher = brush_core::extensions::DefaultProcessLauncher;
type Extensions = brush_core::extensions::ShellExtensionsImpl<
    brush_core::extensions::DefaultErrorFormatter,
    Launcher,
>;
type Shell = brush_core::Shell<Extensions>;
type ShellRef = brush_interactive::ShellRef<Extensions>;

const DEFAULT_PRIMARY_PROMPT: &str = r"[\u@\h \W]\$ ";
const COLORED_PRIMARY_PROMPT: &str = concat!(
    r"\[\e[90m\][\[\e[0m\]",
    r"\[\e[1;32m\]\u@\h\[\e[0m\] ",
    r"\[\e[1;34m\]\W\[\e[0m\]",
    r"\[\e[90m\]]\[\e[0m\]",
    r"\[\e[1;95m\]\$\[\e[0m\] ",
);

fn main() -> ExitCode {
    let mut argv = std::env::args_os();
    let name = argv.next().unwrap_or_else(|| "blush".into());
    let argv = argv.collect::<Vec<_>>();
    #[cfg(target_os = "linux")]
    if tasks::recognizes(argv.first()) {
        return match tasks::run(&argv) {
            Ok(status) => ExitCode::from(status),
            Err(error) => {
                eprintln!("blush: {error:#}");
                ExitCode::FAILURE
            }
        };
    }
    #[cfg(target_os = "linux")]
    if argv == [workspace::SUPERVISOR_ARG] {
        return match workspace::run_supervisor() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("blush terminal supervisor: {error}");
                ExitCode::FAILURE
            }
        };
    }
    let name = name
        .into_string()
        .unwrap_or_else(|name| name.to_string_lossy().into_owned());
    let Ok(argv) = argv
        .into_iter()
        .map(|arg| arg.into_string())
        .collect::<std::result::Result<Vec<_>, _>>()
    else {
        eprintln!("blush: shell arguments must be valid UTF-8");
        return ExitCode::from(2);
    };
    let args = match Args::parse(&argv) {
        Ok(args) => args,
        Err(error) => {
            use winnow_args::help::Style;
            if let Some(help) = error.render_help_styled("blush", Style::auto()) {
                println!("{}", help.trim_end());
                return ExitCode::SUCCESS;
            }
            eprintln!("{}", error.render(Style::auto_stderr()));
            return ExitCode::from(2);
        }
    };
    if args.version {
        println!("blush {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if args.command && args.operands.is_empty() {
        eprintln!("blush: -c requires a command");
        return ExitCode::from(2);
    }

    match start(name, args) {
        Ok(status) => ExitCode::from(status),
        Err(error) => {
            eprintln!("blush: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn start(name: String, args: Args) -> Result<u8> {
    #[cfg(unix)]
    {
        brush_core::sys::signal::initialize_sigquit()?;
        if args.is_interactive() {
            brush_core::sys::signal::initialize_interactive_sigterm()?;
        }
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("creating the shell runtime")?
        .block_on(run(name, args))
}

async fn run(name: String, args: Args) -> Result<u8> {
    if args.workspace {
        anyhow::ensure!(cfg!(target_os = "linux"), "--workspace requires Linux");
        anyhow::ensure!(
            args.reads_terminal()
                && !args.no_editing
                && matches!(args.backend(), Backend::Reedline),
            "--workspace requires an interactive terminal and the Reedline editor"
        );
    }
    let shell = build_shell(name, &args).await?;
    #[cfg(target_os = "linux")]
    let launcher = shell.process_launcher().clone();
    let shell = Arc::new(Mutex::new(shell));
    // Lua can inspect initialized Bash variables while the startup files are still deferred.
    let runtime = LuaRuntime::load(&args, &shell)?;
    let settings = runtime.settings();
    let ui = settings.ui_options(&args);
    let options = InteractiveOptions::from(&ui);
    {
        let mut shell = shell.lock().await;
        // Startup files can inspect paths and history or write history themselves.
        settings.apply_windows(&mut shell, &args);
        shell.set_history_write_mode(options.history_write_mode);

        if !args.reads_stdin() {
            initialize(&mut shell, &args).await?;
            if args.command {
                let _ = shell.run_dash_c_command(&args.operands[0]).await?;
            } else {
                let _ = shell
                    .run_script(Path::new(&args.operands[0]), args.operands.iter().skip(1))
                    .await?;
            }
            return Ok(shell.last_exit_status());
        }
        // Install hooks and the editor's keymap before the rc file can invoke them.
        brush_interactive::init_zsh_style_hooks(&mut shell, &options)?;
    }
    #[cfg(target_os = "linux")]
    if args.workspace {
        return workspace::run(&shell, &args, runtime, &ui, &options, launcher).await;
    }
    match args.backend() {
        #[cfg(any(unix, windows))]
        Backend::Reedline => {
            let mut input = brush_interactive::ReedlineInputBackend::new(&ui, &shell)?;
            run_interactive(&shell, &args, runtime, &options, &mut input).await
        }
        #[cfg(unix)]
        Backend::Vt | Backend::Basic => {
            let mut input = brush_interactive::VtInputBackend::default().with_ui_options(&ui);
            if matches!(args.backend(), Backend::Basic) {
                input = input.with_basic_style();
            }
            input.install_key_bindings(&mut *shell.lock().await);
            run_interactive(&shell, &args, runtime, &options, &mut input).await
        }
        Backend::Minimal => {
            let mut input = brush_interactive::MinimalInputBackend;
            run_interactive(&shell, &args, runtime, &options, &mut input).await
        }
        #[cfg(not(unix))]
        _ => anyhow::bail!("this input backend is unavailable on the current platform"),
    }
}

async fn run_interactive(
    shell: &ShellRef,
    args: &Args,
    runtime: LuaRuntime,
    options: &InteractiveOptions,
    input: &mut impl InputBackend,
) -> Result<u8> {
    initialize_editor(shell, args).await?;
    // Piped shell input reuses Brush's read loop without rendering a prompt.
    let live = if args.is_interactive() {
        Some(runtime.attach(shell, input.extension_capabilities())?)
    } else {
        None
    };
    if let Some(live) = &live {
        live.install_builtin(shell).await?;
    }
    #[cfg(target_os = "linux")]
    let _endpoint = crate::lua::endpoint::start_if_available(live.as_ref(), shell).await;
    let mut interactive = InteractiveShell::new(shell, input, options)?;
    if let Some(live) = &live {
        interactive = interactive.with_extensions(live.extensions.clone());
    }
    interactive.run_interactively().await?;
    let status = shell.lock().await.last_exit_status();
    Ok(status)
}

async fn initialize_editor(shell: &ShellRef, args: &Args) -> Result<()> {
    let mut shell = shell.lock().await;
    initialize(&mut shell, args).await?;
    // The rc file can change INPUTRC or run bind, which loads it on demand.
    if shell.options().interactive
        && !args.no_editing
        && shell.readline_options().init_file.is_none()
    {
        brush_builtins::load_default_inputrc(&mut *shell).await;
    }
    Ok(())
}

async fn build_shell(name: String, args: &Args) -> Result<Shell> {
    let login = args.login || name.starts_with('-');
    // With -c, the operand after the command sets $0. With -s, all operands are $1 onward.
    let (name, positional) = if args.command {
        (
            args.operands.get(1).cloned().unwrap_or(name),
            Some(args.operands.iter().skip(2).cloned().collect()),
        )
    } else if args.reads_stdin() {
        (name, Some(args.operands.clone()))
    } else {
        (name, None)
    };
    let builtins = if args.sh_mode {
        BuiltinSet::ShMode
    } else {
        BuiltinSet::BashMode
    };
    let mut shell = brush_core::Shell::builder_with_extensions::<Extensions>()
        // Defer startup files until the history policy and editor are configured.
        .profile(ProfileLoadBehavior::Skip)
        .rc(RcLoadBehavior::Skip)
        .login(login)
        .interactive(args.is_interactive())
        .command_string_mode(args.command)
        .read_commands_from_stdin(args.reads_stdin())
        .no_editing(args.no_editing)
        .sh_mode(args.sh_mode)
        .posix(args.sh_mode || args.posix)
        .shell_name(name)
        .maybe_shell_args(positional)
        .shell_product_display_str(concat!("blush ", env!("CARGO_PKG_VERSION")).into())
        .exit_on_nonzero_command_exit(args.errexit)
        .treat_unset_variables_as_error(args.nounset)
        .disable_pathname_expansion(args.noglob)
        .do_not_execute_commands(args.noexec)
        .print_commands_and_arguments(args.xtrace)
        .verbose(args.verbose)
        .disallow_overwriting_regular_files_via_output_redirection(args.noclobber)
        .exit_after_one_command(args.one_command)
        .enable_options(args.enabled_options.iter().cloned())
        .disable_options(args.disabled_options.iter().cloned())
        .enable_shopt_options(args.enabled_shopt.iter().cloned())
        .disable_shopt_options(args.disabled_shopt.iter().cloned())
        .default_builtins(builtins)
        .build()
        .await?;
    // Install the terminal's stock prompt before Lua and shell startup files run.
    if args.reads_terminal() && !shell.options().posix_mode && !shell.options().sh_mode {
        let colored = !args.disable_color
            && env::var_os("TERM").as_deref() != Some(OsStr::new("dumb"))
            && env::var_os("NO_COLOR")
                .as_deref()
                .is_none_or(OsStr::is_empty);
        let prompt = if colored {
            COLORED_PRIMARY_PROMPT
        } else {
            DEFAULT_PRIMARY_PROMPT
        };
        shell.set_default_primary_prompt(prompt, None)?;
    }
    Ok(shell)
}

async fn initialize(shell: &mut Shell, args: &Args) -> Result<()> {
    let profile = if args.no_profile {
        ProfileLoadBehavior::Skip
    } else {
        ProfileLoadBehavior::LoadDefault
    };
    let rc = if args.no_rc {
        RcLoadBehavior::Skip
    } else if let Some(path) = &args.rc_file {
        RcLoadBehavior::LoadCustom(path.clone())
    } else {
        RcLoadBehavior::LoadDefault
    };
    shell.load_config(&profile, &rc).await?;
    Ok(())
}
