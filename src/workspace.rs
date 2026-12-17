//! Connects the hosted BrushX editing and execution loop to the Blush workspace.

mod launcher;
mod protocol;
mod pty;
mod supervisor;
mod ui;

use std::{
    io,
    num::NonZeroUsize,
    sync::{Arc, atomic::AtomicU64, mpsc},
    time::Duration,
};

use anyhow::Result;
use brush_core::processes::ExecutionId;
use brush_interactive::{
    InputBackend, InteractiveOptions, InteractiveShell, ReedlineInputBackend, UIOptions,
};
use tokio::sync::watch;

use crate::{ShellRef, cli::Args, initialize_editor, lua::LuaRuntime};

pub(crate) use launcher::Launcher;
pub(crate) use supervisor::{SUPERVISOR_ARG, run_supervisor};

const RECORDING_CAPACITY: NonZeroUsize = NonZeroUsize::new(4096).unwrap();

pub(crate) async fn run(
    shell: &ShellRef,
    args: &Args,
    runtime: LuaRuntime,
    ui_options: &UIOptions,
    options: &InteractiveOptions,
    launcher: Launcher,
) -> Result<u8> {
    let (cols, rows) = crossterm::terminal::size()?;
    let size = pty::Size::new(cols, rows.saturating_sub(1));
    let (shutdown, stopped) = watch::channel(false);
    let (keys, input) = mpsc::sync_channel(256);
    let mut backend = ReedlineInputBackend::new(ui_options, shell)?.with_host_input(
        (cols, rows),
        move |timeout: Duration| match input.recv_timeout(timeout) {
            Ok(event) => Ok(Some(event)),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(io::ErrorKind::BrokenPipe.into()),
        },
    );
    let live = runtime.attach(shell, backend.extension_capabilities())?;
    live.install_builtin(shell).await?;
    let _endpoint = crate::lua::endpoint::start_if_available(Some(&live), shell).await;
    let extensions = live.extensions.clone();
    extensions.set_recording_replay_capacity(RECORDING_CAPACITY);
    let recording = extensions.subscribe_recording(RECORDING_CAPACITY);
    let frames = extensions.watch_editor_frames();

    let redraw = Arc::new(AtomicU64::new(0));
    let (diagnostics, slave) = pty::Pty::open(size, stopped.clone(), redraw.clone())?;
    let session_io = pty::inherited_io(slave, false)?;
    let (created, terminals) = mpsc::channel();
    let (resize, dimensions) = watch::channel(size);
    let renderer = ui::Renderer::new(
        extensions.clone(),
        recording,
        frames,
        terminals,
        diagnostics,
        launcher.clone(),
        stopped.clone(),
    );
    let pty_revision = redraw.clone();
    let mut render = tokio::task::spawn_blocking(move || renderer.run(keys, resize, pty_revision));

    let run_shell = async {
        // Hook and rc output belongs to the session's diagnostic stream.
        let previous = {
            let mut shell = shell.lock().await;
            shell.set_inherited_stdio(Some([
                session_io.stdin.clone(),
                session_io.stdout.clone(),
                session_io.stderr.clone(),
            ]))
        };
        let initialized = initialize_editor(shell, args).await;
        shell.lock().await.set_inherited_stdio(previous);
        initialized?;

        let host = launcher.clone();
        let worker_shutdown = stopped.clone();
        let mut session = InteractiveShell::new_hosted(shell, &mut backend, options)?
            .with_extensions(extensions)
            .with_session_io(session_io)
            .with_command_io(move |start| {
                let result = (|| {
                    let id = ExecutionId {
                        session: start.before.session.get(),
                        command: start.command.get(),
                    };
                    let (terminal, io) = host.open(
                        id,
                        *dimensions.borrow(),
                        worker_shutdown.clone(),
                        redraw.clone(),
                    )?;
                    created
                        .send((id, terminal))
                        .map_err(|_| io::ErrorKind::BrokenPipe)?;
                    Ok(Some(io))
                })();
                async move { result }
            });
        session.run_interactively().await?;
        Ok(shell.lock().await.last_exit_status())
    };
    let result = tokio::select! {
        result = run_shell => {
            shutdown.send_replace(true);
            launcher.close();
            render.await??;
            result
        }
        rendered = &mut render => {
            shutdown.send_replace(true);
            launcher.close();
            rendered??;
            anyhow::bail!("workspace renderer ended while the shell was running")
        }
    };
    result
}
