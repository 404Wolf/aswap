//! A throwaway Postgres that listens on a unix socket only.
//!
//! `initdb` + `postgres` from `PATH` (nixpkgs `postgresql` in the dev shell
//! and the Nix checks) or from `$ASWAP_TEST_PG_BINDIR`. The server runs with
//! `listen_addresses=''` (no TCP at all), trust auth on a socket inside a
//! private temporary directory, in its own process group, and is stopped
//! and removed on drop.
//!
//! The server is spawned from a dedicated keeper thread that lives as long
//! as the `TempPg`, because `PR_SET_PDEATHSIG` fires when the *thread* that
//! forked exits. So a `TempPg` may be shared between tests: it survives the
//! test thread that created it, and still dies with the test process (the
//! keeper thread ends with it).
//!
//! Statics are never dropped, so a `TempPg` left in a `static` leaks its
//! temporary directory (data and socket) at process exit, although the
//! server itself is killed. Share it as `static Mutex<Option<TempPg>>` and
//! `take()` it in the last test that uses it, so `Drop` stops the server
//! and removes the directory.
//!
//! When the binaries are missing, [`TempPg::start_or_skip`] prints a clear
//! skip message and returns `None`, unless `ASWAP_TEST_REQUIRE_PG=1`
//! (set by the Nix checks) makes a missing Postgres a test failure.

use std::fs::File;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const BINDIR_ENV: &str = "ASWAP_TEST_PG_BINDIR";
pub const REQUIRE_ENV: &str = "ASWAP_TEST_REQUIRE_PG";

const USER: &str = "aswap_test";
const DATABASE: &str = "postgres";
const PORT: u16 = 5432;
const START_TIMEOUT: Duration = Duration::from_secs(60);
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
/// `sun_path` holds 108 bytes including the terminating NUL.
const SOCKET_PATH_MAX: usize = 107;

/// A running private Postgres.
#[derive(Debug)]
pub struct TempPg {
    bindir: PathBuf,
    /// Postmaster PID (also its process group ID).
    pid: u32,
    /// Dropping this tells the keeper thread to stop the server.
    stop: Option<mpsc::Sender<()>>,
    keeper: Option<JoinHandle<()>>,
    /// Declared last: removed after the server is stopped.
    root: tempfile::TempDir,
}

impl TempPg {
    /// Start a server, or explain why not.
    pub fn start() -> io::Result<Self> {
        let bindir = find_bindir().map_err(|missing| {
            io::Error::new(io::ErrorKind::NotFound, format!("{missing} not found"))
        })?;
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return Err(io::Error::other("postgres refuses to run as root"));
        }
        let root = tempfile::Builder::new().prefix("aswap-pg-").tempdir()?;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))?;
        let socket = root.path().join("sock");
        std::fs::create_dir(&socket)?;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o700))?;
        let socket_file = socket.join(format!(".s.PGSQL.{PORT}"));
        if socket_file.as_os_str().len() > SOCKET_PATH_MAX {
            return Err(io::Error::other(format!(
                "socket path too long ({} bytes): set TMPDIR to a shorter directory",
                socket_file.as_os_str().len()
            )));
        }
        let data = root.path().join("data");
        let log = root.path().join("server.log");

        let status = Command::new(bindir.join("initdb"))
            .args([
                "--auth=trust",
                "--no-sync",
                "--no-instructions",
                "--encoding=UTF8",
            ])
            .args(["--locale=C", "--username", USER, "--pgdata"])
            .arg(&data)
            .stdin(Stdio::null())
            .stdout(File::create(root.path().join("initdb.log"))?)
            .stderr(Stdio::from(File::create(root.path().join("initdb.err"))?))
            .status()?;
        if !status.success() {
            let detail = tail(&root.path().join("initdb.err"));
            return Err(io::Error::other(format!(
                "initdb failed ({status}): {detail}"
            )));
        }

        let mut command = Command::new(bindir.join("postgres"));
        command
            .arg("-D")
            .arg(&data)
            .arg("-k")
            .arg(&socket)
            .args(["-p", &PORT.to_string(), "-F"])
            .args(["-c", "listen_addresses="])
            .args(["-c", "unix_socket_permissions=0700"])
            .args(["-c", "logging_collector=off"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(File::create(&log)?))
            .process_group(0);
        #[cfg(target_os = "linux")]
        {
            let parent = std::process::id();
            // SAFETY: prctl and getppid are async-signal-safe.
            unsafe {
                command.pre_exec(move || {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    // The parent may have died before prctl took effect.
                    if libc::getppid() as u32 != parent {
                        return Err(io::Error::other("parent exited during spawn"));
                    }
                    Ok(())
                });
            }
        }
        let (stop, stopped) = mpsc::channel::<()>();
        let (started_tx, started) = mpsc::channel::<io::Result<u32>>();
        let keeper = std::thread::Builder::new()
            .name("temp-pg-keeper".into())
            .spawn(move || keep(command, started_tx, stopped))?;
        let pid = match started.recv() {
            Ok(Ok(pid)) => pid,
            Ok(Err(error)) => {
                let _ = keeper.join();
                return Err(error);
            }
            Err(_) => return Err(io::Error::other("TempPg keeper thread died")),
        };
        let pg = Self {
            bindir,
            pid,
            stop: Some(stop),
            keeper: Some(keeper),
            root,
        };
        pg.wait_ready(&data, &log)?;
        Ok(pg)
    }

    /// Start a server, or print why the calling test is skipped and return
    /// `None`. With `ASWAP_TEST_REQUIRE_PG=1` a failure panics instead.
    ///
    /// # Panics
    ///
    /// When Postgres is required and cannot start.
    pub fn start_or_skip(test: &str) -> Option<Self> {
        match Self::start() {
            Ok(pg) => Some(pg),
            Err(error) if std::env::var_os(REQUIRE_ENV).is_some_and(|v| v == "1") => {
                panic!("{test}: Postgres is required ({REQUIRE_ENV}=1) but did not start: {error}")
            }
            Err(error) => {
                eprintln!(
                    "skipping {test}: no test Postgres ({error}); put nixpkgs postgresql's \
                     initdb and postgres on PATH (nix develop) or set {BINDIR_ENV}"
                );
                None
            }
        }
    }

    /// Directory holding the server's unix socket.
    pub fn socket_dir(&self) -> PathBuf {
        self.root.path().join("sock")
    }

    pub fn port(&self) -> u16 {
        PORT
    }

    pub fn user(&self) -> &str {
        USER
    }

    pub fn database(&self) -> &str {
        DATABASE
    }

    /// libpq key/value connection string (unix socket).
    pub fn conninfo(&self) -> String {
        format!(
            "host={} port={PORT} user={USER} dbname={DATABASE}",
            self.socket_dir().display()
        )
    }

    /// Directory of the Postgres binaries in use.
    pub fn bindir(&self) -> &Path {
        &self.bindir
    }

    /// PID of the postmaster.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Run SQL with `psql` and return its unaligned, tuples-only output.
    pub fn psql(&self, sql: &str) -> io::Result<String> {
        let output = Command::new(self.bindir.join("psql"))
            .args(["-X", "-A", "-t", "-v", "ON_ERROR_STOP=1", "-h"])
            .arg(self.socket_dir())
            .args([
                "-p",
                &PORT.to_string(),
                "-U",
                USER,
                "-d",
                DATABASE,
                "-c",
                sql,
            ])
            .env_remove("PGPASSWORD")
            .stdin(Stdio::null())
            .output()?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "psql failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    /// Poll `postmaster.pid` until its status line reads `ready`.
    fn wait_ready(&self, data: &Path, log: &Path) -> io::Result<()> {
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            // Not reaped here: only the keeper thread reaps, after it has
            // killed the group.
            if crate::process::exited_unreaped(self.pid)? {
                return Err(io::Error::other(format!("postgres exited: {}", tail(log))));
            }
            let pidfile = std::fs::read_to_string(data.join("postmaster.pid")).unwrap_or_default();
            // Line 8 is the postmaster status (`starting`, `ready`, ...).
            if pidfile.lines().nth(7).map(str::trim) == Some("ready") {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other(format!(
                    "postgres not ready after {START_TIMEOUT:?}: {}",
                    tail(log)
                )));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for TempPg {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(keeper) = self.keeper.take() {
            let _ = keeper.join();
        }
    }
}

/// The keeper thread: spawn the server, report its PID, wait for the stop
/// request (or the `TempPg` being dropped), then stop it.
fn keep(mut command: Command, started: mpsc::Sender<io::Result<u32>>, stop: mpsc::Receiver<()>) {
    let mut server = match command.spawn() {
        Ok(server) => server,
        Err(error) => {
            let _ = started.send(Err(error));
            return;
        }
    };
    let _ = started.send(Ok(server.id()));
    let _ = stop.recv();
    shutdown(&mut server);
}

/// SIGINT (fast shutdown) the postmaster, wait for it to exit without
/// reaping, SIGKILL the group (backends included), then reap.
fn shutdown(server: &mut Child) {
    // SAFETY: signals only the unreaped postmaster we started.
    unsafe { libc::kill(server.id() as libc::pid_t, libc::SIGINT) };
    let deadline = Instant::now() + STOP_TIMEOUT;
    while !crate::process::exited_unreaped(server.id()).unwrap_or(true) && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = crate::process::kill_group_and_reap(server);
}

/// The directory holding `initdb`, `postgres` and `psql`, or the name of
/// the first missing binary.
fn find_bindir() -> Result<PathBuf, String> {
    let needed = ["initdb", "postgres", "psql"];
    let candidates: Vec<PathBuf> = match std::env::var_os(BINDIR_ENV) {
        Some(dir) => vec![PathBuf::from(dir)],
        None => std::env::var_os("PATH")
            .map(|path| std::env::split_paths(&path).collect())
            .unwrap_or_default(),
    };
    for name in needed {
        if !candidates.iter().any(|dir| is_executable(&dir.join(name))) {
            return Err(format!("`{name}`"));
        }
    }
    candidates
        .into_iter()
        .find(|dir| needed.iter().all(|name| is_executable(&dir.join(name))))
        .ok_or_else(|| "initdb, postgres and psql in one directory".to_owned())
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Last lines of a Postgres log, for error messages (synthetic server, no
/// secrets).
fn tail(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(5)..].join(" | ")
}
