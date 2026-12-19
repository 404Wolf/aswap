//! The `passthrough` harness: no PTY, for a one-shot call whose input or
//! output is not a terminal. The provider gets plain pipes; its stdout and
//! stderr are copied byte for byte to ours (never merged), and each is fed
//! to its own screen so notices can be classified.
use crate::{
    Harness, HarnessState, LaunchSpec, Liveness, PtyError, Result, WaitErr, clock, keys,
    process::{self, Process},
    pty,
    term::Term,
    tui::liveness,
};
use aswap_core::{Key, MonoTime, Screen};
use std::{
    fs::File,
    io::Write,
    os::fd::{AsFd, OwnedFd},
    process::Stdio,
    time::Duration,
};

const INPUT_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_SLICE_MS: libc::c_int = 50;

/// One output pipe: read end, its screen, where it is copied to.
struct Stream {
    pipe: Option<OwnedFd>,
    term: Term,
    sink: Option<File>,
}
impl Stream {
    /// Reads what is there now; drops the pipe at its end.
    fn drain(&mut self) -> Result<()> {
        let Some(pipe) = &self.pipe else {
            return Ok(());
        };
        let mut buf = [0u8; 16 << 10];
        for _ in 0..64 {
            match pty::read_nonblocking(pipe.as_fd(), &mut buf)? {
                None => return Ok(()),
                Some(0) => {
                    self.pipe = None;
                    return Ok(());
                }
                Some(n) => {
                    self.term.feed_cooked(&buf[..n]);
                    if let Some(sink) = &mut self.sink {
                        sink.write_all(&buf[..n]).map_err(|_| PtyError::Io)?;
                        sink.flush().map_err(|_| PtyError::Io)?;
                    }
                }
            }
        }
        Ok(())
    }
}

/// A provider on plain pipes.
pub struct Passthrough {
    process: Process,
    input: Option<OwnedFd>,
    out: Stream,
    err: Stream,
}

impl Passthrough {
    /// Starts `spec.program` with its output copied to our stdout/stderr.
    pub fn launch(spec: &LaunchSpec) -> Result<Self> {
        let sink = |fd: std::os::fd::BorrowedFd<'_>| {
            fd.try_clone_to_owned()
                .map(File::from)
                .map_err(|_| PtyError::Io)
        };
        let out = sink(std::io::stdout().as_fd())?;
        let err = sink(std::io::stderr().as_fd())?;
        Self::with_sinks(spec, Some(out), Some(err))
    }
    /// Starts it with its stdout and stderr copied to these sinks (or
    /// only read, for `None`).
    pub fn with_sinks(spec: &LaunchSpec, out: Option<File>, err: Option<File>) -> Result<Self> {
        let mut command = spec.command();
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut process = process::spawn(&mut command, process::Terminal::None)?;
        let (stdin, stdout, stderr) = process.take_stdio();
        let nonblocking = |fd: OwnedFd| -> Result<OwnedFd> {
            pty::set_flag(fd.as_fd(), libc::F_GETFL, libc::F_SETFL, libc::O_NONBLOCK)?;
            Ok(fd)
        };
        let [cols, rows] = spec.size;
        let stream = |pipe: Option<OwnedFd>, sink| -> Result<Stream> {
            Ok(Stream {
                pipe: pipe.map(nonblocking).transpose()?,
                term: Term::new(cols, rows, false),
                sink,
            })
        };
        Ok(Self {
            input: stdin.map(OwnedFd::from).map(nonblocking).transpose()?,
            out: stream(stdout.map(OwnedFd::from), out)?,
            err: stream(stderr.map(OwnedFd::from), err)?,
            process,
        })
    }
    pub fn process(&self) -> &Process {
        &self.process
    }
    /// What the provider wrote to stderr, as a screen.
    pub fn stderr_screen(&self) -> Screen {
        self.err.term.screen()
    }
    /// Closes the provider's stdin (end of input).
    pub fn close_input(&mut self) {
        self.input = None;
    }
    /// Whether both output pipes reached their end.
    pub fn output_done(&self) -> bool {
        self.out.pipe.is_none() && self.err.pipe.is_none()
    }
    /// Reads what arrives on either pipe within `timeout_ms`.
    pub fn pump(&mut self, timeout_ms: libc::c_int) -> Result<()> {
        let mut fds = Vec::new();
        for stream in [&self.out, &self.err] {
            if let Some(pipe) = &stream.pipe {
                fds.push((pipe.as_fd(), libc::POLLIN));
            }
        }
        if fds.is_empty() {
            return Ok(());
        }
        let revents = pty::poll(&fds, timeout_ms)?;
        if revents.iter().all(|r| *r == 0) {
            return Ok(());
        }
        self.out.drain()?;
        self.err.drain()
    }
    fn write_input(&mut self, mut bytes: &[u8]) -> Result<()> {
        let deadline = clock::after(INPUT_TIMEOUT);
        while !bytes.is_empty() {
            let Some(input) = &self.input else {
                return Err(PtyError::Io);
            };
            let n = match pty::write_nonblocking(input.as_fd(), bytes) {
                Ok(n) => n,
                // EPIPE: the provider closed its stdin or exited.
                Err(_) => return Err(PtyError::Exited),
            };
            match n {
                Some(n) => bytes = &bytes[n..],
                None => {
                    let left = clock::poll_timeout(deadline);
                    if left == 0 {
                        return Err(PtyError::InputBlocked);
                    }
                    self.pump(left.min(POLL_SLICE_MS))?;
                }
            }
        }
        Ok(())
    }
}

impl Harness for Passthrough {
    fn screen(&self) -> Screen {
        self.out.term.screen()
    }
    fn send(&mut self, keys: &[Key]) -> Result<()> {
        self.write_input(&keys::encode_all(keys, false))
    }
    fn type_text(&mut self, text: &str) -> Result<()> {
        self.write_input(text.as_bytes())
    }
    fn wait(
        &mut self,
        until: &dyn Fn(&Screen) -> bool,
        deadline: MonoTime,
    ) -> Result<Screen, WaitErr> {
        loop {
            let screen = self.screen();
            if until(&screen) {
                return Ok(screen);
            }
            if let Liveness::Exited(exit) = liveness(&self.process) {
                if let Err(e) = self.pump(0) {
                    return Err(WaitErr::Failed(screen, e));
                }
                let last = self.screen();
                if until(&last) {
                    return Ok(last);
                }
                if self.output_done() || last == screen {
                    return Err(WaitErr::Exited(last, exit));
                }
                continue;
            }
            let left = clock::poll_timeout(deadline);
            if left == 0 {
                return Err(WaitErr::Timeout(screen));
            }
            if self.output_done() {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            if let Err(e) = self.pump(left.min(POLL_SLICE_MS)) {
                return Err(WaitErr::Failed(screen, e));
            }
        }
    }
    fn liveness(&mut self) -> Liveness {
        liveness(&self.process)
    }
    fn stop(mut self: Box<Self>, grace: Duration) {
        self.input = None;
        let (out, err) = (&mut self.out, &mut self.err);
        self.process.stop_with(grace, |left| {
            if out.pipe.is_none() && err.pipe.is_none() {
                std::thread::sleep(left);
            } else {
                let _ = out.drain();
                let _ = err.drain();
                std::thread::sleep(left.min(Duration::from_millis(5)));
            }
        });
    }
    fn freeze(&mut self) -> Result<HarnessState> {
        self.process.require_fork_thread()?;
        Err(PtyError::Unsupported)
    }
}
