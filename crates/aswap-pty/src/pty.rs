//! PTY pairs.
use crate::{PtyError, Result};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

/// A PTY pair: the master stays with us (non-blocking, close-on-exec), the
/// slave goes to the provider and is closed here after the spawn.
pub struct Pty {
    pub master: OwnedFd,
    pub slave: OwnedFd,
}

/// Opens a PTY of `cols` x `rows`.
pub fn open(cols: u16, rows: u16) -> Result<Pty> {
    let mut master = -1;
    let mut slave = -1;
    let mut size = winsize(cols, rows);
    // SAFETY: openpty initializes both descriptors; the name is not wanted
    // and the termios is the default.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::addr_of_mut!(size),
        )
    };
    if rc != 0 {
        return Err(PtyError::PtyOpen);
    }
    // SAFETY: two new descriptors that nothing else owns.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    for fd in [&master, &slave] {
        set_flag(fd.as_fd(), libc::F_GETFD, libc::F_SETFD, libc::FD_CLOEXEC)?;
    }
    set_flag(
        master.as_fd(),
        libc::F_GETFL,
        libc::F_SETFL,
        libc::O_NONBLOCK,
    )?;
    Ok(Pty { master, slave })
}

pub(crate) fn set_flag(
    fd: BorrowedFd<'_>,
    get: libc::c_int,
    set: libc::c_int,
    flag: libc::c_int,
) -> Result<()> {
    // SAFETY: fcntl on an open descriptor with integer arguments.
    unsafe {
        let old = libc::fcntl(fd.as_raw_fd(), get);
        if old < 0 || libc::fcntl(fd.as_raw_fd(), set, old | flag) < 0 {
            return Err(PtyError::Io);
        }
    }
    Ok(())
}

fn winsize(cols: u16, rows: u16) -> libc::winsize {
    libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

/// Sets the terminal size on the master; the kernel sends `SIGWINCH` to
/// the terminal's foreground process group.
pub fn resize(master: BorrowedFd<'_>, cols: u16, rows: u16) -> Result<()> {
    let size = winsize(cols, rows);
    // SAFETY: TIOCSWINSZ reads a winsize.
    if unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ as _, &size) } != 0 {
        return Err(PtyError::Io);
    }
    Ok(())
}

/// The size (cols, rows) of the terminal on `fd`, if it is one.
pub fn size_of(fd: BorrowedFd<'_>) -> Option<(u16, u16)> {
    let mut size = winsize(0, 0);
    // SAFETY: TIOCGWINSZ writes a winsize.
    let rc = unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCGWINSZ as _, &mut size) };
    (rc == 0 && size.ws_col > 0 && size.ws_row > 0).then_some((size.ws_col, size.ws_row))
}

/// Reads what is available without blocking: `Ok(None)` when nothing is,
/// `Ok(Some(0))` at the end (EIO on a master: no slave is open any more).
pub(crate) fn read_nonblocking(fd: BorrowedFd<'_>, buf: &mut [u8]) -> Result<Option<usize>> {
    loop {
        // SAFETY: reads into a buffer of its length.
        let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n >= 0 {
            return Ok(Some(n as usize));
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EAGAIN) => return Ok(None),
            Some(libc::EIO) => return Ok(Some(0)),
            _ => return Err(PtyError::Io),
        }
    }
}

/// Writes what can be written without blocking: `Ok(None)` when the
/// buffer is full.
pub(crate) fn write_nonblocking(fd: BorrowedFd<'_>, bytes: &[u8]) -> Result<Option<usize>> {
    loop {
        // SAFETY: writes from a buffer of its length.
        let n = unsafe { libc::write(fd.as_raw_fd(), bytes.as_ptr().cast(), bytes.len()) };
        if n >= 0 {
            return Ok(Some(n as usize));
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EAGAIN) => return Ok(None),
            Some(libc::EIO) => return Err(PtyError::Exited),
            _ => return Err(PtyError::Io),
        }
    }
}

/// Waits up to `timeout_ms` for `events` on each fd; returns the revents.
pub(crate) fn poll(
    fds: &[(BorrowedFd<'_>, libc::c_short)],
    timeout_ms: libc::c_int,
) -> Result<Vec<libc::c_short>> {
    let mut polls: Vec<libc::pollfd> = fds
        .iter()
        .map(|(fd, events)| libc::pollfd {
            fd: fd.as_raw_fd(),
            events: *events,
            revents: 0,
        })
        .collect();
    // SAFETY: polls is a valid array of its length.
    let rc = unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as libc::nfds_t, timeout_ms) };
    if rc < 0 {
        if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            return Ok(vec![0; polls.len()]);
        }
        return Err(PtyError::Io);
    }
    Ok(polls.iter().map(|p| p.revents).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pty_has_its_size_and_a_non_blocking_master() {
        let pty = open(100, 30).unwrap();
        assert_eq!(size_of(pty.slave.as_fd()), Some((100, 30)));
        resize(pty.master.as_fd(), 120, 40).unwrap();
        assert_eq!(size_of(pty.slave.as_fd()), Some((120, 40)));
        let mut buf = [0u8; 16];
        assert_eq!(
            read_nonblocking(pty.master.as_fd(), &mut buf).unwrap(),
            None
        );
    }
}
