//! The `fake-tui` runtime: plays a [`Scenario`] on the controlling terminal.
//!
//! Environment (all provider-neutral):
//! - `FAKE_TUI_SCENARIO` (required): path of the scenario TOML.
//! - `FAKE_TUI_INPUT_LOG`: every input byte read is appended here, raw.
//! - `FAKE_TUI_ARGV_LOG`: one JSON line `{"pid":N,"args":[...]}` is appended
//!   per start (args exclude argv\[0\]), to check resume arguments and PIDs.
//! - `FAKE_TUI_HOME`: base directory for effect paths when the scenario
//!   sets no `home_env` (falls back to `HOME`).
//!
//! The fake runs on one thread: `poll(2)` over stdin (fd 0, read directly,
//! unbuffered) and one signal pipe per terminating signal, with the earliest
//! timer as timeout. EOF or EIO on stdin (the PTY master closed) exits 0;
//! SIGTERM, SIGHUP and SIGINT exit 128+signal. Raw mode is restored on every
//! exit the fake controls.
//!
//! Type-ahead (pending input), independent of how the driver's writes are
//! split into reads:
//! - after an input match, the bytes that follow it stay pending and are
//!   matched in the next state (`"/stats\r<Esc>"` in one write works);
//! - input typed while the state has no input transitions (a boot screen,
//!   a slow start) stays pending for the next state;
//! - when a state *with* input transitions is left by its timer, its
//!   unmatched input is discarded: keystrokes belong to the state they were
//!   typed in, so a prompt typed at the idle screen never dismisses a notice
//!   that appears later.
//!
//! Matching runs on every read and right after every state entry, until
//! nothing matches, an effect exits, or the state wedges (a wedged fake
//! never processes pending input).
//!
//! Output is written with blocking writes. If whoever holds the PTY master
//! stops reading, the fake blocks in `write(2)`; signal handlers restart the
//! write (SA_RESTART), so SIGTERM is only acted on once the write completes.
//! That is a full terminal, not a wedge: drain the master in tests.

use crate::scenario::{Effect, Scenario, State};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const SCENARIO_ENV: &str = "FAKE_TUI_SCENARIO";
pub const INPUT_LOG_ENV: &str = "FAKE_TUI_INPUT_LOG";
pub const ARGV_LOG_ENV: &str = "FAKE_TUI_ARGV_LOG";
pub const HOME_ENV: &str = "FAKE_TUI_HOME";

/// Exit status when the fake cannot start (bad scenario, missing env).
pub const SETUP_FAILURE: i32 = 2;

/// Clears the screen and homes the cursor.
pub const CLEAR: &str = "\x1b[H\x1b[2J";

/// Entry point used by the binary: returns the process exit status.
pub fn main_with_args(args: Vec<String>) -> i32 {
    match setup(args) {
        Ok(Some(mut fake)) => fake.run(),
        Ok(None) => 0,
        Err(message) => {
            eprintln!("fake-tui: {message}");
            SETUP_FAILURE
        }
    }
}

fn setup(args: Vec<String>) -> Result<Option<Fake>, String> {
    let scenario_path =
        std::env::var_os(SCENARIO_ENV).ok_or_else(|| format!("{SCENARIO_ENV} is not set"))?;
    let scenario = Scenario::load(Path::new(&scenario_path)).map_err(|e| e.to_string())?;
    if let Some(log) = std::env::var_os(ARGV_LOG_ENV) {
        let line = serde_json::json!({ "pid": std::process::id(), "args": &args });
        append(Path::new(&log), format!("{line}\n").as_bytes())
            .map_err(|e| format!("argv log: {e}"))?;
    }
    if args.first().map(String::as_str) == Some("--version")
        && let Some(version) = &scenario.version
    {
        println!("{version}");
        return Ok(None);
    }
    let base = base_dir(&scenario)?;
    let input_log = match std::env::var_os(INPUT_LOG_ENV) {
        Some(path) => Some(open_append(Path::new(&path)).map_err(|e| format!("input log: {e}"))?),
        None => None,
    };
    let mut terminating = vec![libc::SIGHUP, libc::SIGINT];
    if scenario.ignore_sigterm {
        // SAFETY: setting a signal disposition to SIG_IGN runs no handler code.
        unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
    } else {
        terminating.push(libc::SIGTERM);
    }
    let mut signals = Vec::new();
    for signal in terminating {
        // One pipe per signal, so the exit status names the signal exactly.
        let (receiver, sender) = UnixStream::pair().map_err(|e| format!("signal pipe: {e}"))?;
        receiver.set_nonblocking(true).map_err(|e| e.to_string())?;
        signal_hook::low_level::pipe::register(signal, sender)
            .map_err(|e| format!("signal {signal}: {e}"))?;
        signals.push((signal, receiver));
    }
    Ok(Some(Fake {
        scenario,
        base,
        input_log,
        signals,
        termios: None,
        state: String::new(),
        input: Vec::new(),
        timer: None,
        next_tick: None,
        seq: 0,
        generation: 0,
    }))
}

fn base_dir(scenario: &Scenario) -> Result<PathBuf, String> {
    let var = match &scenario.home_env {
        Some(var) => std::env::var_os(var).ok_or_else(|| format!("{var} is not set"))?,
        None => std::env::var_os(HOME_ENV)
            .or_else(|| std::env::var_os("HOME"))
            .ok_or_else(|| format!("neither {HOME_ENV} nor HOME is set"))?,
    };
    Ok(PathBuf::from(var))
}

/// Why the event loop stopped.
enum Stop {
    Exit(i32),
}

struct Fake {
    scenario: Scenario,
    base: PathBuf,
    input_log: Option<File>,
    /// Terminating signals and the pipe each one writes to.
    signals: Vec<(i32, UnixStream)>,
    termios: Option<libc::termios>,
    state: String,
    /// Pending input: not yet consumed by a match (see the module docs for
    /// what carries across states).
    input: Vec<u8>,
    timer: Option<Instant>,
    next_tick: Option<Instant>,
    seq: u64,
    generation: u64,
}

/// Input kept for matching; older bytes are dropped.
const INPUT_WINDOW: usize = 4096;

impl Fake {
    fn run(&mut self) -> i32 {
        if self.scenario.raw_mode {
            self.termios = enter_raw_mode();
        }
        let code = match self.play() {
            Ok(Stop::Exit(code)) => code,
            Err(error) => {
                eprintln!("fake-tui: {}: {error}", self.scenario.name);
                SETUP_FAILURE
            }
        };
        if self.scenario.alt_screen {
            let _ = write_out(b"\x1b[?1049l");
        }
        if let Some(termios) = &self.termios {
            // SAFETY: restores the attributes read from fd 0 at start.
            unsafe { libc::tcsetattr(0, libc::TCSANOW, termios) };
        }
        code
    }

    fn play(&mut self) -> io::Result<Stop> {
        if self.scenario.start_delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(self.scenario.start_delay_ms));
        }
        if self.scenario.alt_screen {
            write_out(b"\x1b[?1049h")?;
        }
        let start = self.scenario.start.clone();
        if let Some(stop) = self.enter(&start)? {
            return Ok(stop);
        }
        loop {
            if self.current().wedge {
                return self.wedged();
            }
            let now = Instant::now();
            let deadline = [self.timer, self.next_tick].into_iter().flatten().min();
            let timeout = deadline.map(|d| d.saturating_duration_since(now));
            let (stdin_ready, signal) = wait(&self.signals, true, timeout)?;
            if let Some(signal) = signal {
                return Ok(Stop::Exit(128 + signal));
            }
            if stdin_ready {
                let mut buffer = [0u8; 4096];
                let read = match read_stdin(&mut buffer) {
                    Ok(0) => return Ok(Stop::Exit(0)),
                    Ok(read) => read,
                    Err(error) if error.raw_os_error() == Some(libc::EIO) => {
                        return Ok(Stop::Exit(0));
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                };
                if let Some(stop) = self.on_input(&buffer[..read])? {
                    return Ok(stop);
                }
            }
            let now = Instant::now();
            if self.timer.is_some_and(|at| at <= now) {
                self.timer = None;
                let timer = self.current().after.clone().expect("armed timer");
                if let Some(stop) = self.apply_all(&timer.effects)? {
                    return Ok(stop);
                }
                if let Some(target) = &timer.goto {
                    // A state that takes input owns what was typed in it.
                    if !self.current().on.is_empty() {
                        self.input.clear();
                    }
                    if let Some(stop) = self.enter(target)? {
                        return Ok(stop);
                    }
                }
                if let Some(stop) = self.process_input()? {
                    return Ok(stop);
                }
            }
            if let Some(at) = self.next_tick.filter(|at| *at <= now) {
                let stream = self.scenario.stream.as_ref().expect("validated stream");
                self.seq += 1;
                write_out(crate::stream::line(&stream.prefix, self.seq).as_bytes())?;
                self.next_tick = Some(at + Duration::from_millis(stream.interval_ms));
            }
        }
    }

    fn current(&self) -> &State {
        &self.scenario.states[&self.state]
    }

    fn enter(&mut self, name: &str) -> io::Result<Option<Stop>> {
        // Pending input is kept (callers clear it when it must not carry).
        self.state = name.to_owned();
        let state = self.current().clone();
        if let Some(screen) = &state.screen {
            let mut text = String::from(CLEAR);
            text.push_str(&self.expand(screen).replace('\n', "\r\n"));
            write_out(text.as_bytes())?;
        }
        if let Some(stop) = self.apply_all(&state.effects)? {
            return Ok(Some(stop));
        }
        let now = Instant::now();
        self.timer = state
            .after
            .as_ref()
            .map(|t| now + Duration::from_millis(t.ms));
        self.next_tick = match (state.stream, self.next_tick) {
            (false, _) => None,
            (true, Some(tick)) => Some(tick),
            (true, None) => Some(now),
        };
        Ok(None)
    }

    fn on_input(&mut self, bytes: &[u8]) -> io::Result<Option<Stop>> {
        if let Some(log) = &mut self.input_log {
            log.write_all(bytes)?;
        }
        self.input.extend_from_slice(bytes);
        if self.input.len() > INPUT_WINDOW {
            self.input.drain(..self.input.len() - INPUT_WINDOW);
        }
        self.process_input()
    }

    /// Run input transitions over the pending input until none matches.
    /// Bytes after a match stay pending, also across a `goto`.
    fn process_input(&mut self) -> io::Result<Option<Stop>> {
        loop {
            if self.current().wedge {
                return Ok(None);
            }
            // The match that ends first wins (ties: the earlier transition),
            // so typed commands are handled in the order they were typed.
            let matched = self
                .current()
                .on
                .iter()
                .filter_map(|transition| {
                    find(&self.input, transition.input.as_bytes())
                        .map(|at| (at + transition.input.len(), transition))
                })
                .min_by_key(|(end, _)| *end)
                .map(|(end, transition)| (end, transition.clone()));
            let Some((end, transition)) = matched else {
                return Ok(None);
            };
            self.input.drain(..end);
            if let Some(stop) = self.apply_all(&transition.effects)? {
                return Ok(Some(stop));
            }
            if let Some(target) = &transition.goto
                && let Some(stop) = self.enter(target)?
            {
                return Ok(Some(stop));
            }
        }
    }

    fn apply_all(&mut self, effects: &[Effect]) -> io::Result<Option<Stop>> {
        for effect in effects {
            if let Some(stop) = self.apply(effect)? {
                return Ok(Some(stop));
            }
        }
        Ok(None)
    }

    fn apply(&mut self, effect: &Effect) -> io::Result<Option<Stop>> {
        match effect {
            Effect::Write { path, contents } => {
                self.generation += 1;
                let contents = self.expand(contents);
                write_atomic(&self.base.join(path), contents.as_bytes())?;
            }
            Effect::Append { path, contents } => {
                let contents = self.expand(contents);
                append(&self.base.join(path), contents.as_bytes())?;
            }
            Effect::Remove { path } => match std::fs::remove_file(self.base.join(path)) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            },
            Effect::Output { text } => {
                write_out(self.expand(text).replace('\n', "\r\n").as_bytes())?;
            }
            Effect::Exit { code } => return Ok(Some(Stop::Exit(*code))),
        }
        Ok(None)
    }

    fn expand(&self, text: &str) -> String {
        text.replace("{gen}", &self.generation.to_string())
            .replace("{pid}", &std::process::id().to_string())
    }

    /// Wedged: no input is read, nothing is written, timers stop. Only a
    /// terminating signal (or SIGKILL) ends the process.
    fn wedged(&mut self) -> io::Result<Stop> {
        loop {
            if let (_, Some(signal)) = wait(&self.signals, false, None)? {
                return Ok(Stop::Exit(128 + signal));
            }
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Read fd 0 directly: no user-space buffer that `poll(2)` cannot see.
fn read_stdin(buffer: &mut [u8]) -> io::Result<usize> {
    // SAFETY: `buffer` is valid for writes of its length.
    let read = unsafe { libc::read(0, buffer.as_mut_ptr().cast(), buffer.len()) };
    if read < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(read as usize)
}

fn write_out(bytes: &[u8]) -> io::Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(bytes)?;
    out.flush()
}

fn enter_raw_mode() -> Option<libc::termios> {
    // SAFETY: tcgetattr/tcsetattr on fd 0 with an initialized termios;
    // failure (not a terminal) leaves the terminal untouched.
    unsafe {
        let mut original: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(0, &mut original) != 0 {
            return None;
        }
        let mut raw = original;
        libc::cfmakeraw(&mut raw);
        (libc::tcsetattr(0, libc::TCSANOW, &raw) == 0).then_some(original)
    }
}

/// Wait for stdin (when `stdin` is set) or a signal. Returns (stdin
/// readable, signal received).
fn wait(
    signals: &[(i32, UnixStream)],
    stdin: bool,
    timeout: Option<Duration>,
) -> io::Result<(bool, Option<i32>)> {
    let mut fds: Vec<libc::pollfd> = signals
        .iter()
        .map(|(_, pipe)| libc::pollfd {
            fd: pipe.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    if stdin {
        fds.push(libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        });
    }
    poll(&mut fds, timeout)?;
    for ((signal, pipe), fd) in signals.iter().zip(&fds) {
        if fd.revents & libc::POLLIN != 0 {
            let mut byte = [0u8; 1];
            match (&*pipe).read(&mut byte) {
                Ok(_) => return Ok((false, Some(*signal))),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }
    }
    let ready =
        stdin && fds[signals.len()].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0;
    Ok((ready, None))
}

fn poll(fds: &mut [libc::pollfd], timeout: Option<Duration>) -> io::Result<()> {
    let timeout_ms = timeout.map_or(-1, |t| {
        // Round up so a timer is never polled for early in a busy loop.
        i32::try_from(t.as_nanos().div_ceil(1_000_000)).unwrap_or(i32::MAX)
    });
    // SAFETY: `fds` is a valid, exclusively borrowed pollfd array.
    let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
    if result < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
        for fd in fds.iter_mut() {
            fd.revents = 0;
        }
    }
    Ok(())
}

fn open_append(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
}

fn append(path: &Path, bytes: &[u8]) -> io::Result<()> {
    open_append(path)?.write_all(bytes)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("effect path has no parent"))?;
    std::fs::create_dir_all(parent)?;
    let mut temp = tempfile::Builder::new()
        .prefix(".fake-tui-")
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))
        .tempfile_in(parent)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}
