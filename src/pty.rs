//! Linux PTY allocation and asynchronous master reads shared by both hosts.

use std::{
    fs::{File, OpenOptions},
    io::{self, Read as _},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::fs::OpenOptionsExt as _,
    },
};

use nix::{errno::Errno, fcntl::OFlag, libc, pty};
use tokio::io::unix::AsyncFd;

pub(crate) fn open(cols: u16, rows: u16) -> io::Result<(AsyncFd<File>, File)> {
    let master =
        pty::posix_openpt(OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK)?;
    pty::grantpt(&master)?;
    pty::unlockpt(&master)?;
    let slave = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(pty::ptsname_r(&master)?)?;
    let master = File::from(OwnedFd::from(master));
    resize(&master, cols, rows)?;
    // The File owns the same open descriptor for the lifetime of AsyncFd.
    let master = unsafe { AsyncFd::register(master) }?;
    Ok((master, slave))
}

pub(crate) fn resize(master: &File, cols: u16, rows: u16) -> io::Result<()> {
    let window = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // The kernel copies the size and notifies the foreground process group.
    Errno::result(unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &window) })?;
    Ok(())
}

pub(crate) async fn read(master: &AsyncFd<File>, bytes: &mut [u8]) -> io::Result<usize> {
    loop {
        match master
            .readable()
            .await?
            .try_io(|fd| fd.get_ref().read(bytes))
        {
            // Linux reports EIO once the final slave descriptor closes.
            Ok(Err(error)) if error.raw_os_error() == Some(libc::EIO) => return Ok(0),
            Ok(result) => return result,
            Err(_) => {}
        }
    }
}
