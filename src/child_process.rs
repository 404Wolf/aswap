use std::{io, process::Child};

/// Probe an unreaped child without releasing its PID. The caller can still
/// signal the child's process group before reaping the leader with wait().
pub(crate) fn exited_unreaped(child: &Child) -> io::Result<bool> {
    // SAFETY: siginfo_t is plain data. Zero the PID for a no-event return.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: info is writable and WNOWAIT leaves the child waitable.
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            child.id(),
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: after success, si_pid identifies the requested child or is zero.
    Ok(unsafe { info.si_pid() } == child.id() as libc::pid_t)
}
