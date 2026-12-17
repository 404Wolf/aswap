//! Native macOS lease identity. Never infer exit from an inaccessible PID.
use super::Process;
use crate::{Error, Result};
use std::{io, mem, ptr};

pub(super) fn boot() -> Result<String> {
    // kern.bootsessionuuid changes at boot, unlike the boot volume UUID.
    let mut bytes = [0u8; 37];
    let mut len = bytes.len();
    // SAFETY: the name is NUL-terminated, bytes is writable for len bytes,
    // and a null newp makes this a read-only query.
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            bytes.as_mut_ptr().cast(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    };
    if rc != 0
        || len != bytes.len()
        || bytes[36] != 0
        || !bytes[..36].iter().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => *b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
    {
        return Err(Error("cannot identify system boot"));
    }
    String::from_utf8(bytes[..36].to_vec()).map_err(|_| Error("cannot identify system boot"))
}

enum Birth {
    Live(u64),
    Gone,
    Unknown,
}

fn lookup(pid: u32) -> Birth {
    let Ok(native) = libc::pid_t::try_from(pid) else {
        return Birth::Unknown;
    };
    if native <= 0 {
        return Birth::Unknown;
    }
    let mut info = mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: __error points to this thread's errno. Clear stale ESRCH before
    // libproc's zero-on-error call. The flavor and output buffer match.
    // Nonzero arg requests zombie information from XNU as well.
    let copied = unsafe {
        *libc::__error() = 0;
        libc::proc_pidinfo(
            native,
            libc::PROC_PIDTBSDINFO,
            1,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if copied != size {
        return if copied <= 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            Birth::Gone
        } else {
            Birth::Unknown
        };
    }
    // SAFETY: libproc returned exactly one complete proc_bsdinfo.
    let info = unsafe { info.assume_init() };
    if info.pbi_pid != pid {
        return Birth::Unknown;
    }
    match info.pbi_status {
        libc::SZOMB => return Birth::Gone,
        libc::SIDL | libc::SRUN | libc::SSLEEP | libc::SSTOP => {}
        _ => return Birth::Unknown,
    }
    if info.pbi_start_tvsec == 0 || info.pbi_start_tvusec >= 1_000_000 {
        return Birth::Unknown;
    }
    info.pbi_start_tvsec
        .checked_mul(1_000_000)
        .and_then(|v| v.checked_add(info.pbi_start_tvusec))
        .map_or(Birth::Unknown, Birth::Live)
}

pub(super) fn process(pid: u32) -> Option<Process> {
    // Never register a supervisor without a known birth time.
    match lookup(pid) {
        Birth::Live(start) => Some(Process { pid, start }),
        _ => None,
    }
}

pub(super) fn child(pid: u32) -> Option<Process> {
    // An already spawned child may outlive its supervisor. Zero reserves the
    // PID conservatively until confirmed exit or reboot if the read failed.
    match lookup(pid) {
        Birth::Live(start) => Some(Process { pid, start }),
        Birth::Unknown => Some(Process { pid, start: 0 }),
        Birth::Gone => None,
    }
}

pub(super) fn alive(record: &Process) -> bool {
    match lookup(record.pid) {
        Birth::Live(start) => record.start == 0 || record.start == start,
        Birth::Gone => false,
        Birth::Unknown => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    #[test]
    fn stable_boot_and_birth_reject_reuse_and_protect_unknowns() {
        assert_eq!(boot().unwrap(), boot().unwrap());
        let mut owner = process(std::process::id()).unwrap();
        assert!(alive(&owner));
        owner.start += 1;
        assert!(!alive(&owner));
        owner.start = 0;
        assert!(alive(&owner));
        assert!(process(u32::MAX).is_none());
        assert!(alive(&child(u32::MAX).unwrap()));
    }

    #[test]
    fn unreaped_child_stops_protecting_a_lease_at_exit() {
        let mut fixture = Command::new("/bin/sh")
            .args(["-c", "read line"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let record = child(fixture.id()).unwrap();
        assert_ne!(record.start, 0);
        assert!(alive(&record));
        drop(fixture.stdin.take());
        // SAFETY: waitid waits only for this child and leaves it unreaped.
        let mut info = mem::MaybeUninit::<libc::siginfo_t>::uninit();
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                fixture.id(),
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        let zombie_alive = alive(&record);
        fixture.wait().unwrap();
        assert_eq!(rc, 0);
        assert!(!zombie_alive);
        assert!(!alive(&record));
    }
}
