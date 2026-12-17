//! Local session discovery, peer authentication, and framed RPC messages.

use std::{
    env, fs, io,
    os::unix::fs::{DirBuilderExt as _, MetadataExt as _},
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::UnixStream,
};

pub const SOCKET_ENV: &str = "BLUSH_SESSION_SOCKET";
pub const SESSION_ENV: &str = "BLUSH_SESSION_ID";
pub const VERSION: u32 = 1;
const MAX_FRAME: usize = 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub struct Request {
    pub version: u32,
    pub op: Operation,
}

#[derive(Serialize, Deserialize)]
pub enum Operation {
    Info,
    Eval {
        code: String,
        args: Vec<String>,
        restart: bool,
    },
    Result(u64),
}

#[derive(Serialize, Deserialize)]
pub enum Reply {
    Info(SessionInfo),
    Queued { id: u64, restarting: bool },
    Pending,
    Result(Evaluation),
    Error(String),
}

#[derive(Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: String,
    pub round: Option<u64>,
    pub cwd: Option<PathBuf>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Evaluation {
    pub stdout: String,
    pub error: Option<String>,
}

pub fn directory() -> Result<PathBuf> {
    let dir = if let Some(root) = env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty()) {
        let root = PathBuf::from(root);
        ensure!(root.is_absolute(), "XDG_RUNTIME_DIR must be absolute");
        verify_directory(&root, 0o022)?;
        root.join("blush-sessions")
    } else {
        PathBuf::from("/tmp").join(format!("blush-sessions-{}", uid()))
    };
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).with_context(|| format!("creating {}", dir.display())),
    }
    verify_directory(&dir, 0o077)?;
    Ok(dir)
}

fn verify_directory(path: &Path, forbidden: u32) -> Result<()> {
    let metadata =
        fs::symlink_metadata(path).with_context(|| format!("opening {}", path.display()))?;
    ensure!(
        metadata.is_dir() && metadata.uid() == uid() && metadata.mode() & forbidden == 0,
        "unsafe session directory ownership or permissions: {}",
        path.display()
    );
    Ok(())
}

pub fn session_socket(id: &str) -> Result<PathBuf> {
    ensure!(
        !id.is_empty()
            && id
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b'-'),
        "invalid Blush session ID"
    );
    Ok(directory()?.join(format!("{id}.sock")))
}

pub fn verify_peer(stream: &UnixStream) -> Result<()> {
    ensure!(
        stream.peer_cred()?.uid() == uid(),
        "Blush session peer UID does not match"
    );
    Ok(())
}

fn uid() -> u32 {
    // geteuid has no preconditions.
    unsafe { nix::libc::geteuid() }
}

pub async fn exchange(path: &Path, op: Operation) -> Result<Reply> {
    let mut stream = UnixStream::connect(path)
        .await
        .with_context(|| format!("connecting to Blush session at {}", path.display()))?;
    verify_peer(&stream)?;
    send(
        &mut stream,
        &Request {
            version: VERSION,
            op,
        },
    )
    .await?;
    match receive(&mut stream)
        .await?
        .context("Blush session closed without replying")?
    {
        Reply::Error(error) => Err(anyhow::Error::msg(error)),
        reply => Ok(reply),
    }
}

pub async fn send(stream: &mut UnixStream, message: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(message)?;
    if bytes.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "session message is too large",
        ));
    }
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(&bytes).await
}

pub async fn receive<T: DeserializeOwned>(stream: &mut UnixStream) -> io::Result<Option<T>> {
    let mut length = [0; 4];
    if stream.read(&mut length[..1]).await? == 0 {
        return Ok(None);
    }
    stream.read_exact(&mut length[1..]).await?;
    let length = u32::from_be_bytes(length) as usize;
    if length > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "session message is too large",
        ));
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await?;
    Ok(Some(serde_json::from_slice(&bytes)?))
}
