//! Owns the PTY master, drains its byte stream independently of redraws, and
//! keeps the bounded terminal view used by command cards.

use std::{
    collections::VecDeque,
    fs::File,
    io::{self, Write},
    num::NonZeroU16,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use brush_core::openfiles::{OpenFile, null};
use brush_interactive::session::CommandIo;
use tokio::{
    io::unix::AsyncFd,
    sync::{mpsc, watch},
};

const SCROLLBACK_ROWS: usize = 250;
const RAW_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Size {
    pub cols: NonZeroU16,
    pub rows: NonZeroU16,
}

impl Size {
    pub(super) fn new(cols: u16, rows: u16) -> Self {
        Self {
            cols: NonZeroU16::new(cols.max(1)).expect("positive terminal width"),
            rows: NonZeroU16::new(rows.max(1)).expect("positive terminal height"),
        }
    }
}

pub(super) struct Output {
    pub parser: vt100::Parser,
    // The byte offset and suffix describe raw output independently of VT parsing.
    pub offset: u64,
    raw: VecDeque<u8>,
    pub closed: bool,
    pub error: Option<String>,
}

impl Output {
    fn push(&mut self, bytes: &[u8]) {
        self.offset += bytes.len() as u64;
        self.raw.extend(bytes);
        self.raw.drain(..self.raw.len().saturating_sub(RAW_BYTES));
        self.parser.process(bytes);
    }
}

pub(super) struct Pty {
    pub output: Arc<Mutex<Output>>,
    pub slave: Weak<File>,
    pub input: mpsc::Sender<Vec<u8>>,
    pub size: watch::Sender<Size>,
}

impl Pty {
    pub(super) fn open(
        size: Size,
        shutdown: watch::Receiver<bool>,
        redraw: Arc<AtomicU64>,
    ) -> io::Result<(Self, Arc<File>)> {
        let (master, slave) = crate::pty::open(size.cols.get(), size.rows.get())?;
        let slave = Arc::new(slave);
        let output = Arc::new(Mutex::new(Output {
            parser: vt100::Parser::new(size.rows, size.cols, SCROLLBACK_ROWS),
            offset: 0,
            raw: VecDeque::new(),
            closed: false,
            error: None,
        }));
        let (input, reader) = mpsc::channel(64);
        let (size, sizes) = watch::channel(size);
        let for_worker = output.clone();
        tokio::spawn(async move {
            let result = run(master, reader, sizes, shutdown, &for_worker, &redraw).await;
            let mut output = for_worker.lock().unwrap();
            output.closed = true;
            output.error = result.err().map(|error| error.to_string());
            redraw.fetch_add(1, Ordering::Relaxed);
        });
        Ok((
            Self {
                output,
                slave: Arc::downgrade(&slave),
                input,
                size,
            },
            slave,
        ))
    }
}

pub(super) fn inherited_io(slave: Arc<File>, read: bool) -> io::Result<CommandIo> {
    Ok(CommandIo {
        stdin: if read {
            OpenFile::File(slave.clone())
        } else {
            null().map_err(io::Error::other)?
        },
        stdout: OpenFile::File(slave.clone()),
        stderr: OpenFile::File(slave),
    })
}

async fn run(
    master: AsyncFd<File>,
    mut input: mpsc::Receiver<Vec<u8>>,
    mut sizes: watch::Receiver<Size>,
    mut shutdown: watch::Receiver<bool>,
    output: &Mutex<Output>,
    redraw: &AtomicU64,
) -> io::Result<()> {
    let mut bytes = [0; 8192];
    let mut pending = Vec::new();
    let mut written = 0;
    loop {
        tokio::select! {
            _ = shutdown.changed() => return Ok(()),
            Ok(()) = sizes.changed() => {
                let size = *sizes.borrow_and_update();
                crate::pty::resize(master.get_ref(), size.cols.get(), size.rows.get())?;
                output.lock().unwrap().parser.set_size(size.rows, size.cols);
                redraw.fetch_add(1, Ordering::Relaxed);
            }
            Some(next) = input.recv(), if pending.is_empty() => {
                pending = next;
                written = 0;
            }
            ready = master.writable(), if !pending.is_empty() => {
                if let Ok(result) = ready?.try_io(|fd| fd.get_ref().write(&pending[written..])) {
                    written += result?;
                    if written == pending.len() { pending.clear(); }
                }
            }
            result = crate::pty::read(&master, &mut bytes) => {
                let size = result?;
                if size == 0 { return Ok(()); }
                output.lock().unwrap().push(&bytes[..size]);
                redraw.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}
