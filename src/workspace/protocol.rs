//! Private IPC between the workspace and a command's Linux terminal supervisor.

use std::{
    io::{self, IoSlice, IoSliceMut, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
};

use nix::sys::socket::{self, ControlMessage, ControlMessageOwned, MsgFlags};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

const MAX_MESSAGE: usize = 8 * 1024 * 1024;
const FDS_PER_PACKET: usize = 128;

#[derive(Serialize, Deserialize)]
pub(super) enum Request {
    Start(Program),
    Foreground(i32),
    Collect,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Program {
    pub path: Vec<u8>,
    pub cwd: Vec<u8>,
    pub argv0: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub fds: Vec<RawFd>,
    pub join: Option<i32>,
    pub foreground: bool,
    pub ignored_signals: Vec<i32>,
}

#[derive(Serialize, Deserialize)]
pub(super) enum Response {
    Ready,
    Started { pid: i32, pgid: i32 },
    Statuses(Vec<ProcessEvent>),
    Error { errno: Option<i32>, message: String },
}

impl From<io::Error> for Response {
    fn from(error: io::Error) -> Self {
        Self::Error {
            errno: error.raw_os_error(),
            message: error.to_string(),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(super) enum ProcessEvent {
    Stopped {
        pid: i32,
        signal: i32,
    },
    Continued {
        pid: i32,
    },
    Exited {
        pid: i32,
        code: u8,
        signal: Option<i32>,
    },
}

pub(super) fn send(
    mut socket: &UnixStream,
    value: &impl Serialize,
    fds: &[RawFd],
) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > MAX_MESSAGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "supervisor message exceeds size limit",
        ));
    }
    // A single byte carries each batch of SCM_RIGHTS. The length-prefixed body
    // can then use normal stream I/O, including for a large argv or environment.
    for batch in fds.chunks(FDS_PER_PACKET) {
        send_marker(socket, 1, batch)?;
    }
    send_marker(socket, 0, &[])?;
    socket.write_all(&(bytes.len() as u32).to_ne_bytes())?;
    socket.write_all(&bytes)
}

fn send_marker(socket: &UnixStream, marker: u8, fds: &[RawFd]) -> io::Result<()> {
    let byte = [marker];
    let payload = [IoSlice::new(&byte)];
    let rights = [ControlMessage::ScmRights(fds)];
    let control = if fds.is_empty() { &[][..] } else { &rights };
    loop {
        match socket::sendmsg::<()>(
            socket.as_raw_fd(),
            &payload,
            control,
            MsgFlags::MSG_NOSIGNAL,
            None,
        ) {
            Ok(1) => return Ok(()),
            Err(nix::errno::Errno::EINTR) => continue,
            Err(error) => return Err(error.into()),
            Ok(_) => return Err(io::ErrorKind::WriteZero.into()),
        }
    }
}

pub(super) fn receive<T: DeserializeOwned>(
    mut socket: &UnixStream,
) -> io::Result<Option<(T, Vec<OwnedFd>)>> {
    let mut fds = Vec::new();
    loop {
        let mut marker = [0];
        let mut payload = [IoSliceMut::new(&mut marker)];
        let mut control = nix::cmsg_space!([RawFd; FDS_PER_PACKET]);
        let received = match socket::recvmsg::<()>(
            socket.as_raw_fd(),
            &mut payload,
            Some(&mut control),
            MsgFlags::MSG_CMSG_CLOEXEC,
        ) {
            Ok(message) => message,
            Err(nix::errno::Errno::EINTR) => continue,
            Err(error) => return Err(error.into()),
        };
        if received.bytes == 0 {
            return if fds.is_empty() {
                Ok(None)
            } else {
                Err(io::ErrorKind::UnexpectedEof.into())
            };
        }
        for control in received.cmsgs()? {
            if let ControlMessageOwned::ScmRights(received) = control {
                // SCM_RIGHTS installs fresh, independently owned descriptors.
                fds.extend(
                    received
                        .into_iter()
                        .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) }),
                );
            }
        }
        if marker == [0] {
            break;
        }
    }
    let mut size = [0; 4];
    socket.read_exact(&mut size).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("reading supervisor message length: {error}"),
        )
    })?;
    let size = u32::from_ne_bytes(size) as usize;
    if size > MAX_MESSAGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "supervisor message exceeds size limit",
        ));
    }
    let mut bytes = vec![0; size];
    socket.read_exact(&mut bytes).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("reading supervisor message body: {error}"),
        )
    })?;
    Ok(Some((serde_json::from_slice(&bytes)?, fds)))
}
