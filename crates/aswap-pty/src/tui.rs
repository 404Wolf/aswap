//! The PTY harnesses: `tui-pty` (headless) and `interactive-pty`.
use crate::{
    Exit, Harness, HarnessState, LaunchSpec, Liveness, PtyError, Result, WaitErr, clock, keys,
    process::{self, Process},
    pty,
    term::Term,
};
use aswap_core::{Key, MonoTime, Screen};
use std::{
    fs::File,
    io::Write,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    process::Stdio,
    time::Duration,
};

/// How long input may wait for a provider that does not read it.
const INPUT_TIMEOUT: Duration = Duration::from_secs(5);
/// The longest single `poll(2)` while waiting: the leader's exit is
/// rechecked this often (a descendant may keep the terminal open).
const POLL_SLICE_MS: libc::c_int = 50;

/// A provider in a PTY. Headless (`tui-pty`) it answers the provider's
/// terminal queries; interactive (`interactive-pty`) it mirrors output to
/// our stdout and leaves queries to the user's terminal.
pub struct PtyHarness {
    io: Io,
    process: Process,
    kind: &'static str,
}

/// The PTY master side, apart from the process so both can be borrowed.
struct Io {
    master: OwnedFd,
    term: Term,
    mirror: Option<File>,
    /// Bytes owed to the provider (query answers), not yet written.
    outbox: Vec<u8>,
    /// No slave is open any more: all output was read.
    eof: bool,
}

impl PtyHarness {
    /// A headless `tui-pty` harness of `spec.size`.
    pub fn headless(spec: &LaunchSpec) -> Result<Self> {
        Self::launch(spec, "tui-pty", None, spec.size)
    }
    /// An `interactive-pty` harness: the size of our terminal (stdout) if
    /// there is one, else `spec.size`; output mirrored to our stdout.
    pub fn interactive(spec: &LaunchSpec) -> Result<Self> {
        let stdout = std::io::stdout();
        let size = pty::size_of(stdout.as_fd()).map_or(spec.size, |(c, r)| [c, r]);
        let mirror = stdout
            .as_fd()
            .try_clone_to_owned()
            .map_err(|_| PtyError::Io)?;
        Self::launch(spec, "interactive-pty", Some(File::from(mirror)), size)
    }
    /// A PTY harness whose output is mirrored to `mirror` (or not at all):
    /// [`PtyHarness::interactive`] with another sink, for tests and tools.
    pub fn mirrored(spec: &LaunchSpec, mirror: Option<File>) -> Result<Self> {
        Self::launch(spec, "interactive-pty", mirror, spec.size)
    }

    fn launch(
        spec: &LaunchSpec,
        kind: &'static str,
        mirror: Option<File>,
        [cols, rows]: [u16; 2],
    ) -> Result<Self> {
        let pair = pty::open(cols, rows)?;
        let slave = || -> Result<Stdio> {
            Ok(Stdio::from(
                pair.slave.try_clone().map_err(|_| PtyError::PtyOpen)?,
            ))
        };
        let mut command = spec.command();
        command.stdin(slave()?).stdout(slave()?).stderr(slave()?);
        let process = process::spawn(&mut command, process::Terminal::Controlling)?;
        // The command holds slave copies: drop them with ours, so the
        // master reads EOF once the provider's side is all closed.
        drop(command);
        drop(pair.slave);
        let headless = kind == "tui-pty";
        Ok(Self {
            io: Io {
                master: pair.master,
                term: Term::new(cols, rows, headless),
                mirror,
                outbox: Vec::new(),
                eof: false,
            },
            process,
            kind,
        })
    }

    /// `tui-pty` or `interactive-pty`.
    pub fn kind(&self) -> &'static str {
        self.kind
    }
    /// The process (pid, process group, forking thread).
    pub fn process(&self) -> &Process {
        &self.process
    }
    /// The PTY master, for an event loop's `poll(2)` (readable: call
    /// [`PtyHarness::pump`]).
    pub fn master(&self) -> BorrowedFd<'_> {
        self.io.master.as_fd()
    }
    /// Reads the output available within `timeout_ms` into the screen (and
    /// the mirror). Returns false once all output was read (EOF).
    pub fn pump(&mut self, timeout_ms: libc::c_int) -> Result<bool> {
        self.io.pump(timeout_ms)?;
        Ok(!self.io.eof)
    }
    /// Writes raw input (the user's keystrokes), waiting up to 5 s for the
    /// provider to take it while reading its output.
    pub fn write_raw(&mut self, bytes: &[u8]) -> Result<()> {
        self.io.outbox.extend_from_slice(bytes);
        self.io.flush(clock::after(INPUT_TIMEOUT))
    }
    /// Resizes the terminal and the screen; the provider gets `SIGWINCH`.
    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<()> {
        pty::resize(self.io.master.as_fd(), cols, rows)?;
        self.io.term.resize(cols, rows);
        Ok(())
    }
}

impl Io {
    /// Reads what arrives within `timeout_ms`; answers queries.
    fn pump(&mut self, timeout_ms: libc::c_int) -> Result<()> {
        if self.eof {
            return Ok(());
        }
        let revents = pty::poll(&[(self.master.as_fd(), libc::POLLIN)], timeout_ms)?;
        if revents[0] == 0 {
            return Ok(());
        }
        let mut buf = [0u8; 16 << 10];
        // Bounded: a provider writing without pause still lets us return.
        for _ in 0..64 {
            match pty::read_nonblocking(self.master.as_fd(), &mut buf)? {
                None => break,
                Some(0) => {
                    self.eof = true;
                    break;
                }
                Some(n) => {
                    self.term.feed(&buf[..n]);
                    if let Some(mirror) = &mut self.mirror {
                        mirror.write_all(&buf[..n]).map_err(|_| PtyError::Io)?;
                        mirror.flush().map_err(|_| PtyError::Io)?;
                    }
                }
            }
        }
        self.outbox.extend(self.term.take_replies());
        self.try_write()
    }
    /// Writes what the master takes now.
    fn try_write(&mut self) -> Result<()> {
        while !self.outbox.is_empty() && !self.eof {
            match pty::write_nonblocking(self.master.as_fd(), &self.outbox)? {
                Some(n) => drop(self.outbox.drain(..n)),
                None => break,
            }
        }
        Ok(())
    }
    /// Writes all owed input by `deadline`, reading output meanwhile (a
    /// provider blocked on a full output buffer reads no input).
    fn flush(&mut self, deadline: MonoTime) -> Result<()> {
        loop {
            self.try_write()?;
            if self.outbox.is_empty() {
                return Ok(());
            }
            if self.eof {
                return Err(PtyError::Exited);
            }
            let left = clock::poll_timeout(deadline);
            if left == 0 {
                return Err(PtyError::InputBlocked);
            }
            let revents = pty::poll(
                &[(self.master.as_fd(), libc::POLLIN | libc::POLLOUT)],
                left.min(POLL_SLICE_MS),
            )?;
            if revents[0] & (libc::POLLIN | libc::POLLHUP) != 0 {
                self.pump(0)?;
            }
        }
    }
}

/// Liveness from the non-reaping probe.
pub(crate) fn liveness(process: &Process) -> Liveness {
    match process.exited() {
        Ok(None) => Liveness::Running,
        Ok(Some(exit)) => Liveness::Exited(exit),
        // Not waitable: someone else reaped it (never us before stop).
        Err(_) => Liveness::Exited(Exit::Code(-1)),
    }
}

impl Harness for PtyHarness {
    fn screen(&self) -> Screen {
        self.io.term.screen()
    }
    fn send(&mut self, keys: &[Key]) -> Result<()> {
        let bytes = keys::encode_all(keys, self.io.term.application_cursor());
        self.write_raw(&bytes)
    }
    fn type_text(&mut self, text: &str) -> Result<()> {
        self.write_raw(text.as_bytes())
    }
    fn wait(
        &mut self,
        until: &dyn Fn(&Screen) -> bool,
        deadline: MonoTime,
    ) -> Result<Screen, WaitErr> {
        loop {
            let screen = self.io.term.screen();
            if until(&screen) {
                return Ok(screen);
            }
            if let Liveness::Exited(exit) = liveness(&self.process) {
                // Read what is left before reporting the exit.
                if let Err(e) = self.io.pump(0) {
                    return Err(WaitErr::Failed(screen, e));
                }
                let last = self.io.term.screen();
                if until(&last) {
                    return Ok(last);
                }
                if self.io.eof || last == screen {
                    return Err(WaitErr::Exited(last, exit));
                }
                continue;
            }
            let left = clock::poll_timeout(deadline);
            if left == 0 {
                return Err(WaitErr::Timeout(screen));
            }
            if self.io.eof {
                // All output read, the leader not yet seen exiting.
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            if let Err(e) = self.io.pump(left.min(POLL_SLICE_MS)) {
                return Err(WaitErr::Failed(screen, e));
            }
        }
    }
    fn liveness(&mut self) -> Liveness {
        liveness(&self.process)
    }
    fn stop(mut self: Box<Self>, grace: Duration) {
        let io = &mut self.io;
        self.process.stop_with(grace, |left| {
            let ms = libc::c_int::try_from(left.as_millis()).unwrap_or(POLL_SLICE_MS);
            if io.eof || io.pump(ms).is_err() {
                std::thread::sleep(left);
            }
        });
    }
    fn freeze(&mut self) -> Result<HarnessState> {
        self.process.require_fork_thread()?;
        Err(PtyError::Unsupported)
    }
}
