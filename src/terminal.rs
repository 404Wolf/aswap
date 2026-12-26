//! A Linux PTY keeps the provider's interactive UI intact during supervision.
//! A one-shot call from a script runs without one (see [`Terminal::passthrough`]).
use crate::{Error, Result, Safe};
use std::{
    fs::File,
    io::{self, IsTerminal, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::process::CommandExt,
    },
    process::{Child, Command},
};

struct Interrupt {
    flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    registrations: Vec<signal_hook::SigId>,
}
impl Interrupt {
    fn new() -> Result<Self> {
        let mut interrupt = Self {
            flag: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            registrations: Vec::new(),
        };
        for signal in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT] {
            interrupt.registrations.push(
                signal_hook::flag::register(signal, interrupt.flag.clone())
                    .safe("cannot register terminal cleanup")?,
            );
        }
        Ok(interrupt)
    }
}
impl Drop for Interrupt {
    fn drop(&mut self) {
        for registration in self.registrations.drain(..) {
            signal_hook::low_level::unregister(registration);
        }
    }
}
pub struct Terminal {
    interrupt: Interrupt,
    master: File,
    slave: File,
    /// Set for a pass-through terminal (no PTY in between): `master` and
    /// `slave` are then unused placeholders.
    pass: Option<Pass>,
    original: Option<libc::termios>,
    input_open: bool,
    started: bool,
    childless: bool,
    diagnostics: Diagnostics,
    /// A Codex terminal matches only Codex's own limit notices (see
    /// `diagnostic_line`); Claude's rules would misread its tool output.
    pub codex: bool,
    /// An agy terminal matches only agy's quota notices.
    pub agy: bool,
    last_input: Option<std::time::Instant>,
    pub auth_expired: bool,
    screen_auth: bool,
    pub model_unsupported: bool,
    /// While set, login errors in the output are held in `held_auth` (with
    /// the time each was read) rather than counted: the provider may be
    /// redrawing a resumed conversation, not reporting a live failure.
    pub quiet_auth: bool,
    pub held_auth: Vec<std::time::Instant>,
    /// The terminal's size (rows, columns), for the screen model.
    size: (u16, u16),
}

/// A one-shot call's plain streams: its stdout and stderr are pipes copied
/// raw to ours, and piped input, read whole before the first launch, is
/// written to each launch (so a re-run gets it too).
struct Pass {
    /// Piped input (none: stdin is a terminal, inherited).
    input: Option<SharedInput>,
    /// Whether the reader of our stdin has started (with the first launch).
    streaming: bool,
    out: Option<std::process::ChildStdout>,
    err: Option<std::process::ChildStderr>,
    /// stderr's own scanner: rows of the two streams never mix.
    err_diagnostics: Diagnostics,
    /// Whether this launch wrote anything to stdout.
    wrote: bool,
}
/// Piped input a pass-through call keeps for a re-run, at most.
const PASS_INPUT_MAX: usize = 16 << 20;
/// Piped input as it arrives: streamed to the first launch while it runs,
/// and kept (up to PASS_INPUT_MAX) so a re-run can get it whole.
#[derive(Default)]
struct Input {
    kept: Vec<u8>,
    /// Our stdin reached its end.
    ended: bool,
    /// More arrived than is kept: a re-run can't have it all.
    over: bool,
}
type SharedInput = std::sync::Arc<(std::sync::Mutex<Input>, std::sync::Condvar)>;
/// How long a re-run decision waits for piped input to end (the caller's
/// writer may close it a moment after the provider exits).
const INPUT_END_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
/// After the provider exits, how long its output is read at most: a child
/// it left that keeps writing never holds the call open.
const PASS_DRAIN_MAX: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct InputActivity {
    pub(crate) last_forwarded: Option<std::time::Instant>,
    pub(crate) waiting: bool,
}

/// macOS declares the request narrower than `ioctl` takes it.
#[allow(clippy::unnecessary_cast)]
const TIOCSCTTY: libc::c_ulong = libc::TIOCSCTTY as libc::c_ulong;

impl Terminal {
    /// Whether the supervisor was asked to stop (SIGTERM, SIGHUP, SIGINT,
    /// SIGQUIT) while this terminal is up.
    pub fn interrupted(&self) -> bool {
        self.interrupt
            .flag
            .load(std::sync::atomic::Ordering::SeqCst)
    }
    /// Whether the last limit notice is in the session's final screen (its
    /// last rows of output), not text further up.
    pub fn notice_in_final_screen(&self) -> bool {
        self.diagnostics.notice_in_final_screen()
    }
    /// After the provider exited: whether the user pressed Ctrl-C since (the
    /// raw terminal delivers it as a byte, not a signal). Reads, and drops,
    /// what was typed meanwhile; nobody else reads it now.
    pub fn user_interrupted(&self) -> bool {
        if !self.input_open {
            return false;
        }
        let mut poll = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd, no wait.
        if unsafe { libc::poll(&mut poll, 1, 0) } <= 0 {
            return false;
        }
        let mut buf = [0u8; 256];
        // SAFETY: reads into a buffer of its length.
        let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
        n > 0 && buf[..n as usize].contains(&3)
    }
    pub fn open() -> Result<Self> {
        let interrupt = Interrupt::new()?;
        let mut master = -1;
        let mut slave = -1;
        // SAFETY: openpty initializes both descriptors; optional arguments are null.
        if unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                // Linux takes these as const and macOS as mut pointers.
                std::ptr::null_mut::<libc::termios>(),
                std::ptr::null_mut::<libc::winsize>(),
            )
        } != 0
        {
            return Err(Error("cannot create provider terminal"));
        }
        // SAFETY: these are distinct, newly opened descriptors owned by this object.
        let master = unsafe { File::from_raw_fd(master) };
        let slave = unsafe { File::from_raw_fd(slave) };
        let original = if io::stdin().is_terminal() {
            let mut attrs = std::mem::MaybeUninit::<libc::termios>::uninit();
            // SAFETY: tcgetattr writes the termios struct on success.
            if unsafe { libc::tcgetattr(0, attrs.as_mut_ptr()) } != 0 {
                return Err(Error("cannot read terminal mode"));
            }
            // SAFETY: the successful tcgetattr initialized attrs.
            let original = unsafe { attrs.assume_init() };
            let mut raw = original;
            // SAFETY: raw is a valid initialized termios value.
            unsafe {
                libc::cfmakeraw(&mut raw);
            }
            // SAFETY: valid termios and the current stdin terminal descriptor.
            if unsafe { libc::tcsetattr(0, libc::TCSANOW, &raw) } != 0 {
                return Err(Error("cannot configure terminal mode"));
            }
            Some(original)
        } else {
            None
        };
        Ok(Self {
            interrupt,
            master,
            slave,
            pass: None,
            original,
            input_open: true,
            started: false,
            childless: true,
            diagnostics: Diagnostics::default(),
            codex: false,
            agy: false,
            last_input: None,
            auth_expired: false,
            screen_auth: false,
            model_unsupported: false,
            quiet_auth: false,
            held_auth: Vec::new(),
            size: (24, 80),
        })
    }
    /// A terminal without a PTY, for a one-shot call whose input or output
    /// isn't a terminal: the provider gets plain pipes, its output reaches
    /// ours byte for byte (nothing echoed, translated or merged), and both
    /// streams are scanned for notices. Piped input is streamed to the
    /// first launch as it arrives (an open, silent stdin never holds the
    /// launch back) and kept for a re-run; a terminal one is inherited.
    pub fn passthrough() -> Result<Self> {
        let interrupt = Interrupt::new()?;
        let input = (!io::stdin().is_terminal()).then(SharedInput::default);
        let placeholder = || File::open("/dev/null").safe("cannot open /dev/null");
        Ok(Self {
            interrupt,
            master: placeholder()?,
            slave: placeholder()?,
            pass: Some(Pass {
                input,
                streaming: false,
                out: None,
                err: None,
                err_diagnostics: Diagnostics::default(),
                wrote: false,
            }),
            original: None,
            input_open: false,
            started: false,
            childless: true,
            diagnostics: Diagnostics::default(),
            codex: false,
            agy: false,
            last_input: None,
            auth_expired: false,
            screen_auth: false,
            model_unsupported: false,
            quiet_auth: false,
            held_auth: Vec::new(),
            size: (24, 80),
        })
    }
    /// Whether this is a pass-through terminal (no PTY).
    pub fn is_passthrough(&self) -> bool {
        self.pass.is_some()
    }
    /// Pass-through: whether the call may run again on another account:
    /// it wrote no answer, and its input (if piped) ended and was all kept.
    pub fn may_rerun(&self) -> bool {
        let Some(pass) = &self.pass else {
            return false;
        };
        if pass.wrote {
            return false;
        }
        let Some(input) = &pass.input else {
            return true;
        };
        let (state, ended) = &**input;
        let Ok(state) = state.lock() else {
            return false;
        };
        let Ok((state, _)) = ended.wait_timeout_while(state, INPUT_END_WAIT, |s| !s.ended) else {
            return false;
        };
        state.ended && !state.over
    }
    fn spawn_pass(&mut self, command: &mut Command) -> Result<Child> {
        let input = self.pass.as_ref().and_then(|p| p.input.clone());
        command
            .stdin(if input.is_some() {
                std::process::Stdio::piped()
            } else {
                std::process::Stdio::inherit()
            })
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // Its own process group, so stopping the call TERMs agy and its
        // children together (runner::Running), then kills what's left. Not
        // with a terminal stdin: agy must stay in the terminal's foreground
        // group to read it (another group is stopped by SIGTTIN), and the
        // terminal's Ctrl-C reaches it there.
        if input.is_some() {
            command.process_group(0);
        }
        let fresh = |old: &mut Diagnostics, codex, agy| Diagnostics {
            codex,
            agy,
            agy_errors: std::mem::take(&mut old.agy_errors),
            ..Diagnostics::default()
        };
        self.diagnostics = fresh(&mut self.diagnostics, self.codex, self.agy);
        self.last_input = None;
        self.auth_expired = false;
        self.screen_auth = false;
        self.model_unsupported = false;
        self.quiet_auth = false;
        self.held_auth.clear();
        let mut child = command.spawn().safe("cannot launch provider")?;
        let (codex, agy) = (self.codex, self.agy);
        let pass = self.pass.as_mut().expect("pass-through terminal");
        pass.err_diagnostics = fresh(&mut pass.err_diagnostics, codex, agy);
        if let (Some(input), Some(stdin)) = (input, child.stdin.take()) {
            if pass.streaming {
                // A re-run (only once the input ended and was all kept).
                let kept = input.0.lock().map(|s| s.kept.clone()).unwrap_or_default();
                let mut stdin = stdin;
                std::thread::spawn(move || {
                    let _ = stdin.write_all(&kept);
                });
            } else {
                pass.streaming = true;
                stream_input(input, stdin);
            }
        }
        pass.out = child.stdout.take();
        pass.err = child.stderr.take();
        pass.wrote = false;
        self.started = true;
        self.childless = false;
        Ok(child)
    }
    /// Pass-through: copy what the provider wrote to our own stdout and
    /// stderr as it is, and scan it. The second result tells whether
    /// anything was read.
    fn pump_pass(&mut self, wait_ms: i32) -> Result<(ScreenLimits, bool)> {
        if self
            .interrupt
            .flag
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Err(Error("provider session interrupted"));
        }
        let pass = self.pass.as_mut().expect("pass-through terminal");
        let mut fds = [
            libc::pollfd {
                fd: pass.out.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: pass.err.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        if fds.iter().all(|fd| fd.fd < 0) {
            if wait_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(wait_ms as u64));
            }
            return Ok((ScreenLimits::default(), false));
        }
        // SAFETY: fds points to two initialized pollfd structs for this call.
        let count = unsafe { libc::poll(fds.as_mut_ptr(), 2, wait_ms) };
        if count < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                return Ok((ScreenLimits::default(), true));
            }
            return Err(Error("provider output polling failed"));
        }
        let mut buffer = [0u8; 8192];
        let mut limited = ScreenLimits::default();
        let mut more_output = false;
        for (index, fd) in fds.iter().enumerate() {
            if fd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) == 0 {
                continue;
            }
            let pass = self.pass.as_mut().expect("pass-through terminal");
            let read = if index == 0 {
                pass.out.as_mut().map(|p| p.read(&mut buffer))
            } else {
                pass.err.as_mut().map(|p| p.read(&mut buffer))
            };
            let n = match read {
                Some(Ok(n)) => n,
                Some(Err(e)) if e.kind() == io::ErrorKind::Interrupted => {
                    more_output = true;
                    continue;
                }
                Some(Err(_)) => return Err(Error("cannot read provider output")),
                None => continue,
            };
            if n == 0 {
                if index == 0 {
                    pass.out = None;
                } else {
                    pass.err = None;
                }
                continue;
            }
            more_output = true;
            let signals = if index == 0 {
                pass.wrote = true;
                let mut stdout = io::stdout().lock();
                stdout
                    .write_all(&buffer[..n])
                    .safe("cannot forward provider output")?;
                stdout.flush().safe("cannot flush provider output")?;
                self.diagnostics.feed(&buffer[..n])
            } else {
                let mut stderr = io::stderr().lock();
                stderr
                    .write_all(&buffer[..n])
                    .safe("cannot forward provider output")?;
                stderr.flush().safe("cannot flush provider output")?;
                pass.err_diagnostics.feed(&buffer[..n])
            };
            limited.merge(self.apply_signals(signals));
        }
        Ok((limited, more_output))
    }
    pub fn spawn(&mut self, command: &mut Command) -> Result<Child> {
        if self.pass.is_some() {
            return self.spawn_pass(command);
        }
        for file in [&self.master, &self.slave] {
            // SAFETY: descriptors are open; prevents retaining the master in exec.
            unsafe {
                libc::fcntl(file.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
            }
        }
        command
            .stdin(self.slave.try_clone().safe("cannot clone terminal")?)
            .stdout(self.slave.try_clone().safe("cannot clone terminal")?)
            .stderr(self.slave.try_clone().safe("cannot clone terminal")?);
        // SAFETY: only async-signal-safe syscalls run between fork and exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, TIOCSCTTY, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        self.resize();
        self.diagnostics.reset_screen(self.size);
        if self.started {
            // Preparation/commit can take time after the last wait pump.
            // Drain outer input at the relaunch boundary, including a TTY,
            // and clear bytes forwarded before the previous exit was seen.
            self.childless = true;
            self.wait_for_restart(0)?;
            while self.input_open {
                let mut input = libc::pollfd {
                    fd: 0,
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: a single initialized descriptor, with no wait.
                let ready = unsafe { libc::poll(&mut input, 1, 0) };
                if ready < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(Error("cannot drain terminal input before resume"));
                }
                if ready == 0 {
                    break;
                }
                self.wait_for_restart(0)?;
            }
            // SAFETY: the private slave remains open while no provider runs.
            if unsafe { libc::tcflush(self.slave.as_raw_fd(), libc::TCIFLUSH) } != 0 {
                return Err(Error("cannot clear provider input before resume"));
            }
        }
        self.diagnostics = Diagnostics {
            codex: self.codex,
            agy: self.agy,
            agy_errors: std::mem::take(&mut self.diagnostics.agy_errors),
            ..Diagnostics::default()
        };
        self.last_input = None;
        self.auth_expired = false;
        self.screen_auth = false;
        self.model_unsupported = false;
        self.quiet_auth = false;
        self.held_auth.clear();
        let child = command.spawn().safe("cannot launch provider in terminal")?;
        self.started = true;
        self.childless = false;
        Ok(child)
    }
    pub fn discard_piped_input(&mut self) {
        if self.pass.is_none() && !io::stdin().is_terminal() {
            self.input_open = false;
        }
    }
    fn resize(&mut self) {
        let mut size = std::mem::MaybeUninit::<libc::winsize>::uninit();
        // SAFETY: ioctl initializes size only on success; the subsequent call
        // reads it only in that branch. No signal handler or global state needed.
        unsafe {
            if libc::ioctl(1, libc::TIOCGWINSZ, size.as_mut_ptr()) == 0 {
                libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, size.as_ptr());
                let size = size.assume_init();
                if size.ws_row > 0 && size.ws_col > 0 {
                    self.size = (size.ws_row, size.ws_col);
                }
            }
        }
        if let Some(parser) = &mut self.diagnostics.screen {
            parser.set_size(nonzero(self.size.0), nonzero(self.size.1));
        }
    }
    /// Forward terminal I/O and inspect a bounded trailing slice for limit errors.
    pub fn pump(&mut self, wait_ms: i32) -> Result<bool> {
        if self.pass.is_some() {
            return self.pump_pass(wait_ms).map(|(limits, _)| limits.any());
        }
        self.pump_inner(wait_ms, !self.childless, None)
            .map(|(limits, _)| limits.any())
    }
    /// Recheck liveness after polling and before forwarding newly read input:
    /// the child can exit while poll waits for a keystroke.
    pub fn pump_child(&mut self, wait_ms: i32, child: &mut Child) -> Result<bool> {
        self.pump_child_signals(wait_ms, child)
            .map(ScreenLimits::any)
    }
    pub(crate) fn pump_child_signals(
        &mut self,
        wait_ms: i32,
        child: &mut Child,
    ) -> Result<ScreenLimits> {
        let mut limits = if self.pass.is_some() {
            self.pump_pass(wait_ms)?.0
        } else {
            self.pump_inner(wait_ms, !self.childless, Some(child))
                .map(|(limits, _)| limits)?
        };
        let (settled, third_party) = self.diagnostics.agy_settle(AGY_ID_WAIT);
        limits.notice |= settled;
        limits.agy_third_party |= third_party;
        if let Some(pass) = &mut self.pass {
            let (settled, third_party) = pass.err_diagnostics.agy_settle(AGY_ID_WAIT);
            limits.notice |= settled;
            limits.agy_third_party |= third_party;
        }
        Ok(limits)
    }
    pub fn child_exited(&mut self) -> Result<bool> {
        self.child_exit_signals().map(ScreenLimits::any)
    }
    pub(crate) fn child_exit_signals(&mut self) -> Result<ScreenLimits> {
        self.childless = true;
        let mut limits = ScreenLimits::default();
        if self.pass.is_some() {
            // Read the pipes to their end: the whole answer reaches the
            // caller. A descendant that keeps one open is given 2 s.
            let started = std::time::Instant::now();
            let quiet = started + std::time::Duration::from_secs(2);
            loop {
                let (observed, more_output) = self.pump_pass(50)?;
                limits.merge(observed);
                let pass = self.pass.as_ref().expect("pass-through terminal");
                let open = pass.out.is_some() || pass.err.is_some();
                let now = std::time::Instant::now();
                if !open
                    || (!more_output && now >= quiet)
                    || now.duration_since(started) >= PASS_DRAIN_MAX
                {
                    break;
                }
            }
            let signals = self.diagnostics.finish();
            limits.merge(self.apply_signals(signals));
            let signals = self
                .pass
                .as_mut()
                .expect("pass-through terminal")
                .err_diagnostics
                .finish();
            limits.merge(self.apply_signals(signals));
            return Ok(limits);
        }
        // The slave stays open for reuse. Drain queued output before treating
        // the final unterminated row as complete. Bound the drain in case a
        // descendant still holds the slave and keeps writing after child exit.
        for _ in 0..16 {
            let (observed, more_output) = self.pump_inner(0, false, None)?;
            limits.merge(observed);
            if !more_output {
                let signals = self.diagnostics.finish();
                limits.merge(self.apply_signals(signals));
                break;
            }
        }
        Ok(limits)
    }
    /// Keep cancellation responsive while no provider exists. Typed input
    /// must not queue up in the PTY and replay when the session resumes.
    pub fn wait_for_restart(&mut self, wait_ms: i32) -> Result<()> {
        self.childless = true;
        if self.pass.is_some() {
            return self.pump_pass(wait_ms).map(|_| ());
        }
        self.pump_inner(wait_ms, false, None).map(|_| ())
    }

    pub(crate) fn input_activity(&self) -> InputActivity {
        if self.pass.is_some() {
            return InputActivity::default();
        }
        let mut input = libc::pollfd {
            fd: if self.input_open { 0 } else { -1 },
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one initialized pollfd and no wait.
        let ready = unsafe { libc::poll(&mut input, 1, 0) };
        InputActivity {
            last_forwarded: self.last_input,
            waiting: ready < 0 || input.revents & libc::POLLIN != 0,
        }
    }

    /// Inject a prompt into a live interactive PTY child using bracketed paste
    /// followed by Enter (CR). Used for `agy` after `presence/<id>.lock` proves
    /// the resumed conversation has loaded, avoiding the `--prompt-interactive`
    /// startup race that opens a fresh trajectory.
    pub(crate) fn write_prompt(&mut self, prompt: &str) -> Result<()> {
        if self.pass.is_some() || self.childless || prompt.is_empty() {
            return Ok(());
        }
        // Strip bracketed-paste markers so prompt text cannot break out.
        let clean = prompt.replace("\x1b[200~", "").replace("\x1b[201~", "");
        let payload = format!("\x1b[200~{clean}\x1b[201~");
        self.master
            .write_all(payload.as_bytes())
            .safe("cannot write resume prompt to provider terminal")?;
        self.master
            .flush()
            .safe("cannot flush resume prompt to provider terminal")?;
        std::thread::sleep(std::time::Duration::from_millis(80));
        self.master
            .write_all(b"\r")
            .safe("cannot submit resume prompt to provider terminal")?;
        self.master
            .flush()
            .safe("cannot flush resume prompt submit")?;
        Ok(())
    }

    // The second result indicates that the PTY may still have output to read.
    fn pump_inner(
        &mut self,
        wait_ms: i32,
        mut forward_input: bool,
        child: Option<&mut Child>,
    ) -> Result<(ScreenLimits, bool)> {
        if self
            .interrupt
            .flag
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Err(Error("provider session interrupted"));
        }
        self.resize();
        let mut fds = [
            libc::pollfd {
                fd: self.master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: if self.input_open { 0 } else { -1 },
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: fds points to two initialized pollfd structs for this call.
        let count = unsafe { libc::poll(fds.as_mut_ptr(), 2, wait_ms) };
        if count < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                return Ok((ScreenLimits::default(), true));
            }
            return Err(Error("provider terminal polling failed"));
        }
        let mut buffer = [0u8; 8192];
        if fds[1].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            let n = io::stdin()
                .read(&mut buffer)
                .safe("cannot read terminal input")?;
            if let Some(child) = child
                && child.try_wait().safe("cannot wait for provider")?.is_some()
            {
                self.childless = true;
                forward_input = false;
            }
            if n == 0 {
                self.input_open = false;
            } else if forward_input {
                self.master
                    .write_all(&buffer[..n])
                    .safe("cannot forward terminal input")?;
                self.last_input = Some(std::time::Instant::now());
            } else if buffer[..n].iter().any(|byte| matches!(byte, 3 | 4)) {
                return Err(Error("provider session interrupted"));
            }
        }
        let mut limited = ScreenLimits::default();
        let mut more_output = false;
        if fds[0].revents & libc::POLLIN != 0 {
            match self.master.read(&mut buffer) {
                Ok(n) => {
                    let mut stdout = io::stdout().lock();
                    stdout
                        .write_all(&buffer[..n])
                        .safe("cannot forward provider output")?;
                    stdout.flush().safe("cannot flush provider output")?;
                    self.diagnostics.render(&buffer[..n], self.size);
                    let signals = self.diagnostics.feed(&buffer[..n]);
                    limited = self.apply_signals(signals);
                    more_output = n != 0;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => more_output = true,
                Err(e) if e.raw_os_error() == Some(libc::EIO) => {}
                Err(_) => return Err(Error("cannot read provider terminal")),
            }
        }
        Ok((limited, more_output))
    }

    pub fn take_screen_auth(&mut self) -> bool {
        std::mem::take(&mut self.screen_auth)
    }

    pub(crate) fn mark_screen_auth(&mut self) {
        self.auth_expired = true;
        self.screen_auth = true;
    }

    fn apply_signals(&mut self, (limits, auth, model): (ScreenLimits, bool, bool)) -> ScreenLimits {
        if auth && self.quiet_auth {
            self.held_auth.push(std::time::Instant::now());
        } else if auth {
            self.mark_screen_auth();
        }
        self.model_unsupported |= model;
        limits
    }
}
/// Copy our stdin to the first launch's stdin as it arrives, keeping up to
/// PASS_INPUT_MAX of it for a re-run. A thread of its own: a read waiting on
/// a silent stdin never holds the supervisor (its signals, its pumps) up.
fn stream_input(input: SharedInput, stdin: std::process::ChildStdin) {
    std::thread::spawn(move || {
        let mut child = Some(stdin);
        let mut buffer = vec![0u8; 64 << 10];
        let mut ours = io::stdin();
        loop {
            let n = match ours.read(&mut buffer) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => 0,
            };
            {
                let (state, ended) = &*input;
                let Ok(mut state) = state.lock() else { return };
                if n == 0 {
                    state.ended = true;
                    ended.notify_all();
                } else if !state.over && state.kept.len() + n <= PASS_INPUT_MAX {
                    state.kept.extend_from_slice(&buffer[..n]);
                } else {
                    state.over = true;
                    state.kept = Vec::new();
                }
            }
            if n == 0 {
                return;
            }
            // A provider that stopped reading (or exited) gets no more;
            // the rest is still kept for a re-run.
            if child
                .as_mut()
                .is_some_and(|c| c.write_all(&buffer[..n]).is_err())
            {
                child = None;
            }
        }
    });
}
impl Drop for Terminal {
    fn drop(&mut self) {
        if let Some(original) = self.original {
            // SAFETY: original was captured from this stdin before raw mode.
            unsafe {
                libc::tcsetattr(0, libc::TCSANOW, &original);
            }
        }
    }
}
// Match provider diagnostic lines, never arbitrary prose in a restored
// conversation. Escape state survives PTY reads (including split CSI codes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ScreenLimits {
    pub(crate) notice: bool,
    pub(crate) agy_third_party: bool,
    pub(crate) claude_compaction: bool,
    pub(crate) claude_menu: bool,
}
impl ScreenLimits {
    pub(crate) fn any(self) -> bool {
        self.notice || self.claude_compaction || self.claude_menu
    }

    pub(crate) fn merge(&mut self, next: Self) {
        self.notice |= next.notice;
        self.agy_third_party |= next.agy_third_party;
        self.claude_compaction |= next.claude_compaction;
        self.claude_menu |= next.claude_menu;
    }
}

#[derive(Default)]
struct Diagnostics {
    line: Vec<u8>,
    escape: u8,
    truncated: bool,
    menu_header: bool,
    codex: bool,
    agy: bool,
    /// Codex: the rows of a marked diagnostic so far, whitespace removed,
    /// and how many rows that is (see `codex_notice`).
    codex_rows: Option<(String, u8)>,
    /// Claude: accumulated lines of a `∷` / `⎿`-marked notice (or a wrapped
    /// interactive login-expired prompt) across narrow-terminal wraps.
    claude_notice: Option<(String, u8)>,
    /// CSI parameter bytes accumulated while inside a `CSI ...` sequence, plus
    /// the last absolute cursor `(row, col)` (`H`/`f`) seen for consecutive-row
    /// wrap tracking.
    csi_params: Vec<u8>,
    last_csi_pos: Option<(u16, u16)>,
    /// The last limit notice's text (whitespace removed), if any.
    notice_text: Option<String>,
    /// agy: rows read since a quota notice whose "Error ID" row is still
    /// to come (the notice counts once it is known not to be a redraw), and
    /// whether it was specifically a third-party quota notice.
    agy_pending: Option<(u8, std::time::Instant, bool)>,
    /// agy: the error ids of the quota notices this run has shown, kept
    /// across its relaunches: a resumed conversation redraws its old ones.
    agy_errors: std::collections::BTreeSet<String>,
    /// The rendered screen (what the user sees), to tell whether a notice
    /// is still in the final screen: not erased, not scrolled far up.
    screen: Option<vt100::Parser>,
}
impl Diagnostics {
    fn feed(&mut self, bytes: &[u8]) -> (ScreenLimits, bool, bool) {
        let mut signals = (ScreenLimits::default(), false, false);
        for &byte in bytes {
            match self.escape {
                1 => {
                    self.escape = match byte {
                        b'[' => {
                            self.csi_params.clear();
                            2
                        }
                        b']' => 3,
                        _ => 0,
                    };
                    continue;
                }
                2 => {
                    if (0x40..=0x7e).contains(&byte) {
                        self.escape = 0;
                        // Cursor positioning or display clear ends the buffered
                        // row so adjacent TUI widgets do not concatenate. On a
                        // display clear (`J`) or non-consecutive cursor jump
                        // (`H`/`f`), also clear any pending multi-row Claude
                        // notice so unrelated widgets are never spliced, while
                        // preserving consecutive `row -> row + 1` wraps.
                        if matches!(byte, b'H' | b'f' | b'J') {
                            if !self.line.is_empty() {
                                self.finish_row(&mut signals);
                            }
                            if byte == b'J' {
                                self.claude_notice = None;
                                self.last_csi_pos = None;
                            } else {
                                let pos = parse_csi_pos(&self.csi_params);
                                // Only preserve a pending Claude wrap across
                                // consecutive rows whose continuation starts
                                // near the same column (not an unrelated widget
                                // placed far to the right).
                                let consecutive = matches!(
                                    (self.last_csi_pos, pos),
                                    (Some((pr, pc)), Some((nr, nc)))
                                        if nr == pr.saturating_add(1) && nc.abs_diff(pc) <= 4
                                );
                                if !consecutive {
                                    self.claude_notice = None;
                                }
                                self.last_csi_pos = pos;
                            }
                        }
                        self.csi_params.clear();
                    } else if self.csi_params.len() < 32 {
                        self.csi_params.push(byte);
                    }
                    continue;
                }
                3 => {
                    if byte == 7 {
                        self.escape = 0;
                    } else if byte == 0x1b {
                        self.escape = 4;
                    }
                    continue;
                }
                4 => {
                    self.escape = if byte == b'\\' { 0 } else { 3 };
                    continue;
                }
                _ => {}
            }
            match byte {
                0x1b => self.escape = 1,
                b'\n' | b'\r' => {
                    self.finish_row(&mut signals);
                }
                _ => {
                    // Preserve UTF-8 bytes until the diagnostic is inspected.
                    // A longer row (a terminal-wrapped one) keeps its start.
                    if self.line.len() < 4096 {
                        self.line.push(byte);
                    } else {
                        self.truncated = true;
                    }
                }
            }
        }
        signals
    }

    fn finish(&mut self) -> (ScreenLimits, bool, bool) {
        let mut signals = (ScreenLimits::default(), false, false);
        self.finish_row(&mut signals);
        // An agy notice whose error id never came counts as it is.
        if let Some((_, _, third_party)) = self.agy_pending.take() {
            signals.0.notice = true;
            signals.0.agy_third_party |= third_party;
        }
        signals
    }

    fn finish_row(&mut self, signals: &mut (ScreenLimits, bool, bool)) {
        let text = squash(&normalize(&self.line));
        let mut row = (ScreenLimits::default(), false, false);
        self.finish_row_inner(&mut row);
        if self.agy {
            // The notice's own row is the needle, though it counts later.
            if self.agy_pending.is_some_and(|(rows, _, _)| rows == 0) && !text.is_empty() {
                self.notice_text = Some(text.chars().take(NEEDLE).collect());
            }
        } else if row.0.notice {
            // Codex's notice spans rows; its sentence is the needle.
            let needle = if self.codex {
                CODEX_LIMIT_SQUASHED.to_owned()
            } else {
                text.chars().take(NEEDLE).collect()
            };
            self.notice_text = Some(needle).filter(|n| !n.is_empty());
        }
        signals.0.merge(row.0);
        signals.1 |= row.1;
        signals.2 |= row.2;
    }
    /// Whether the last limit notice is in the session's final screen: on
    /// the rendered screen now (not erased), among its last `FINAL_ROWS`
    /// non-empty rows (not quoted further up).
    fn notice_in_final_screen(&self) -> bool {
        let (Some(needle), Some(parser)) = (&self.notice_text, &self.screen) else {
            return false;
        };
        let screen = parser.screen();
        let (_, cols) = screen.size();
        let rows: Vec<String> = screen
            .rows(0, cols.get())
            .map(|row| squash(&normalize(row.as_bytes())))
            .filter(|row| !row.is_empty())
            .collect();
        let start = rows.len().saturating_sub(FINAL_ROWS);
        rows[start..].concat().contains(needle.as_str())
    }
    /// Render output into the screen model.
    fn render(&mut self, bytes: &[u8], size: (u16, u16)) {
        self.screen
            .get_or_insert_with(|| vt100::Parser::new(nonzero(size.0), nonzero(size.1), 0))
            .process(bytes);
    }
    /// A new session (or a new size): a new screen.
    fn reset_screen(&mut self, size: (u16, u16)) {
        self.screen = Some(vt100::Parser::new(nonzero(size.0), nonzero(size.1), 0));
        self.notice_text = None;
    }
    fn finish_row_inner(&mut self, signals: &mut (ScreenLimits, bool, bool)) {
        if self.truncated {
            self.menu_header = false;
            self.claude_notice = None;
            self.truncated = false;
            if !self.codex {
                self.line.clear();
                return;
            }
        }
        let marked_claude = !self.codex && !self.agy && starts_with_claude_notice_glyph(&self.line);
        let divider_row = !self.codex && !self.agy && is_divider_row(&self.line);
        let decoded = normalize(&self.line);
        self.line.clear();
        let line = decoded.as_str();
        if self.agy {
            // agy's own notices only; Claude's and Codex's wording would
            // misread its tool output.
            self.agy_row(line, signals);
            return;
        }
        let (limit, auth, model) = diagnostic_line(line, self.codex);
        signals.0.notice |= limit;
        signals.1 |= auth;
        signals.2 |= model;
        if self.codex {
            signals.0.notice |= self.codex_notice(line);
            return;
        }
        if limit || auth || model || divider_row {
            self.claude_notice = None;
        } else {
            let (wrapped_limit, wrapped_auth, wrapped_model) =
                self.claude_wrapped_notice(line, marked_claude);
            signals.0.notice |= wrapped_limit;
            signals.1 |= wrapped_auth;
            signals.2 |= wrapped_model;
        }
        signals.0.claude_compaction |= claude_compaction_limit(line);
        const HEADER: &str = "what do you want to do?";
        let option = line
            .strip_prefix(HEADER)
            .or_else(|| self.menu_header.then_some(line));
        signals.0.claude_menu |= option.is_some_and(claude_limit_option);
        // A CRLF generates an empty row after the CR. Keep the header until
        // the next visible row, including when the option arrives later.
        if !line.is_empty() {
            self.menu_header = line == HEADER;
        }
    }
}
/// How many rows after an agy quota notice its "Error ID" row may come
/// (the notice wraps over two or three rows on a narrow terminal).
const AGY_ID_ROWS: u8 = 4;
/// Error ids remembered per run, at most.
const AGY_ERRORS: usize = 4096;
/// How long an agy notice waits for its "Error ID" row (drawn with it).
const AGY_ID_WAIT: std::time::Duration = std::time::Duration::from_secs(1);
impl Diagnostics {
    /// An agy notice still waiting for its id `wait` after it was drawn
    /// counts as it is (agy draws none for it).
    fn agy_settle(&mut self, wait: std::time::Duration) -> (bool, bool) {
        if let Some((_, at, third_party)) = self.agy_pending
            && at.elapsed() >= wait
        {
            self.agy_pending = None;
            return (true, third_party);
        }
        (false, false)
    }
    /// agy: a quota notice counts once its "Error ID" row shows it is new to
    /// this run. One whose id was already shown is a redraw (a resumed
    /// conversation, a resize). A notice without an id row counts as it is.
    fn agy_row(&mut self, line: &str, signals: &mut (ScreenLimits, bool, bool)) {
        if crate::agy::limit_notice(line) {
            if let Some((_, _, prev_3p)) = self.agy_pending {
                signals.0.notice = true;
                signals.0.agy_third_party |= prev_3p;
            }
            self.agy_pending = Some((
                0,
                std::time::Instant::now(),
                crate::agy::third_party_limit_notice(line),
            ));
            return;
        }
        let Some((rows, at, third_party)) = self.agy_pending else {
            return;
        };
        if let Some(id) = crate::agy::error_id(line) {
            self.agy_pending = None;
            if !self.agy_errors.contains(id) {
                if self.agy_errors.len() < AGY_ERRORS {
                    self.agy_errors.insert(id.to_owned());
                }
                signals.0.notice = true;
                signals.0.agy_third_party |= third_party;
            }
        } else if !line.is_empty() {
            if rows + 1 >= AGY_ID_ROWS {
                self.agy_pending = None;
                signals.0.notice = true;
                signals.0.agy_third_party |= third_party;
            } else {
                self.agy_pending = Some((rows + 1, at, third_party));
            }
        }
    }
    /// Codex: whether a marked diagnostic (`■ ...`, the cell Codex draws its
    /// errors in) says the usage limit was hit, on its first row or wrapped
    /// over the next few (at any width, split anywhere, with or without the
    /// remote-compaction prefix or a plan offer). Only a TRIGGER: the
    /// supervisor counts it once a fresh quota read confirms the account is
    /// exhausted (`limits::Limits::check_codex`), so prose that quotes the
    /// notice, a redraw or a model bucket never switches a healthy account,
    /// and no wording or promo copy of a real notice is ever missed.
    fn codex_notice(&mut self, line: &str) -> bool {
        const ROWS: u8 = 8;
        let squashed: String = line.chars().filter(|c| !c.is_whitespace()).collect();
        if line.starts_with('\u{25a0}') {
            self.codex_rows = Some((squashed, 1));
        } else if let Some((rows, count)) = &mut self.codex_rows {
            if squashed.is_empty() {
                return false;
            }
            *count += 1;
            if *count > ROWS {
                self.codex_rows = None;
                return false;
            }
            rows.push_str(&squashed);
        } else {
            return false;
        }
        let hit = self
            .codex_rows
            .as_ref()
            .is_some_and(|(rows, _)| rows.contains(CODEX_LIMIT_SQUASHED));
        if hit {
            self.codex_rows = None;
        }
        hit
    }
    /// Claude: join wrapped rows of a `∷`/`⎿`-marked notice (or Claude's
    /// wrapped interactive login-expired prompt) across narrow-pane wraps so
    /// e.g. `∷ Login expired ·\nPlease run /login`,
    /// `∷ Login expired · Please run /lo\ngin`, or
    /// `∷ Please run /login · API Error:\n401 OAuth access token...` is
    /// recognized.
    fn claude_wrapped_notice(&mut self, line: &str, marked: bool) -> (bool, bool, bool) {
        const ROWS: u8 = 4;
        if line.is_empty() {
            return (false, false, false);
        }
        if marked || line == "your login" || line.starts_with("your login expired") {
            self.claude_notice = Some((line.to_owned(), 1));
            return (false, false, false);
        }
        // Stop accumulating at prompt, bullet, or divider boundaries.
        if line.starts_with(['\u{276f}', '\u{25cf}', '\u{273b}', '\u{2594}']) {
            self.claude_notice = None;
            return (false, false, false);
        }
        let Some((rows, count)) = &mut self.claude_notice else {
            return (false, false, false);
        };
        if *count >= ROWS {
            self.claude_notice = None;
            return (false, false, false);
        }
        *count += 1;
        // Check both direct concatenation (hard mid-token wrap like `/lo\ngin`)
        // and space-separated join (normal word wrap like `expired ·\nPlease`).
        let glued = format!("{rows}{line}");
        let hit_glued = diagnostic_line(&glued, false);
        if hit_glued.0 || hit_glued.1 || hit_glued.2 {
            self.claude_notice = None;
            return hit_glued;
        }
        rows.push(' ');
        rows.push_str(line);
        let hit = diagnostic_line(rows, false);
        if hit.0 || hit.1 || hit.2 {
            self.claude_notice = None;
        }
        hit
    }
}
/// How many output rows after a notice still count as the final screen (a
/// provider draws its prompt and footer below it).
const FINAL_ROWS: usize = 12;
fn nonzero(n: u16) -> std::num::NonZeroU16 {
    std::num::NonZeroU16::new(n).unwrap_or(std::num::NonZeroU16::MIN)
}
/// How much of a (non-Codex) notice row is looked for on the final screen.
const NEEDLE: usize = 200;
fn squash(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}
/// "you've hit your usage limit" with whitespace removed (rows may split it).
const CODEX_LIMIT_SQUASHED: &str = "you'vehityourusagelimit";

/// Parse the 1-based `(row, col)` parameters from a CSI `H`/`f` parameter slice (default 1, 1).
fn parse_csi_pos(params: &[u8]) -> Option<(u16, u16)> {
    let text = std::str::from_utf8(params).ok()?;
    let mut parts = text.split(';');
    let parse_one = |s: &str| {
        if s.is_empty() {
            Some(1)
        } else {
            s.parse::<u16>().ok().filter(|&n| n > 0)
        }
    };
    let row = parse_one(parts.next().unwrap_or(""))?;
    let col = parse_one(parts.next().unwrap_or(""))?;
    Some((row, col))
}

/// Whether the raw row starts with Claude's notice gutter (`∷` or `⎿`), after
/// optional whitespace or box-drawing frame characters.
fn starts_with_claude_notice_glyph(line: &[u8]) -> bool {
    let decoded = String::from_utf8_lossy(line);
    let trimmed = decoded
        .trim_start_matches(|c: char| c.is_whitespace() || ('\u{2500}'..='\u{257f}').contains(&c));
    trimmed.starts_with(['\u{2237}', '\u{23bf}'])
}

/// Whether the raw row is purely a visual horizontal divider (box-drawing or
/// block rule characters such as `───` or `▔▔▔`), which normalizes to empty
/// text but marks a widget boundary rather than a blank CRLF line.
fn is_divider_row(line: &[u8]) -> bool {
    let decoded = String::from_utf8_lossy(line);
    let mut saw_rule = false;
    for c in decoded.chars() {
        if c.is_whitespace() {
            continue;
        }
        if ('\u{2500}'..='\u{257f}').contains(&c) || c == '\u{2594}' {
            saw_rule = true;
        } else {
            return false;
        }
    }
    saw_rule
}

/// Box-drawing and quote characters Claude's dialogs and notices may wrap a
/// diagnostic in; they carry no meaning for the match.
fn normalize(line: &[u8]) -> String {
    let decoded = String::from_utf8_lossy(line)
        .to_lowercase()
        .replace(['\u{2019}', '\u{2018}'], "'");
    let frame = |c: char| {
        c.is_whitespace()
            || c == '\u{23bf}'
            || c == '\u{2237}'
            || ('\u{2500}'..='\u{257f}').contains(&c)
    };
    decoded.trim_matches(frame).to_owned()
}
const CODEX_LIMIT: &str = "you've hit your usage limit";

fn starts_with_code(text: &str, code: &str) -> bool {
    text.trim_start().strip_prefix(code).is_some_and(|rest| {
        rest.is_empty() || rest.starts_with(|c: char| !c.is_ascii_alphanumeric())
    })
}

/// One normalized row: (usage limit, login failure, unsupported model).
/// On a Codex terminal (`on_codex`) only Codex's own notices count as a limit:
/// its "you've hit your usage limit" line and the bare error codes. Claude's
/// rules ("error: 429 ...", "you've hit your weekly limit", ...) would also
/// match tool output Codex draws, such as `└ Error: 429 Too Many Requests`
/// from curl, and switch a healthy account away.
fn diagnostic_line(line: &str, on_codex: bool) -> (bool, bool, bool) {
    let effective = line
        .strip_prefix("please run /login \u{b7} ")
        .or_else(|| line.strip_prefix("failed to authenticate. "))
        .or_else(|| line.strip_prefix("failed to authenticate: "))
        .unwrap_or(line);
    let api = effective
        .strip_prefix("api error:")
        .or_else(|| effective.strip_prefix("error:"));
    let notice = !line.starts_with(CODEX_LIMIT) && hit_limit_notice(line);
    let standalone = matches!(line, "usage_limit_reached" | "rate_limit_exceeded")
        || (line.starts_with("the ") && unsupported_model_message(line))
        || line.starts_with("oauth token revoked \u{b7} please run /login")
        || line.starts_with("login expired \u{b7} please run /login")
        || line.starts_with("login expired \u{b7} sign in again")
        || line.starts_with("not logged in \u{b7} please run /login")
        || line.starts_with("your login expired. sign in again")
        || line.starts_with("failed to authenticate: ")
        || notice
        || line.starts_with("you're out of extra usage");
    let Some(text) = api.or(standalone.then_some(line)) else {
        return (false, false, false);
    };
    let limit = if on_codex {
        matches!(line, "usage_limit_reached" | "rate_limit_exceeded")
    } else {
        limit_message(text)
            || starts_with_code(text, "429")
            || notice
            || line.contains("out of extra usage")
    };
    let is_403 = api.is_some_and(|t| starts_with_code(t, "403"));
    (
        limit,
        !is_403 && !is_cloudflare_waf_403(line) && (auth_message(text) || starts_with_code(text, "401")),
        unsupported_model_message(text),
    )
}

/// Whether `text` is a transient Cloudflare HTTP 403 WAF challenge page rather
/// than an expired OAuth login (requires both a 403 status and a Cloudflare/WAF
/// marker so explicit 401 OAuth errors mentioning Cloudflare are never ignored).
pub(crate) fn is_cloudflare_waf_403(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    (lower.contains("api error: 403")
        || lower.contains("http 403")
        || lower.contains("status 403"))
        && (lower.contains("cloudflare") || lower.contains("attention required!"))
}

pub(crate) fn claude_compaction_limit(line: &str) -> bool {
    let Some(notice) = line.strip_prefix("prompt is too long · automatic compaction failed: ")
    else {
        return false;
    };
    notice == "you've hit your weekly limit"
        || notice
            .strip_prefix("you've hit your weekly limit · resets ")
            .is_some_and(|reset| !reset.is_empty())
}

fn claude_limit_option(text: &str) -> bool {
    let option = text.trim_start().trim_start_matches('❯').trim_start();
    let Some(rest) = option.strip_prefix("1. stop and wait for limit to reset") else {
        return false;
    };
    matches!(rest.trim(), "" | "2. upgrade")
}
/// Claude's usage-limit notice, in every wording it has used: "You've hit
/// your limit", "… your session limit", "… your 5-hour limit", "… your weekly
/// limit", and model limits such as "… your Opus limit" or "… your Fable
/// weekly limit", each optionally followed by " · resets …". Only the notice
/// itself, at the start of the (normalized) line, never prose that quotes it.
fn hit_limit_notice(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("you've hit your ") else {
        return false;
    };
    let head = rest.split('\u{b7}').next().unwrap_or("").trim();
    let words: Vec<_> = head.split_whitespace().collect();
    !words.is_empty()
        && words.len() <= 4
        && words
            .last()
            .is_some_and(|w| w.trim_end_matches(|c: char| c.is_ascii_punctuation()) == "limit")
}
pub fn limit_message(text: &str) -> bool {
    let text = text.to_lowercase().replace(['\u{2019}', '\u{2018}'], "'");
    [
        "http 429",
        "status 429",
        "429 too many requests",
        "usage_limit_reached",
        "rate_limit_exceeded",
        "rate limit reached",
        "usage limit reached",
    ]
    .iter()
    .any(|needle| text.contains(needle))
        || text
            .match_indices("you've hit your ")
            .any(|(at, _)| hit_limit_notice(&text[at..]))
}
#[cfg(test)]
mod tests {
    fn codex_feed(text: &str) -> super::ScreenLimits {
        let mut detector = super::Diagnostics {
            codex: true,
            ..Default::default()
        };
        let mut seen = detector.feed(text.as_bytes()).0;
        seen.merge(detector.finish().0);
        seen
    }

    #[test]
    fn a_codex_terminal_triggers_on_any_marked_usage_limit_notice() {
        // Triggers only: the supervisor counts one once a fresh quota read
        // confirms it (limits::Limits::check_codex).
        for notice in [
            "\u{25a0} You've hit your usage limit. Try again at Nov 21st, 2026 4:31 PM.\r\n",
            "\u{25a0} You've hit your usage limit\r\n",
            "\u{25a0} Error running remote compact task: You've hit your usage limit. Try again later.\r\n",
            "usage_limit_reached\r\n",
            "\u{25a0} You've hit your usage limit. Upgrade to Pro (https://openai.com/chatgpt/pricing) or try again in 2 hours 15 minutes.\r\n",
            "\u{25a0} You've hit your usage limit. Upgrade to Plus to continue using Codex (https://openai.com/chatgpt/pricing).\r\n",
            // Wrapped by a narrow pane, split inside the phrase, with promo copy.
            "\u{25a0} You've hit your usage limit. Upgrade to Pro (https://openai.com/chatgpt/pricing), visit\r\nhttps://chatgpt.com/codex/settings/usage to purchase more credits or try again at 4:31 PM.\r\n",
            "\u{25a0} Error running remote compact task: You've hit\r\nyour usage\r\nlimit. Try again later.\r\n",
            "\u{25a0} Error running remote compact task: You've hit your usa\r\nge limit.\r\n",
            "\u{25a0} You've hit your usage limit. Start a free trial of whatever the server says today, or try again in 5 hours.\r\n",
            // Quoting the notice in a marked cell triggers too: harmless, the
            // quota read then shows room.
            "\u{25a0} You've hit your usage limit. This is only a test fixture\r\n",
        ] {
            assert!(codex_feed(notice).notice, "{notice:?}");
        }
        // Unmarked prose, or the phrase far from a marked row: no trigger.
        for prose in [
            "You've hit your usage limit. Try again in a bit, I guess.\r\n",
            "You've hit your usage limit, apparently. Try again later.\r\n",
            "\u{25a0} Something failed\r\na\r\nb\r\nc\r\nd\r\ne\r\nf\r\ng\r\nh\r\nYou've hit your usage limit\r\n",
        ] {
            assert_eq!(codex_feed(prose), Default::default(), "{prose:?}");
        }
        // A terminal-wrapped row longer than the buffer keeps its start.
        let long = format!(
            "\u{25a0} You've hit your usage limit. {}\r\n",
            "promo ".repeat(900)
        );
        assert!(codex_feed(&long).notice);
        // Tool output and Claude's wording, as Codex's TUI draws them.
        for other in [
            "  \u{2514} Error: 429 Too Many Requests\r\n",
            "\u{2502} error: http 429 from the test server\r\n",
            "  \u{2514} API Error: 429 {\"error\":{\"type\":\"rate_limit_error\"}}\r\n",
            "Error: rate limit reached for requests\r\n",
            "You've hit your weekly limit \u{b7} resets Nov 20, 3am\r\n",
            "\u{23bf} Prompt is too long \u{b7} automatic compaction failed: You've hit your weekly limit \u{b7} resets tomorrow\r\n",
            "What do you want to do?\r\n1. Stop and wait for limit to reset\r\n",
            "You're out of extra usage\r\n",
        ] {
            assert_eq!(codex_feed(other), Default::default(), "{other:?}");
        }
        // Login and model failures still count on Codex.
        assert!(super::diagnostic_line("error: 401 unauthorized", true).1);
        assert!(super::diagnostic_line("error: model_not_found", true).2);
    }

    /// `diagnostic_line` as it was before Codex terminals were scoped
    /// (main 48195be), for Claude's unchanged behaviour, minus Codex's own
    /// wording, which no longer counts on a Claude terminal at all.
    fn before(line: &str) -> (bool, bool, bool) {
        use super::*;
        let effective = line
            .strip_prefix("please run /login \u{b7} ")
            .unwrap_or(line);
        let api = effective
            .strip_prefix("api error:")
            .or_else(|| effective.strip_prefix("error:"));
        let notice = !line.starts_with(CODEX_LIMIT) && hit_limit_notice(line);
        let standalone = matches!(line, "usage_limit_reached" | "rate_limit_exceeded")
            || (line.starts_with("the ") && unsupported_model_message(line))
            || line.starts_with("oauth token revoked \u{b7} please run /login")
            || line.starts_with("login expired \u{b7} please run /login")
            || line.starts_with("login expired \u{b7} sign in again")
            || line.starts_with("not logged in \u{b7} please run /login")
            || line.starts_with("your login expired. sign in again")
            || notice
            || line.starts_with("you're out of extra usage");
        let Some(text) = api.or(standalone.then_some(line)) else {
            return (false, false, false);
        };
        (
            limit_message(text)
                || starts_with_code(text, "429")
                || notice
                || line.contains("out of extra usage"),
            auth_message(text) || starts_with_code(text, "401"),
            unsupported_model_message(text),
        )
    }

    #[test]
    fn claude_detection_is_unchanged() {
        let source = include_str!("terminal.rs");
        let lines: Vec<String> = source
            .split('"')
            .skip(1)
            .step_by(2)
            .map(|q| {
                q.replace("\\u{b7}", "\u{b7}")
                    .replace("\\u{2019}", "\u{2019}")
            })
            .collect();
        assert!(lines.len() > 50);
        for line in &lines {
            let line = super::normalize(line.as_bytes());
            assert_eq!(
                super::diagnostic_line(&line, false),
                before(&line),
                "{line}"
            );
        }
    }
    #[test]
    fn limit_signals_do_not_match_arbitrary_numbers() {
        assert!(!super::limit_message("processed 429 items"));
        assert!(super::limit_message("error: http 429"));
        assert!(super::limit_message("usage_limit_reached"));
        assert!(super::limit_message(
            "You've hit your 5-hour limit · resets 8:30pm"
        ));
        assert!(super::limit_message("You've hit your weekly limit"));
        assert!(super::limit_message("You\u{2019}ve hit your session limit"));
        assert!(!super::limit_message("5-hour limit: 90% used"));
        assert!(!super::limit_message(
            "you've hit your stride; no limit in sight today"
        ));
    }

    /// Every wording Claude Code has printed for a usage limit, as recorded
    /// in real transcripts (2.1.3xx) and its changelog, plain and as drawn in
    /// its limit dialog (a bordered box, curly apostrophe).
    #[test]
    fn every_claude_limit_notice_is_recognized() {
        for notice in [
            "You've hit your weekly limit \u{b7} resets Nov 20, 3am (America/New_York)",
            "You've hit your session limit \u{b7} resets 4am (America/New_York)",
            "You've hit your 5-hour limit \u{b7} resets 8:30pm (America/New_York)",
            "You've hit your limit \u{b7} resets tomorrow",
            "You've hit your Fable limit",
            "You've hit your Opus weekly limit \u{b7} resets Nov 21, 9pm",
            "You\u{2019}ve hit your weekly limit \u{b7} resets Nov 20, 3am",
        ] {
            for line in [
                format!("  \u{23bf}  {notice}\r\n"),
                format!("{notice}\n"),
                format!("\u{2502} {notice}   \u{2502}\r\n"),
                format!("\x1b[1m\u{2502}\x1b[0m  {notice}\x1b[2m  \u{2502}\x1b[0m\r\n"),
            ] {
                let mut detector = super::Diagnostics::default();
                assert!(detector.feed(line.as_bytes()).0.notice, "{line:?}");
            }
        }
        for prose in [
            "\u{25cf} You've hit your weekly limit, so I stopped here.\n",
            "\u{276f} why did you've hit your weekly limit show up?\n",
            "  - you've hit your weekly limit when the account is at 100%\n",
            "You've hit your stride, and the session limit is far away\n",
        ] {
            let mut detector = super::Diagnostics::default();
            assert_eq!(
                detector.feed(prose.as_bytes()),
                Default::default(),
                "{prose:?}"
            );
        }
    }
}

/// Explicit provider authentication failures; ordinary mentions of 401 do not match.
pub fn auth_message(text: &str) -> bool {
    [
        "login expired",
        "not logged in \u{b7} please run /login",
        "oauth token revoked",
        "oauth session expired",
        "token has expired",
        "token is expired",
        "authentication token expired",
        "invalid authentication token",
        "refresh_token_reused",
        "refresh token has expired",
        "http 401",
        "status 401",
        "401 unauthorized",
    ]
    .iter()
    .any(|needle| text.to_ascii_lowercase().contains(needle))
}
#[cfg(test)]
mod auth_tests {
    #[test]
    fn recognizes_login_failures_without_matching_numbers_or_quota() {
        for text in [
            "Login expired · Please run /login",
            "HTTP 401",
            "refresh_token_reused",
        ] {
            assert!(super::auth_message(text));
        }
        for text in [
            "processed 401 files",
            "usage_limit_reached",
            "login successful",
        ] {
            assert!(!super::auth_message(text));
        }
    }
}

/// The provider rejected a model, rather than exhausting this account's quota.
pub fn unsupported_model_message(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    text.contains("model is not supported when using codex with")
        || text.contains("model_not_found")
        || text.contains("does not have access to model")
}

#[cfg(test)]
mod diagnostic_tests {
    use super::{Diagnostics, ScreenLimits};

    #[test]
    fn recalled_reports_and_prompts_are_not_live_failures() {
        let mut detector = Diagnostics::default();
        for report in [
            "❯ <hc from=\"t7 worker\">All logins failed: login expired (401), HTTP 401.</hc>\r\n",
            "● The resume failed with \"aswap: login expired for claude:synthetic\".\n",
            "  - Profiles: synthetic has expired logins; HTTP 401.\n",
            "❯ You were interrupted by a usage-limit account switch. Continue exactly where you left off.\n",
            "● Discuss API Error: 429 usage_limit_reached and token has expired.\n",
            "❯ aswap: login expired for claude:synthetic; selecting another account\n",
            "❯ ■ You've hit your usage limit. Try again at Nov 21st, 2026 4:31 PM.\n",
            "■ You've hit your usage limit, as someone said earlier.\n",
            "> Error running remote compact task: You've hit your usage limit.\n",
            "● Prompt is too long · automatic compaction failed: You've hit your weekly limit · resets tomorrow\n",
            "❯ What do you want to do? 1. Stop and wait for limit to reset\n",
            "What do you want to do? Here are some ideas.\n1. Stop and wait for limit to reset\n",
            "\"You've hit your usage limit. Try again at Nov 21st, 2026 4:31 PM.\"\n",
            "● Agent \"review\" failed: Agent terminated early due to an API error: Login expired · Please run /login (error type authentication_failed)\n",
            "❯ <hc from=\"t7\">∷ Login expired · Please run /login</hc>\r\n",
            "∷ Background task finished\r\n❯ Please run /login\r\n",
            "Please run /login · some unrelated note\r\n",
            "∷ Login expired ·\x1b[2JPlease run /login\r\n",
            "∷ Login expired ·\x1b[12;1H\x1b[5;1HPlease run /login\r\n",
            "\x1b[12;1H∷ Login expired ·\x1b[5;1HPlease run /login\r\n",
            "\x1b[12;1H∷ Login expired ·\x1b[13;50HPlease run /login\r\n",
            "\x1b[12;50H∷ Login expired ·\x1b[13;1HPlease run /login\r\n",
            "∷ Login expired ·\r\n────────────────────\r\nPlease run /login\r\n",
        ] {
            for chunk in report.as_bytes().chunks(7) {
                assert_eq!(detector.feed(chunk), Default::default(), "{report}");
            }
        }
    }

    #[test]
    fn raw_exact_diagnostic_replay_is_indistinguishable_from_live_output() {
        // Terminal text carries no provenance. Keep this limitation explicit;
        // anchored shapes reject surrounding prose, not identical replay bytes.
        let bytes = b"API Error: 401 synthetic authentication failure\n";
        let expected = (ScreenLimits::default(), true, false);
        assert_eq!(Diagnostics::default().feed(bytes), expected);
        assert_eq!(Diagnostics::default().feed(bytes), expected);
    }

    #[test]
    fn recognizes_ansi_chunked_provider_diagnostics() {
        for (line, expected) in [
            (
                "  ⎿  API Error: 401 {\"error\":{\"type\":\"authentication_error\"}} · Please run /login\r\n",
                (false, true, false),
            ),
            (
                "API Error: 429 {\"error\":{\"type\":\"rate_limit_error\"}}\r\n",
                (true, false, false),
            ),
            (
                "Login expired · Please run /login\r\n",
                (false, true, false),
            ),
            (
                "You've hit your limit · resets tomorrow\r\n",
                (true, false, false),
            ),
            (
                "You've hit your 5-hour limit · resets tomorrow\r\n",
                (true, false, false),
            ),
            (
                "You've hit your weekly limit · resets tomorrow\r\n",
                (true, false, false),
            ),
            ("Error: model_not_found\r\n", (false, false, true)),
            ("■ You've hit your usage limit\r\n", (true, false, false)),
            (
                "■ You've hit your usage limit. Try again later.\r\n",
                (true, false, false),
            ),
            (
                "■ You've hit your usage limit. Try again at 4:31 PM.\r\n",
                (true, false, false),
            ),
            // Codex's wording counts only in Codex's marked cell.
            (
                "You've hit your usage limit. Try again at Nov 21st, 2026 4:31 PM.\r\n",
                (false, false, false),
            ),
            (
                "■ You've hit your usage limit. Visit https://chatgpt.com/settings/usage to purchase more credits or try again at Nov 21st, 2026 4:31 PM.\r\n",
                (true, false, false),
            ),
            (
                "■ Error running remote compact task: You've hit your usage limit. Visit https://chatgpt.com/settings/usage to purchase more credits or try again at Nov 21st, 2026 4:31 PM.\r\n",
                (true, false, false),
            ),
            (
                "\x1b]7501;state=blocked;kind=auth\x07  ⎿ OAuth token revoked · Please run /login\r\n",
                (false, true, false),
            ),
            (
                "\x1b]7501;state=blocked;kind=auth\x1b\\  ⎿ OAuth token revoked · Please run /login\r\n",
                (false, true, false),
            ),
            (
                "∷ Login expired · Please run /login\r\n",
                (false, true, false),
            ),
            (
                "∷ Login expired ·\r\nPlease run /login\r\n",
                (false, true, false),
            ),
            (
                "∷ Login expired · Please run\r\n/login\r\n",
                (false, true, false),
            ),
            (
                "∷ Login expired · Please run /lo\r\ngin\r\n",
                (false, true, false),
            ),
            (
                "∷ Login expired · Sign in again to continue\r\n",
                (false, true, false),
            ),
            (
                "∷ Please run /login · API Error: 401 OAuth access token has expired. Re-authenticate to continue.\r\n",
                (false, true, false),
            ),
            (
                "∷ Please run /login · API Error:\r\n401 OAuth access token has expired.\r\n",
                (false, true, false),
            ),
            (
                "  Your login expired. Sign in again to continue.\r\n",
                (false, true, false),
            ),
            (
                "  Your login expired. Sign\r\n  in again to continue.\r\n",
                (false, true, false),
            ),
            (
                "  Your login\r\n  expired. Sign in again to continue.\r\n",
                (false, true, false),
            ),
            (
                "Not logged in · Please run /login\r\n",
                (false, true, false),
            ),
            (
                "API error: Login expired ·\r\nPlease run /login (error\r\ntype authentication_failed)\r\n",
                (false, true, false),
            ),
            (
                "\x1b[12;1H∷ Login expired · Please run /login\x1b[14;1H❯ Once fixed, send a message",
                (false, true, false),
            ),
            (
                "\x1b[12;1H∷ Login expired ·\x1b[13;1HPlease run /login\x1b[14;1H❯ Once fixed, send a message",
                (false, true, false),
            ),
        ] {
            let input = format!("\x1b[31m{line}\x1b[0m");
            // Codex's notices are read on a Codex terminal, Claude's on Claude's.
            let mut detector = Diagnostics {
                codex: line.contains("usage limit"),
                ..Default::default()
            };
            let mut actual = (false, false, false);
            for byte in input.as_bytes() {
                let next = detector.feed(&[*byte]);
                actual.0 |= next.0.notice;
                actual.1 |= next.1;
                actual.2 |= next.2;
            }
            assert_eq!(actual, expected, "{line}");
            assert_eq!(detector.feed(b"ordinary output\n"), Default::default());
        }
    }

    #[test]
    fn quoted_diagnostics_do_not_match_when_reads_split_at_a_valid_prefix() {
        for (header, prefix, suffix) in [
            (
                "",
                "\x1b[31m■ You've hit your usage limit. Try again later.\x1b[0m",
                " This sentence quotes an old error.\r\n",
            ),
            (
                "What do you want to do?\n",
                "1. Stop and wait for limit to reset",
                " is a quoted example, then continue working.\n",
            ),
        ] {
            let whole = format!("{header}{prefix}{suffix}");
            assert!(!Diagnostics::default().feed(whole.as_bytes()).0.any());
            let mut split = Diagnostics::default();
            assert!(!split.feed(header.as_bytes()).0.any());
            assert!(!split.feed(prefix.as_bytes()).0.any());
            assert!(!split.feed(suffix.as_bytes()).0.any());
        }
    }

    #[test]
    fn an_unterminated_diagnostic_counts_only_after_output_is_finished() {
        let mut detector = Diagnostics {
            codex: true,
            ..Default::default()
        };
        let notice = "■ You've hit your usage limit. Try again later.";
        assert!(!detector.feed(notice.as_bytes()).0.any());
        assert!(detector.finish().0.notice);
        assert!(!detector.finish().0.any());
    }

    #[test]
    fn claude_compaction_and_choice_menu_are_distinct_from_a_plain_limit() {
        let mut detector = Diagnostics::default();
        let message = "⎿ Prompt is too long · automatic compaction failed: You’ve hit your weekly limit · resets Nov 22, 9am (America/New_York) · /clear to start fresh";
        let input = format!("\x1b[31m{message}\x1b[0m\r\n");
        let mut screen = ScreenLimits::default();
        for chunk in input.as_bytes().chunks(2) {
            screen.merge(detector.feed(chunk).0);
        }
        assert!(screen.claude_compaction);
        assert!(!screen.notice && !screen.claude_menu);
        assert!(!detector.feed(b"What do you want to do?\r\n").0.any());
        assert!(
            detector
                .feed("│ ❯ 1. Stop and wait for limit to reset │\n".as_bytes())
                .0
                .claude_menu
        );
        assert!(
            !detector
                .feed(b"1. Stop and wait for limit to reset\n")
                .0
                .any()
        );
        assert!(
            detector
                .feed("│ What do you want to do?  1. Stop and wait for limit to reset  2. Upgrade │\n".as_bytes())
                .0
                .claude_menu
        );
    }
}

/// The fixtures of the four independent reviews of option B (server-ops,
/// ~/deacon/work/agy-optB-review/r4-fixtures on the VM): genuine Codex
/// notices in every wrap, split and promo form, and the prose, redraw and
/// bucket cases that once switched a healthy account.
#[cfg(test)]
mod review_fixture_tests {
    use super::*;

    fn feed(bytes: &[u8], codex: bool) -> ScreenLimits {
        let mut detector = Diagnostics {
            codex,
            ..Default::default()
        };
        let mut seen = ScreenLimits::default();
        // One byte at a time, as the reviewers replayed them.
        for byte in bytes {
            seen.merge(detector.feed(&[*byte]).0);
        }
        seen.merge(detector.finish().0);
        seen
    }

    fn agy() -> Diagnostics {
        Diagnostics {
            agy: true,
            ..Default::default()
        }
    }
    fn agy_feed(detector: &mut Diagnostics, bytes: &[u8]) -> bool {
        let mut seen = false;
        for byte in bytes {
            seen |= detector.feed(&[*byte]).0.notice;
        }
        seen
    }
    /// Antigravity CLI 1.5.14's notice as it drew it at 80 columns.
    const AGY_NOTICE: &str = "\x1b[33m\u{26a0} Individual quota reached. Please upgrade your subscription to increase your\x1b[0m\r\nlimits. Resets in 1h23m45s.\r\nError ID: 0000aaaa-0000-4000-8000-00000000000a-18\r\n\r\n";

    #[test]
    fn an_agy_quota_notice_counts_once_per_error_id() {
        let mut detector = agy();
        assert!(!agy_feed(&mut detector, "\u{26a0} Individual quota reached. Please upgrade your subscription to increase your\r\nlimits. Resets in 1h23m45s.\r\n".as_bytes()));
        assert!(agy_feed(
            &mut detector,
            b"Error ID: 0000aaaa-0000-4000-8000-00000000000a-18\r\n"
        ));
        // The same error redrawn (a resize, or the resumed conversation on
        // the next account) is not a new limit.
        assert!(!agy_feed(&mut detector, AGY_NOTICE.as_bytes()));
        let mut relaunched = Diagnostics {
            agy: true,
            agy_errors: std::mem::take(&mut detector.agy_errors),
            ..Default::default()
        };
        assert!(!agy_feed(&mut relaunched, AGY_NOTICE.as_bytes()));
        // A new error in that conversation is.
        let next = AGY_NOTICE.replace("-18", "-20");
        assert!(agy_feed(&mut relaunched, next.as_bytes()));
        // Unwrapped, at a wider terminal.
        assert!(agy_feed(&mut agy(), "\u{26a0} Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 1h23m53s.\r\nError ID: 0000bbbb-0000-4000-8000-00000000000b-72\r\n".as_bytes()));
        // Without an id row: after a few rows, or when output ends.
        let mut detector = agy();
        assert!(!agy_feed(
            &mut detector,
            "\u{26a0} Individual quota reached.\r\none\r\ntwo\r\n".as_bytes()
        ));
        assert!(agy_feed(&mut detector, b"three\r\nfour\r\n"));
        let mut detector = agy();
        assert!(!agy_feed(
            &mut detector,
            "\u{26a0} Individual quota reached.\r\n".as_bytes()
        ));
        assert!(detector.finish().0.notice);
        // Or when none comes for a while (a stuck agy draws nothing more).
        let mut detector = agy();
        assert!(!agy_feed(&mut detector, b"Quota exhausted\r\n"));
        assert!(!detector.agy_settle(std::time::Duration::from_secs(60)).0);
        assert!(detector.agy_settle(std::time::Duration::ZERO).0);
        assert!(!detector.agy_settle(std::time::Duration::ZERO).0);
        // Third-party quota notice sets both `notice` and `agy_third_party`.
        let mut detector = agy();
        let tp = detector.feed(
            "\u{26a0} Third-party quota reached. Please switch to Gemini models or upgrade your subscription to increase your limits.\r\nError ID: 0000cccc-0000-4000-8000-00000000000c-11\r\n"
                .as_bytes(),
        );
        assert!(tp.0.notice && tp.0.agy_third_party);
        // agy's older notices still count at once... after their id window.
        let mut detector = agy();
        assert!(!agy_feed(&mut detector, b"Quota exhausted\r\n"));
        assert!(detector.finish().0.notice);
        // Prose quoting it, on an agy or any other terminal, never does.
        let quoted = "> <hc from=\"tA1\">tB2 hit an error: Individual quota reached. Please\r\n  upgrade. Resets in 1h23m45s. See: hc read tB2</hc>\r\nError ID: 0000aaaa-0000-4000-8000-00000000000a-30\r\n";
        let mut detector = agy();
        assert!(!agy_feed(&mut detector, quoted.as_bytes()));
        assert!(!detector.finish().0.notice);
        for codex in [false, true] {
            let mut other = Diagnostics {
                codex,
                ..Default::default()
            };
            assert!(!agy_feed(&mut other, AGY_NOTICE.as_bytes()));
        }
    }

    #[test]
    fn an_agy_notice_on_the_final_screen_is_found_by_its_own_row() {
        let mut detector = agy();
        detector.reset_screen((24, 80));
        detector.render(AGY_NOTICE.as_bytes(), (24, 80));
        agy_feed(&mut detector, AGY_NOTICE.as_bytes());
        assert!(detector.notice_in_final_screen());
    }

    #[test]
    fn only_a_notice_on_the_rendered_final_screen_counts() {
        let fresh = || {
            let mut detector = Diagnostics {
                codex: true,
                ..Default::default()
            };
            detector.reset_screen((24, 80));
            detector
        };
        let feed = |detector: &mut Diagnostics, bytes: &[u8]| {
            detector.render(bytes, (24, 80));
            detector.feed(bytes);
        };
        let notice = "\u{25a0} You've hit your usage limit. Try again later.\r\n".as_bytes();
        let mut detector = fresh();
        feed(&mut detector, notice);
        feed(&mut detector, b"\r\n> \r\n  enter to send\r\n");
        assert!(detector.notice_in_final_screen());
        // Further up: more than FINAL_ROWS rows of output after it.
        for _ in 0..FINAL_ROWS {
            feed(&mut detector, b"more output\r\n");
        }
        assert!(!detector.notice_in_final_screen(), "quoted further up");
        // Erased (agy.7 review M2): a clear, then an unrelated error.
        let mut detector = fresh();
        feed(&mut detector, notice);
        feed(&mut detector, b"\x1b[2J\x1b[Hunrelated error\r\n");
        assert!(!detector.notice_in_final_screen(), "erased");
        // On the other screen buffer it isn't shown either.
        let mut detector = fresh();
        feed(&mut detector, notice);
        feed(&mut detector, b"\x1b[?1049h\x1b[Hfull-screen app\r\n");
        assert!(!detector.notice_in_final_screen(), "alternate screen");
        assert!(!fresh().notice_in_final_screen());
    }

    #[test]
    fn every_genuine_codex_notice_triggers_and_codex_wording_never_counts_for_claude() {
        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codex-notices");
        let mut genuine = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_stem().unwrap().to_str().unwrap().to_owned();
            let bytes = std::fs::read(&path).unwrap();
            let claude = name.starts_with("claude-");
            let codex = feed(&bytes, true);
            let on_claude = feed(&bytes, false);
            if claude {
                assert!(on_claude.any(), "{name}: Claude's own notice on Claude");
                assert!(!codex.notice, "{name}: Claude's wording on Codex");
                continue;
            }
            assert!(
                !on_claude.any(),
                "{name}: Codex's wording on a Claude terminal"
            );
            let is_genuine = ["matrix-", "long-", "native-wrap-"]
                .iter()
                .any(|p| name.starts_with(p))
                || matches!(name.as_str(), "split-urls" | "bare");
            if is_genuine {
                genuine += 1;
                assert!(codex.notice, "{name}: a genuine notice must trigger");
            }
            // Everything else may trigger or not: a trigger is confirmed by
            // a fresh quota read (limits::Limits::check_codex), which shows
            // room for prose, a redraw or a model bucket.
        }
        assert!(genuine >= 60, "{genuine}");
    }

    #[test]
    fn failed_to_authenticate_is_detected_and_cloudflare_403_is_ignored() {
        for line in [
            "Failed to authenticate. API Error: 401 OAuth access token is invalid.\n",
            "Failed to authenticate: OAuth session expired and could not be refreshed\n",
            "Failed to authenticate: OAuth token revoked. Please log in again or contact your administrator.\n",
            "Failed to authenticate. API Error: 401 OAuth access token has expired (via Cloudflare)\n",
        ] {
            let mut d = Diagnostics::default();
            let (_, auth, _) = d.feed(line.as_bytes());
            assert!(auth, "must detect: {line:?}");
        }
        for waf in [
            "∷ Please run /login · API Error: 403 Attention Required! | Cloudflare\n",
            "∷ Please run /login · API Error: 403 Login expired | Cloudflare\n",
            "∷ Please run /login · API Error: 403 Login expired\r\n| Cloudflare\r\n",
        ] {
            let mut d = Diagnostics::default();
            let (_, auth, _) = d.feed(waf.as_bytes());
            let (_, tail_auth, _) = d.finish();
            assert!(
                !auth && !tail_auth,
                "Cloudflare 403 WAF page must not trigger auth_expired: {waf:?}"
            );
        }
    }
}
