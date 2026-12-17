//! Versioned local task service messages. Output offsets count raw PTY bytes.

use std::io;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

pub(super) const VERSION: u32 = 1;
const MAX_FRAME: usize = 8 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub(super) struct Request {
    pub version: u32,
    pub operation: Operation,
}

#[derive(Serialize, Deserialize)]
pub(super) enum Operation {
    Submit(Invocation),
    List,
    Status(String),
    Wait(String),
    Read {
        id: String,
        offset: u64,
        follow: bool,
    },
    Cancel(String),
    Stop,
}

/// Unix arguments, environment, and paths can contain non-UTF-8 bytes.
#[derive(Serialize, Deserialize)]
pub(super) struct Invocation {
    pub argv: Vec<Vec<u8>>,
    pub cwd: Vec<u8>,
    pub env: Vec<(Vec<u8>, Vec<u8>)>,
}

#[derive(Serialize, Deserialize)]
pub(super) enum Reply {
    Task(TaskInfo),
    Tasks(Vec<TaskInfo>),
    Output(Output),
    Stopping,
    Error(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Phase {
    Queued,
    Running,
    Cancelling,
    Exited {
        code: Option<i32>,
        signal: Option<i32>,
    },
    Failed {
        message: String,
        code: u8,
    },
    Cancelled,
}

impl Phase {
    pub fn finished(&self) -> bool {
        matches!(
            self,
            Self::Exited { .. } | Self::Failed { .. } | Self::Cancelled
        )
    }

    pub fn status(&self) -> Option<u8> {
        match self {
            Self::Exited {
                code: Some(code), ..
            } => Some(*code as u8),
            Self::Exited {
                signal: Some(signal),
                ..
            } => Some(128 + *signal as u8),
            Self::Exited { .. } => Some(1),
            Self::Failed { code, .. } => Some(*code),
            Self::Cancelled => Some(130),
            _ => None,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct TaskInfo {
    pub id: String,
    pub command: String,
    pub phase: Phase,
    pub submitted_ms: u64,
    pub started_ms: Option<u64>,
    pub finished_ms: Option<u64>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Output {
    pub start: u64,
    pub next: u64,
    pub bytes: Vec<u8>,
    pub finished: bool,
}

pub(super) async fn send(
    io: &mut (impl AsyncWrite + Unpin),
    value: &impl Serialize,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "task service message is too large",
        ));
    }
    io.write_u32(bytes.len() as u32).await?;
    io.write_all(&bytes).await
}

pub(super) async fn receive<T: DeserializeOwned>(
    io: &mut (impl AsyncRead + Unpin),
) -> io::Result<Option<T>> {
    let mut length = [0; 4];
    if io.read(&mut length[..1]).await? == 0 {
        return Ok(None);
    }
    io.read_exact(&mut length[1..]).await?;
    let length = u32::from_be_bytes(length) as usize;
    if length > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "task service message is too large",
        ));
    }
    let mut bytes = vec![0; length];
    io.read_exact(&mut bytes).await?;
    Ok(Some(serde_json::from_slice(&bytes)?))
}
