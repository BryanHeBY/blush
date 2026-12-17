//! Thin command-line client for a running Blush Lua session.

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        env,
        io::{self, Write as _},
        path::PathBuf,
        time::Duration,
    };

    use anyhow::{Context as _, Result, bail};
    use blush::session_protocol::{self as rpc, Evaluation, Operation, Reply};
    use tokio::time::{Instant, timeout};

    const HELP: &str = "Usage: blua [--session ID | --socket PATH] info
       blua [--session ID | --socket PATH] -e CODE [--restart] [--wait] [-- ARGS...]
       blua [--session ID | --socket PATH] result ID
       blua sessions";

    pub(super) fn run() -> Result<u8> {
        let args = env::args().skip(1).collect::<Vec<_>>();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(invoke(&args))
    }

    async fn invoke(args: &[String]) -> Result<u8> {
        if args.is_empty()
            || matches!(args, [arg] if matches!(arg.as_str(), "-h" | "--help" | "help"))
        {
            println!("{HELP}");
            return Ok(0);
        }
        if matches!(args, [arg] if arg == "sessions") {
            return sessions().await;
        }
        let (path, args) = match args {
            [flag, id, rest @ ..] if flag == "--session" => (rpc::session_socket(id)?, rest),
            [flag, path, rest @ ..] if flag == "--socket" => (PathBuf::from(path), rest),
            _ => (
                env::var_os(rpc::SOCKET_ENV)
                    .map(PathBuf::from)
                    .context("no Blush session selected; use blua sessions or --session ID")?,
                args,
            ),
        };
        match args {
            [op] if op == "info" => match rpc::exchange(&path, Operation::Info).await? {
                Reply::Info(info) => print_info(&info),
                _ => bail!("unexpected session response"),
            },
            [op, id] if op == "result" => {
                match rpc::exchange(&path, Operation::Result(id.parse()?)).await? {
                    Reply::Result(result) => return print_result(result),
                    Reply::Pending => println!("pending"),
                    _ => bail!("unexpected session response"),
                }
            }
            [flag, code, rest @ ..] if flag == "-e" => {
                let mut restart = false;
                let mut wait = false;
                let mut args = Vec::new();
                let mut rest = rest.iter();
                while let Some(flag) = rest.next() {
                    match flag.as_str() {
                        "--restart" => restart = true,
                        "--wait" => wait = true,
                        "--" => {
                            args.extend(rest.cloned());
                            break;
                        }
                        _ => bail!("{HELP}"),
                    }
                }
                let Reply::Queued { id, restarting } = rpc::exchange(
                    &path,
                    Operation::Eval {
                        code: code.clone(),
                        args,
                        restart,
                    },
                )
                .await?
                else {
                    bail!("unexpected session response");
                };
                if restart && !restarting {
                    eprintln!("blua: no editable round to restart; request is queued");
                }
                if !wait {
                    println!("{id}");
                } else {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    loop {
                        match timeout(
                            deadline.saturating_duration_since(Instant::now()),
                            rpc::exchange(&path, Operation::Result(id)),
                        )
                        .await
                        {
                            Ok(Ok(Reply::Result(result))) => return print_result(result),
                            Ok(Ok(Reply::Pending)) if Instant::now() < deadline => {}
                            Ok(Ok(Reply::Pending)) | Err(_) => {
                                bail!("request {id} is pending; use blua result {id} later")
                            }
                            Ok(Ok(_)) => bail!("unexpected session response"),
                            Ok(Err(error)) => return Err(error),
                        }
                        tokio::time::sleep(Duration::from_millis(30)).await;
                    }
                }
            }
            _ => bail!("{HELP}"),
        }
        Ok(0)
    }

    async fn sessions() -> Result<u8> {
        for entry in std::fs::read_dir(rpc::directory()?)? {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "sock")
                && let Ok(Ok(Reply::Info(info))) = timeout(
                    Duration::from_millis(200),
                    rpc::exchange(&path, Operation::Info),
                )
                .await
            {
                print_info(&info);
            }
        }
        Ok(0)
    }

    fn print_info(info: &rpc::SessionInfo) {
        let round = info
            .round
            .map_or_else(|| "starting".into(), |round| round.to_string());
        let cwd = info
            .cwd
            .as_deref()
            .map_or_else(String::new, |cwd| cwd.display().to_string());
        println!("{}\t{}\t{}", info.id, round, cwd);
    }

    fn print_result(result: Evaluation) -> Result<u8> {
        io::stdout().write_all(result.stdout.as_bytes())?;
        if let Some(error) = result.error {
            eprintln!("blua: {error}");
            return Ok(1);
        }
        Ok(0)
    }
}

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    {
        match linux::run() {
            Ok(code) => std::process::ExitCode::from(code),
            Err(error) => {
                eprintln!("blua: {error:#}");
                std::process::ExitCode::FAILURE
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("blua session connections require Linux");
        std::process::ExitCode::FAILURE
    }
}
