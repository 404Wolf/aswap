//! Drive the fake-tui binary in a real PTY.

use aswap_testkit::fake_tui::{ARGV_LOG_ENV, HOME_ENV, INPUT_LOG_ENV, SCENARIO_ENV};
use aswap_testkit::{TempHome, scenario_path, stream};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const FAKE_TUI: &str = env!("CARGO_BIN_EXE_fake-tui");
/// Failure deadline only: every wait returns as soon as its condition holds.
const DEADLINE: Duration = Duration::from_secs(20);

struct Output {
    bytes: Mutex<Vec<u8>>,
    grew: Condvar,
}

/// The fake running on a fresh PTY as session leader.
struct Pty {
    master: File,
    child: Child,
    output: Arc<Output>,
    /// Matches are searched after this offset, so waits are ordered.
    cursor: usize,
}

impl Pty {
    fn spawn(mut command: Command) -> Self {
        let (mut master_fd, mut slave_fd) = (-1, -1);
        let size = libc::winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: openpty writes two fresh descriptors; the name and termios
        // arguments are optional.
        let rc = unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null(),
                &size,
            )
        };
        assert_eq!(rc, 0, "openpty: {}", std::io::Error::last_os_error());
        // SAFETY: both descriptors were just opened and are owned here.
        let (master, slave) =
            unsafe { (File::from_raw_fd(master_fd), File::from_raw_fd(slave_fd)) };
        command
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave));
        // SAFETY: setsid and ioctl are async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().expect("spawn fake-tui");
        // Drop the parent's slave copies (held by `command`) so the master
        // sees EIO once the child exits.
        drop(command);
        let output = Arc::new(Output {
            bytes: Mutex::new(Vec::new()),
            grew: Condvar::new(),
        });
        let mut reader = master.try_clone().unwrap();
        let sink = Arc::clone(&output);
        std::thread::spawn(move || {
            let mut buffer = [0u8; 4096];
            loop {
                let read = match reader.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => read,
                };
                sink.bytes
                    .lock()
                    .unwrap()
                    .extend_from_slice(&buffer[..read]);
                sink.grew.notify_all();
            }
        });
        Self {
            master,
            child,
            output,
            cursor: 0,
        }
    }

    /// Wait until `needle` appears after the cursor; move the cursor past it.
    fn expect(&mut self, needle: &str) {
        let deadline = Instant::now() + DEADLINE;
        let mut bytes = self.output.bytes.lock().unwrap();
        loop {
            if let Some(at) = find(&bytes[self.cursor..], needle.as_bytes()) {
                self.cursor += at + needle.len();
                return;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "timed out waiting for {needle:?}; output after cursor: {:?}",
                String::from_utf8_lossy(&bytes[self.cursor..])
            );
            bytes = self.output.grew.wait_timeout(bytes, left).unwrap().0;
        }
    }

    fn send(&mut self, bytes: &str) {
        self.master.write_all(bytes.as_bytes()).unwrap();
    }

    fn output(&self) -> Vec<u8> {
        self.output.bytes.lock().unwrap().clone()
    }

    fn pid(&self) -> libc::pid_t {
        self.child.id() as libc::pid_t
    }

    fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + DEADLINE;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "fake-tui did not exit");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn canonical(&self) -> bool {
        // SAFETY: on Linux the master reports the pair's line discipline.
        let mut termios: libc::termios = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::tcgetattr(self.master.as_raw_fd(), &mut termios) },
            0
        );
        termios.c_lflag & libc::ICANON != 0
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        // SAFETY: the child leads its own session and process group.
        unsafe { libc::kill(-self.pid(), libc::SIGKILL) };
        let _ = self.child.wait();
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

struct Logs {
    input: PathBuf,
    argv: PathBuf,
}

fn fake(home: &TempHome, scenario: &str, args: &[&str]) -> (Command, Logs) {
    let logs = Logs {
        input: home.root().join("input.log"),
        argv: home.root().join("argv.log"),
    };
    let mut command = home.command(FAKE_TUI);
    command
        .args(args)
        .env(SCENARIO_ENV, scenario_path(scenario))
        .env(INPUT_LOG_ENV, &logs.input)
        .env(ARGV_LOG_ENV, &logs.argv)
        .env(HOME_ENV, home.home());
    (command, logs)
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

#[test]
fn screens_transitions_input_log_and_raw_mode() {
    let home = TempHome::new().unwrap();
    let (command, logs) = fake(&home, "basic", &["--resume", "session-0001"]);
    let mut pty = Pty::spawn(command);
    assert!(pty.canonical(), "a fresh PTY starts canonical");
    pty.expect("starting...");
    pty.expect("(idle prompt)"); // timer transition
    assert!(!pty.canonical(), "the fake runs in raw mode");
    pty.send("/stats\r");
    pty.expect("window A   42% used");
    pty.send("\u{1b}");
    pty.expect("(idle prompt)");
    pty.send("/quit\r");
    assert_eq!(pty.wait().code(), Some(0));
    assert!(pty.canonical(), "terminal attributes are restored at exit");
    assert_eq!(read(&logs.input), "/stats\r\u{1b}/quit\r");
    let argv: serde_json::Value = serde_json::from_str(read(&logs.argv).trim()).unwrap();
    assert_eq!(
        argv["args"],
        serde_json::json!(["--resume", "session-0001"])
    );
    assert_eq!(argv["pid"], pty.pid());
}

#[test]
fn exit_effect_sets_status() {
    let home = TempHome::new().unwrap();
    let (command, _) = fake(&home, "basic", &[]);
    let mut pty = Pty::spawn(command);
    pty.expect("(idle prompt)");
    pty.send("/fail\r");
    assert_eq!(pty.wait().code(), Some(7));
}

#[test]
fn sigterm_exits_143_and_restores_terminal() {
    let home = TempHome::new().unwrap();
    let (command, _) = fake(&home, "basic", &[]);
    let mut pty = Pty::spawn(command);
    pty.expect("(idle prompt)");
    // SAFETY: signals the child we spawned.
    unsafe { libc::kill(pty.pid(), libc::SIGTERM) };
    assert_eq!(pty.wait().code(), Some(128 + libc::SIGTERM));
    assert!(pty.canonical());
}

#[test]
fn slow_start_prints_nothing_before_the_delay() {
    let home = TempHome::new().unwrap();
    let (command, _) = fake(&home, "slow-start", &[]);
    let started = Instant::now();
    let mut pty = Pty::spawn(command);
    pty.expect("ready after a slow start");
    assert!(started.elapsed() >= Duration::from_millis(300));
    pty.send("/quit\r");
    assert_eq!(pty.wait().code(), Some(0));
}

#[test]
fn side_effects_rotate_logout_limit_and_transcript() {
    let home = TempHome::new().unwrap();
    let (command, _) = fake(&home, "side-effects", &[]);
    let mut pty = Pty::spawn(command);
    let creds = home.home().join("auth/creds.json");
    pty.expect("(idle prompt)");

    pty.send("/rotate\r");
    pty.expect("[rotated 1]");
    let first: serde_json::Value = serde_json::from_str(&read(&creds)).unwrap();
    assert_eq!(first["token"], "synthetic-1");
    assert_eq!(first["pid"], pty.pid());
    pty.send("/rotate\r");
    pty.expect("[rotated 2]");
    assert!(read(&creds).contains("synthetic-2"));
    let mode =
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&creds).unwrap().permissions());
    assert_eq!(mode & 0o777, 0o600);

    pty.send("/work\r");
    pty.expect("Synthetic limit reached");
    pty.send("/back\r");
    pty.expect("(idle prompt)");
    pty.send("/work\r");
    pty.expect("Synthetic limit reached");
    let transcript = read(&home.home().join("transcripts/session.jsonl"));
    assert_eq!(transcript.lines().count(), 2);
    assert!(
        transcript
            .lines()
            .all(|l| l == r#"{"type":"limit","synthetic":true}"#)
    );

    pty.send("/back\r");
    pty.expect("(idle prompt)");
    pty.send("/logout\r");
    pty.expect("Not logged in");
    assert!(!creds.exists());
    pty.send("/quit\r");
    assert_eq!(pty.wait().code(), Some(0));
}

#[test]
fn numbered_stream_is_contiguous() {
    let home = TempHome::new().unwrap();
    let (command, _) = fake(&home, "stream", &[]);
    let mut pty = Pty::spawn(command);
    pty.expect(&stream::line(stream::DEFAULT_PREFIX, 200));
    pty.send("/stop\r");
    pty.expect("stopped");
    let span = stream::check_from_start(&pty.output(), stream::DEFAULT_PREFIX).unwrap();
    assert!(span.last >= 200, "{span:?}");
    pty.send("/quit\r");
    assert_eq!(pty.wait().code(), Some(0));
    // Nothing streamed after the stop.
    let after = stream::check(&pty.output(), stream::DEFAULT_PREFIX).unwrap();
    assert_eq!(after, span);
}

#[test]
fn wedge_ignores_input_and_sigterm_until_killed() {
    let home = TempHome::new().unwrap();
    let (command, logs) = fake(&home, "wedge", &[]);
    let mut pty = Pty::spawn(command);
    pty.expect("wedged");
    pty.send("/anything\r");
    // SIGTERM is ignored: with SIG_IGN the kernel discards it when sent, so
    // the process is still running once kill() returns.
    // SAFETY: signals the child we spawned.
    unsafe { libc::kill(pty.pid(), libc::SIGTERM) };
    assert!(pty.child.try_wait().unwrap().is_none());
    // Give a broken wedge time to read; a correct one never does.
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(read(&logs.input), "", "a wedged fake reads no input");
    assert!(pty.child.try_wait().unwrap().is_none());
    // SAFETY: the child leads its own process group.
    unsafe { libc::kill(-pty.pid(), libc::SIGKILL) };
    assert_eq!(pty.wait().signal(), Some(libc::SIGKILL));
}

#[test]
fn version_flag_prints_and_exits() {
    let home = TempHome::new().unwrap();
    let (mut command, logs) = fake(&home, "basic", &["--version"]);
    let output = command.stdin(Stdio::null()).output().unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "synthetic-tui 1.2.3\n"
    );
    assert!(read(&logs.argv).contains("--version"));
}

#[test]
fn bad_setup_fails_with_status_2() {
    let home = TempHome::new().unwrap();
    let output = home
        .command(FAKE_TUI)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains(SCENARIO_ENV));

    let bad = home.root().join("bad.toml");
    std::fs::write(&bad, "name = \"bad\"\nstart = \"missing\"\n[states.a]\n").unwrap();
    let output = home
        .command(FAKE_TUI)
        .env(SCENARIO_ENV, &bad)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("start state `missing`"));
}
