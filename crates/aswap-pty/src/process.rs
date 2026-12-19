//! Process hygiene for provider processes (spec §3, §10).
//!
//! Every provider is started by [`spawn`]:
//! - in a new session (`setsid`), so it leads its own process group and the
//!   whole group can be signalled; with a PTY slave as stdin, that terminal
//!   becomes its controlling terminal;
//! - with `PR_SET_PDEATHSIG = SIGKILL` (Linux): when the thread that forked
//!   it dies, so does the provider;
//! - recording that forking thread.
//!
//! **Fork and exec on one thread.** The kernel delivers `PDEATHSIG` when the
//! *forking thread* exits, and an `execve` keeps only the calling thread. So
//! the provider must be forked by the thread that lives as long as the
//! supervisor and that later execs for a handoff (spec §10). A [`Process`]
//! may be moved between threads (a harness is `Send`), but everything that
//! depends on the invariant calls [`Process::require_fork_thread`], which
//! refuses ([`PtyError::NotForkThread`]) off the forking thread.
//!
//! **Never reap early.** [`Process::exited`] probes with
//! `waitid(WNOWAIT)`: an exited leader stays a zombie, its PID and process
//! group ID stay reserved, and the group can still be signalled safely. The
//! leader is reaped only by [`Process::stop`] or on drop, always after the
//! whole group was sent `SIGKILL`: nothing is left behind, no zombie stays.
use crate::{PtyError, Result};
use std::{
    io,
    os::unix::process::{CommandExt, ExitStatusExt},
    process::{Child, Command},
    thread::ThreadId,
    time::Duration,
};

/// How a process ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Exit {
    /// It exited with this status.
    Code(i32),
    /// A signal killed it.
    Signal(i32),
}

/// The thread that forked a process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ForkThread {
    id: ThreadId,
    /// The kernel thread id (Linux), to tell whether the thread still lives.
    tid: i64,
}
impl ForkThread {
    /// The calling thread.
    pub fn current() -> Self {
        Self {
            id: std::thread::current().id(),
            tid: kernel_tid(),
        }
    }
    /// Whether the calling thread is this one.
    pub fn is_current(self) -> bool {
        std::thread::current().id() == self.id
    }
    /// Whether this thread is still running (Linux; elsewhere always true).
    pub fn is_alive(self) -> bool {
        if cfg!(target_os = "linux") {
            std::path::Path::new(&format!("/proc/self/task/{}", self.tid)).exists()
        } else {
            true
        }
    }
}
#[cfg(target_os = "linux")]
fn kernel_tid() -> i64 {
    // SAFETY: gettid has no arguments and cannot fail.
    i64::from(unsafe { libc::syscall(libc::SYS_gettid) } as libc::pid_t)
}
#[cfg(not(target_os = "linux"))]
fn kernel_tid() -> i64 {
    0
}

/// A provider process we started: it leads its own process group.
pub struct Process {
    child: Child,
    fork_thread: ForkThread,
    /// Set once the leader was reaped; the group is never signalled after.
    reaped: Option<Exit>,
}

/// What [`spawn`] connects to the new process.
pub enum Terminal {
    /// Stdio is already set on the command; the new session has no
    /// controlling terminal.
    None,
    /// Stdio is set to this PTY slave; it becomes the controlling terminal.
    Controlling,
}

/// Starts `command` as a process-group leader in a new session, with
/// `PR_SET_PDEATHSIG = SIGKILL` (Linux), forked by the calling thread.
pub fn spawn(command: &mut Command, terminal: Terminal) -> Result<Process> {
    let parent = std::process::id() as libc::pid_t;
    let controlling = matches!(terminal, Terminal::Controlling);
    // SAFETY: only async-signal-safe calls run between fork and exec.
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            if controlling && libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            pdeathsig(parent)
        });
    }
    let fork_thread = ForkThread::current();
    let child = command.spawn().map_err(|_| PtyError::Spawn)?;
    Ok(Process {
        child,
        fork_thread,
        reaped: None,
    })
}
#[cfg(target_os = "linux")]
fn pdeathsig(parent: libc::pid_t) -> io::Result<()> {
    // SAFETY: prctl with integer arguments; getppid cannot fail.
    unsafe {
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
            return Err(io::Error::last_os_error());
        }
        // The parent process died before prctl: nobody would kill us.
        if libc::getppid() != parent {
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
    }
    Ok(())
}
#[cfg(not(target_os = "linux"))]
fn pdeathsig(_parent: libc::pid_t) -> io::Result<()> {
    Ok(())
}

impl Process {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }
    /// The process group ID: the leader's PID.
    pub fn pgid(&self) -> u32 {
        self.child.id()
    }
    /// The child's piped stdio, taken once (pass-through harness).
    pub(crate) fn take_stdio(
        &mut self,
    ) -> (
        Option<std::process::ChildStdin>,
        Option<std::process::ChildStdout>,
        Option<std::process::ChildStderr>,
    ) {
        (
            self.child.stdin.take(),
            self.child.stdout.take(),
            self.child.stderr.take(),
        )
    }
    /// The thread that forked this process.
    pub fn fork_thread(&self) -> ForkThread {
        self.fork_thread
    }
    /// Refuses unless called on the thread that forked the process: an
    /// `execve` (handoff) from any other thread would end the forking
    /// thread and so fire `PDEATHSIG` on the provider.
    pub fn require_fork_thread(&self) -> Result<()> {
        if self.fork_thread.is_current() {
            Ok(())
        } else {
            Err(PtyError::NotForkThread)
        }
    }
    /// How the leader ended, if it has, without reaping it.
    pub fn exited(&self) -> io::Result<Option<Exit>> {
        if let Some(exit) = self.reaped {
            return Ok(Some(exit));
        }
        exited_unreaped(self.pid())
    }
    /// Sends `signal` to the whole process group; nothing once reaped.
    pub fn signal_group(&self, signal: libc::c_int) {
        if self.reaped.is_none() {
            // SAFETY: the leader is unreaped, so the group ID is still ours.
            unsafe {
                libc::kill(-(self.pgid() as libc::pid_t), signal);
            }
        }
    }
    /// `SIGTERM` to the group, up to `grace` for the leader to exit (calling
    /// `idle` with the time left, which must return within it: it may drain
    /// output so a blocked writer can act on the signal), then `SIGKILL`
    /// to the group and reap. Returns how the leader ended.
    pub fn stop_with(&mut self, grace: Duration, mut idle: impl FnMut(Duration)) -> Exit {
        if let Some(exit) = self.reaped {
            return exit;
        }
        if !matches!(self.exited(), Ok(Some(_))) {
            self.signal_group(libc::SIGTERM);
            let deadline = crate::clock::after(grace);
            loop {
                if matches!(self.exited(), Ok(Some(_)) | Err(_)) {
                    break;
                }
                let left = crate::clock::now().until(deadline);
                if left.is_zero() {
                    break;
                }
                idle(left.min(Duration::from_millis(20)));
            }
        }
        self.kill_and_reap()
    }
    /// [`Process::stop_with`] waiting quietly.
    pub fn stop(&mut self, grace: Duration) -> Exit {
        self.stop_with(grace, std::thread::sleep)
    }
    /// `SIGKILL` to the group, then reap the leader.
    pub fn kill_and_reap(&mut self) -> Exit {
        if let Some(exit) = self.reaped {
            return exit;
        }
        self.signal_group(libc::SIGKILL);
        let exit = match self.child.wait() {
            Ok(status) => status
                .code()
                .map(Exit::Code)
                .or(status.signal().map(Exit::Signal))
                .unwrap_or(Exit::Signal(libc::SIGKILL)),
            Err(_) => Exit::Signal(libc::SIGKILL),
        };
        self.reaped = Some(exit);
        exit
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

/// How child `pid` ended, if it has, without reaping it (`WNOWAIT`): the
/// zombie keeps its PID and process group ID reserved.
pub fn exited_unreaped(pid: u32) -> io::Result<Option<Exit>> {
    // SAFETY: siginfo_t is plain data; zeroed means "no event".
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: info is writable; WNOWAIT leaves the child waitable.
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: after success, si_pid is the child's PID or 0 (no event).
    if unsafe { info.si_pid() } == 0 {
        return Ok(None);
    }
    // SAFETY: an event was reported, so si_status is set.
    let status = unsafe { info.si_status() };
    Ok(Some(if info.si_code == libc::CLD_EXITED {
        Exit::Code(status)
    } else {
        Exit::Signal(status)
    }))
}

/// Whether a process group still has members (zombies count as gone).
pub fn group_alive(pgid: u32) -> bool {
    // SAFETY: signal 0 only checks for existence.
    let any = unsafe { libc::kill(-(pgid as libc::pid_t), 0) } == 0;
    any && group_has_live_member(pgid)
}
#[cfg(target_os = "linux")]
fn group_has_live_member(pgid: u32) -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return true;
    };
    entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|pid| std::fs::read_to_string(format!("/proc/{pid}/stat")).ok())
        .filter_map(|stat| {
            // Fields after the command, which is in parentheses.
            let rest = &stat[stat.rfind(')')? + 2..];
            let mut fields = rest.split(' ');
            let state = fields.next()?;
            let pgrp = fields.nth(1)?.parse::<u32>().ok()?;
            Some((state.to_owned(), pgrp))
        })
        .any(|(state, pgrp)| pgrp == pgid && state != "Z" && state != "X")
}
#[cfg(not(target_os = "linux"))]
fn group_has_live_member(_pgid: u32) -> bool {
    true
}
