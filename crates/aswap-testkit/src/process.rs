//! Process helpers that never signal a process group after its leader was
//! reaped (a reaped leader's PID, and so its group ID, can be reused).

use std::io;
use std::process::{Child, ExitStatus};

/// True once `pid` (our child) has exited, without reaping it: the zombie
/// keeps its PID and process group ID reserved, so the group can still be
/// signalled safely.
pub fn exited_unreaped(pid: u32) -> io::Result<bool> {
    // SAFETY: waitid fills `info`; WNOWAIT leaves the child waitable.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: with WNOHANG, si_pid is 0 until the child has exited.
    Ok(unsafe { info.si_pid() } != 0)
}

/// SIGKILL the child's whole process group (the child leads it), then reap
/// the child. The kill happens before the reap, so the group ID cannot have
/// been reused.
pub fn kill_group_and_reap(child: &mut Child) -> io::Result<ExitStatus> {
    // SAFETY: the child is unreaped, so its PID still names its own group.
    unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
    child.wait()
}
