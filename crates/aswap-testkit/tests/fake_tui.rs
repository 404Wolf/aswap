//! Drive the fake-tui binary in a real PTY.

use aswap_testkit::fake_tui::{ARGV_LOG_ENV, CLEAR, HOME_ENV, INPUT_LOG_ENV, SCENARIO_ENV};
use aswap_testkit::{TempHome, process, scenario_path, stream};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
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
    reaped: bool,
}

impl Pty {
    fn spawn(mut command: Command) -> Self {
        let (master, slave) = open_pty();
        assert!(canonical(&master), "a fresh PTY starts canonical");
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
            reaped: false,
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

    fn running(&self) -> bool {
        !process::exited_unreaped(self.child.id()).unwrap()
    }

    /// Wait for the exit without reaping, kill the (still reserved) group,
    /// then reap.
    fn wait(&mut self) -> ExitStatus {
        wait_exit(&mut self.child, &mut self.reaped)
    }

    fn canonical(&self) -> bool {
        canonical(&self.master)
    }

    /// Wait until the fake has put the terminal in raw mode.
    fn wait_raw(&self) {
        let deadline = Instant::now() + DEADLINE;
        while self.canonical() {
            assert!(Instant::now() < deadline, "fake-tui never entered raw mode");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

/// Whether the PTY's line discipline is canonical (on Linux the master
/// reports the pair's settings).
fn canonical(master: &File) -> bool {
    // SAFETY: tcgetattr fills an initialized termios.
    let mut termios: libc::termios = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::tcgetattr(master.as_raw_fd(), &mut termios) },
        0
    );
    termios.c_lflag & libc::ICANON != 0
}

impl Drop for Pty {
    fn drop(&mut self) {
        if !self.reaped {
            // The child leads its own group and is not reaped yet.
            let _ = process::kill_group_and_reap(&mut self.child);
        }
    }
}

fn wait_exit(child: &mut Child, reaped: &mut bool) -> ExitStatus {
    let deadline = Instant::now() + DEADLINE;
    while !process::exited_unreaped(child.id()).unwrap() {
        assert!(Instant::now() < deadline, "fake-tui did not exit");
        std::thread::sleep(Duration::from_millis(5));
    }
    *reaped = true;
    process::kill_group_and_reap(child).unwrap()
}

/// A PTY pair with an 80x24 window: (master, slave). Both descriptors are
/// close-on-exec from the start (std opens with O_CLOEXEC; `openpty(3)`
/// does not), so children spawned concurrently by other tests never
/// inherit them and a closed master really hangs up.
fn open_pty() -> (File, File) {
    let master = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open("/dev/ptmx")
        .expect("open /dev/ptmx");
    let fd = master.as_raw_fd();
    let mut name = [0 as libc::c_char; 128];
    // SAFETY: plain calls on a valid master descriptor; ptsname_r writes a
    // NUL-terminated name into `name`.
    unsafe {
        assert_eq!(libc::grantpt(fd), 0, "grantpt");
        assert_eq!(libc::unlockpt(fd), 0, "unlockpt");
        assert_eq!(
            libc::ptsname_r(fd, name.as_mut_ptr(), name.len()),
            0,
            "ptsname_r"
        );
    }
    // SAFETY: ptsname_r succeeded, so `name` is a C string.
    let path = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) };
    let slave = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(OsStr::from_bytes(path.to_bytes()))
        .expect("open PTY slave");
    let size = libc::winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCSWINSZ reads a valid winsize.
    assert_eq!(unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &size) }, 0);
    (master, slave)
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
    // Nothing at all was written before the first screen.
    assert!(
        pty.output()
            .starts_with(format!("{CLEAR}ready after a slow start").as_bytes())
    );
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
    assert!(pty.running());
    // Give a broken wedge time to read; a correct one never does.
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(read(&logs.input), "", "a wedged fake reads no input");
    assert!(pty.running());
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

#[test]
fn type_ahead_in_one_write_reaches_the_next_state() {
    let home = TempHome::new().unwrap();
    let (command, logs) = fake(&home, "basic", &[]);
    let mut pty = Pty::spawn(command);
    pty.expect("(idle prompt)");
    // One write: the ESC must reach the stats state, not be dropped.
    pty.send("/stats\r\u{1b}");
    pty.expect("window A   42% used");
    pty.expect("(idle prompt)");
    pty.send("/quit\r");
    assert_eq!(pty.wait().code(), Some(0));
    assert_eq!(read(&logs.input), "/stats\r\u{1b}/quit\r");
}

/// Write an inline synthetic scenario into the temp home.
fn inline_scenario(home: &TempHome, name: &str, text: &str) -> PathBuf {
    let path = home.root().join(format!("{name}.toml"));
    std::fs::write(&path, text).unwrap();
    path
}

#[test]
fn type_ahead_typed_during_boot_reaches_the_next_state() {
    let home = TempHome::new().unwrap();
    let scenario = inline_scenario(
        &home,
        "boot",
        r#"
        name = "boot"
        start = "boot"
        [states.boot]
        screen = "BOOTING"
        after = { ms = 1500, goto = "idle" }
        [states.idle]
        screen = "IDLE"
        on = [{ input = "/stats\r", goto = "stats" }]
        [states.stats]
        screen = "STATS"
        on = [{ input = "q", effects = [{ kind = "exit", code = 0 }] }]
        "#,
    );
    let logs = home.root().join("input.log");
    let mut command = home.command(FAKE_TUI);
    command
        .env(SCENARIO_ENV, &scenario)
        .env(INPUT_LOG_ENV, &logs);
    let mut pty = Pty::spawn(command);
    pty.expect("BOOTING");
    pty.wait_raw();
    pty.send("/stats\r");
    // The boot state (no input transitions) has read the input before its
    // timer fired: it is pending when idle is entered.
    let deadline = Instant::now() + DEADLINE;
    while read(&logs) != "/stats\r" {
        assert!(Instant::now() < deadline, "input never read");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        find(&pty.output(), b"IDLE").is_none(),
        "boot timer fired too early for this test"
    );
    pty.expect("IDLE");
    pty.expect("STATS");
    pty.send("q");
    assert_eq!(pty.wait().code(), Some(0));
}

#[test]
fn unmatched_input_does_not_leak_into_a_later_notice() {
    let home = TempHome::new().unwrap();
    let scenario = inline_scenario(
        &home,
        "notice",
        r#"
        name = "notice"
        start = "idle"
        [states.idle]
        screen = "IDLE"
        on = [{ input = "/stats\r", goto = "idle" }]
        after = { ms = 1000, goto = "limit" }
        [states.limit]
        screen = "LIMIT-NOTICE press enter"
        on = [
          { input = "\r", goto = "dismissed" },
          { input = "?", effects = [{ kind = "output", text = "[still up]" }] },
        ]
        [states.dismissed]
        screen = "DISMISSED"
        on = [{ input = "q", effects = [{ kind = "exit", code = 0 }] }]
        "#,
    );
    let mut command = home.command(FAKE_TUI);
    command.env(SCENARIO_ENV, &scenario);
    let mut pty = Pty::spawn(command);
    pty.expect("IDLE");
    pty.wait_raw();
    // A prompt the idle state does not handle, submitted with Enter.
    pty.send("hello there\r");
    pty.expect("LIMIT-NOTICE press enter");
    // Input is processed in order: had the stale Enter carried over, the
    // notice would be gone before this probe is read.
    pty.send("?");
    pty.expect("[still up]");
    assert!(find(&pty.output(), b"DISMISSED").is_none());
    pty.send("\r");
    pty.expect("DISMISSED");
    pty.send("q");
    assert_eq!(pty.wait().code(), Some(0));
}

#[test]
fn eof_on_stdin_exits_zero() {
    let home = TempHome::new().unwrap();
    let (mut command, _) = fake(&home, "basic", &[]);
    let output = command.stdin(Stdio::null()).output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&output.stdout).contains("starting..."));
}

#[test]
fn eio_when_the_master_closes_exits_zero() {
    let home = TempHome::new().unwrap();
    let (mut command, _) = fake(&home, "basic", &[]);
    let (mut master, slave) = open_pty();
    // No controlling terminal (no setsid), so closing the master sends no
    // SIGHUP: the fake sees EIO on its next read.
    command
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave))
        .process_group(0);
    let mut child = command.spawn().unwrap();
    drop(command);
    let mut seen = Vec::new();
    let mut buffer = [0u8; 1024];
    while find(&seen, b"(idle prompt)").is_none() {
        let read = master.read(&mut buffer).unwrap();
        assert!(read > 0, "fake-tui closed before the idle prompt");
        seen.extend_from_slice(&buffer[..read]);
    }
    drop(master);
    let mut reaped = false;
    assert_eq!(wait_exit(&mut child, &mut reaped).code(), Some(0));
}

#[test]
fn alt_screen_home_env_and_timer_effects() {
    let home = TempHome::new().unwrap();
    let dir = home.dir("kind-dir").unwrap();
    let scenario = home.root().join("misc.toml");
    std::fs::write(
        &scenario,
        r#"
        name = "misc"
        start = "a"
        alt_screen = true
        home_env = "SYNTHETIC_KIND_DIR"
        [states.a]
        screen = "A"
        on = [{ input = "q", effects = [{ kind = "exit", code = 0 }] }]
        after = { ms = 10, effects = [
            { kind = "write", path = "state/t.txt", contents = "timer {gen}" },
            { kind = "output", text = "[timer]" },
        ] }
        "#,
    )
    .unwrap();
    let mut command = home.command(FAKE_TUI);
    command
        .env(SCENARIO_ENV, &scenario)
        .env("SYNTHETIC_KIND_DIR", &dir);
    let mut pty = Pty::spawn(command);
    pty.expect("[timer]");
    // Written under home_env's directory, atomically (no temp file left).
    assert_eq!(read(&dir.join("state/t.txt")), "timer 1");
    let names: Vec<_> = std::fs::read_dir(dir.join("state"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["t.txt"]);
    pty.send("q");
    assert_eq!(pty.wait().code(), Some(0));
    let output = pty.output();
    assert!(output.starts_with(b"\x1b[?1049h"));
    assert!(output.ends_with(b"\x1b[?1049l"));

    // home_env names a variable that is not set: setup failure.
    let output = home
        .command(FAKE_TUI)
        .env(SCENARIO_ENV, &scenario)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("SYNTHETIC_KIND_DIR is not set"));
}

#[test]
fn commands_typed_together_run_in_typed_order() {
    let home = TempHome::new().unwrap();
    let (command, _) = fake(&home, "basic", &[]);
    let mut pty = Pty::spawn(command);
    pty.expect("(idle prompt)");
    // `/fail` is listed after `/quit` in the scenario but typed first.
    pty.send("/fail\r/quit\r");
    assert_eq!(pty.wait().code(), Some(7));
}
