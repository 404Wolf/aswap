use super::{REV, policy::Decision};
use crate::{Result, Safe};
use std::{
    io::{self, Read, Write},
    os::{
        fd::OwnedFd,
        unix::{net::UnixStream, process::CommandExt},
    },
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const LIMIT: usize = 64 * 1024;
const MAGIC: &[u8] = b"aswap-policy-v1\0";

// This entry point is deliberately independent of the store and provider CLIs.
// Both ends of the socket are private. EOF (including owner death) ends service.
pub(super) fn serve() -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    output.write_all(MAGIC)?;
    output.write_all(REV.as_bytes())?;
    output.flush()?;
    loop {
        let mut size = [0; 4];
        input.read_exact(&mut size)?;
        let size = u32::from_be_bytes(size) as usize;
        if size > LIMIT {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut frame = vec![0; size];
        input.read_exact(&mut frame)?;
        let request: Decision = serde_json::from_slice(&frame)?;
        output.write_all(&request.evaluate().to_be_bytes())?;
        output.flush()?;
    }
}

pub(super) struct Worker {
    pub child: Child,
    socket: UnixStream,
    pub rev: String,
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Only our unreaped Child handle, never a PID from the registry.
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl Worker {
    pub fn start(path: &Path, revision: String) -> Result<Self> {
        let (socket, peer) = UnixStream::pair().safe("cannot create private policy channel")?;
        let mut command = Command::new(path);
        command
            .arg("__policy-v1")
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::from(OwnedFd::from(
                peer.try_clone().safe("cannot open policy input")?,
            )))
            .stdout(Stdio::from(OwnedFd::from(peer)))
            .stderr(Stdio::null())
            .process_group(0);
        // Mark inherited descriptors close-on-exec, including descriptors passed
        // to aswap by its caller. Preserve the standard library's exec error pipe.
        // SAFETY: only async-signal-safe descriptor operations after fork.
        #[cfg(target_os = "macos")]
        let maximum = unsafe {
            let mut mib = [libc::CTL_KERN, libc::KERN_MAXFILESPERPROC];
            let mut max: libc::c_int = 0;
            let mut len = std::mem::size_of_val(&max);
            if libc::sysctl(
                mib.as_mut_ptr(),
                2,
                (&mut max as *mut libc::c_int).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            ) != 0
                || max < 3
            {
                return Err(crate::Error("cannot isolate policy descriptors"));
            }
            max
        };
        unsafe {
            command.pre_exec(move || {
                #[cfg(target_os = "linux")]
                if libc::syscall(
                    libc::SYS_close_range,
                    3u32,
                    u32::MAX,
                    libc::CLOSE_RANGE_CLOEXEC,
                ) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                #[cfg(target_os = "macos")]
                {
                    for fd in 3..=maximum {
                        if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0
                            && io::Error::last_os_error().raw_os_error() != Some(libc::EBADF)
                        {
                            return Err(io::Error::last_os_error());
                        }
                    }
                }
                Ok(())
            });
        }
        let child = command.spawn().safe("cannot start policy worker")?;
        let mut worker = Self {
            child,
            socket,
            rev: revision,
        };
        let expected = [MAGIC, worker.rev.as_bytes()].concat();
        let mut greeting = vec![0; expected.len()];
        worker
            .read(&mut greeting, Duration::from_secs(1))
            .safe("policy worker unavailable")?;
        if greeting != expected
            || worker
                .ask(&Decision::Sync)
                .is_none_or(|v| !(1..=30).contains(&v))
        {
            return Err(crate::Error("policy worker incompatible"));
        }
        Ok(worker)
    }

    fn read(&mut self, mut bytes: &mut [u8], budget: Duration) -> io::Result<()> {
        let deadline = Instant::now() + budget;
        while !bytes.is_empty() {
            self.socket
                .set_read_timeout(Some(deadline.saturating_duration_since(Instant::now())))?;
            let n = self.socket.read(bytes)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            bytes = &mut bytes[n..];
        }
        Ok(())
    }

    pub fn ask(&mut self, request: &Decision) -> Option<u64> {
        let payload = serde_json::to_vec(request).ok()?;
        if payload.len() > LIMIT {
            return None;
        }
        let budget = Duration::from_millis(50);
        self.socket.set_write_timeout(Some(budget)).ok()?;
        let size = (payload.len() as u32).to_be_bytes();
        let frame = [&size[..], &payload].concat();
        if self.socket.write(&frame).ok()? != frame.len() {
            return None;
        }
        let mut result = [0; 8];
        self.read(&mut result, budget).ok()?;
        Some(u64::from_be_bytes(result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn partial_or_stalled_handshake_does_not_activate() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("fixture");
        // The owner sends nothing until the entire greeting arrives. A shell
        // builtin keeps the partial greeting open even on minimal systems.
        for (script, stalls) in [
            ("printf wrong", false),
            ("printf aswap; IFS= read -r line", true),
        ] {
            fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            let start = Instant::now();
            assert!(Worker::start(&path, "fixture".into()).is_err());
            let elapsed = start.elapsed();
            if stalls {
                assert!(elapsed >= Duration::from_millis(900));
            }
            assert!(elapsed < Duration::from_secs(5));
        }
    }
}
