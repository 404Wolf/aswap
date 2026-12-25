use crate::{Error, Result, Safe};
use std::{
    collections::{BTreeSet, HashSet},
    ffi::{OsStr, OsString},
    fmt, fs,
    io::{self, ErrorKind},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

pub(super) fn lower_priority() -> Result<()> {
    // SAFETY: these calls take only integers, with PID zero meaning ourselves.
    let nice = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 19) };
    // Linux IOPRIO_WHO_PROCESS and IOPRIO_CLASS_IDLE with data zero; other
    // systems only lower the CPU priority.
    #[cfg(target_os = "linux")]
    // SAFETY: as above.
    let ionice = unsafe { libc::syscall(libc::SYS_ioprio_set, 1, 0, 3 << 13) };
    #[cfg(not(target_os = "linux"))]
    let ionice = 0;
    if nice != 0 || ionice != 0 {
        return Err(Error("cannot lower retention I/O and CPU priority"));
    }
    Ok(())
}

pub(super) fn io_pressure() -> Result<f64> {
    parse_pressure(&fs::read_to_string("/proc/pressure/io").safe("cannot read I/O pressure")?)
}

pub(super) fn parse_pressure(text: &str) -> Result<f64> {
    text.lines()
        .find_map(|line| {
            line.strip_prefix("some ")?
                .split_whitespace()
                .find_map(|field| field.strip_prefix("avg10="))?
                .parse::<f64>()
                .ok()
        })
        .filter(|value| (0.0..=100.0).contains(value))
        .ok_or(Error("cannot read I/O pressure avg10"))
}

pub(super) fn active_agy_view_dirs() -> Result<Vec<PathBuf>> {
    active_agy_view_dirs_in(Path::new("/proc"), own_uid())
}

pub(super) fn active_agy_view_dirs_in(proc_root: &Path, uid: u32) -> Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for entry in fs::read_dir(proc_root).safe("cannot scan /proc for live agy views")? {
        let entry = entry.safe("cannot read /proc entry for live agy views")?;
        let pid = entry.file_name();
        if !pid.as_bytes().iter().all(u8::is_ascii_digit) {
            continue;
        }
        let process = entry.path();
        match may_use_store(&process, uid) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(_) if gone(&process) => continue,
            Err(_) => return Err(Error("cannot inspect process for live agy views")),
        }
        let cmdline = match fs::read(process.join("cmdline")) {
            Ok(cmdline) => cmdline,
            Err(_) if gone(&process) => continue,
            Err(_) => return Err(Error("cannot read process cmdline for live agy views")),
        };
        let mut cwd: Option<PathBuf> = None;
        for value in agy_view_dir_args(&cmdline) {
            let raw = Path::new(OsStr::from_bytes(value));
            let resolved = if raw.is_absolute() {
                raw.to_path_buf()
            } else {
                let base = match &cwd {
                    Some(c) => c.clone(),
                    None => match fs::read_link(process.join("cwd")) {
                        Ok(c) => {
                            cwd = Some(c.clone());
                            c
                        }
                        Err(_) if gone(&process) => break,
                        Err(_) => {
                            return Err(Error("cannot read process cwd for live agy views"));
                        }
                    },
                };
                base.join(raw)
            };
            if let Ok(canon) = resolved.canonicalize() {
                dirs.push(canon);
            }
            dirs.push(resolved);
        }
    }
    Ok(dirs)
}

fn agy_view_dir_args(cmdline: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut args = cmdline.split(|&b| b == 0).peekable();
    while let Some(arg) = args.next() {
        if arg == b"--" {
            break;
        }
        let value = arg
            .strip_prefix(b"--gemini_dir=")
            .or_else(|| arg.strip_prefix(b"--gemini-dir="))
            .or_else(|| arg.strip_prefix(b"--app_data_dir="))
            .or_else(|| arg.strip_prefix(b"--app-data-dir="))
            .or_else(|| {
                matches!(
                    arg,
                    b"--gemini_dir" | b"--gemini-dir" | b"--app_data_dir" | b"--app-data-dir"
                )
                .then(|| args.next())
                .flatten()
            })
            .filter(|path| !path.is_empty());
        if let Some(value) = value {
            out.push(value);
        }
    }
    out
}

pub(super) fn uses_view(
    view: &Path,
    ignored: &mut HashSet<OsString>,
) -> std::result::Result<bool, LivenessError> {
    scan(Path::new("/proc"), own_uid(), view, ignored)
}

fn own_uid() -> u32 {
    // SAFETY: geteuid takes no arguments and does not access memory.
    unsafe { libc::geteuid() }
}

pub(super) fn scan(
    proc_root: &Path,
    uid: u32,
    view: &Path,
    ignored: &mut HashSet<OsString>,
) -> std::result::Result<bool, LivenessError> {
    scan_with_access(
        proc_root,
        uid,
        view,
        ignored,
        |p| fs::read_link(p),
        |p| fs::read(p),
    )
}

pub(super) fn scan_with_access(
    proc_root: &Path,
    uid: u32,
    view: &Path,
    ignored: &mut HashSet<OsString>,
    cwd: impl Fn(&Path) -> io::Result<PathBuf>,
    environ: impl Fn(&Path) -> io::Result<Vec<u8>>,
) -> std::result::Result<bool, LivenessError> {
    let scan_error = |_| LivenessError {
        reason: PROCESS_LIVENESS_ERROR,
        blocker: None,
    };
    for entry in fs::read_dir(proc_root).map_err(scan_error)? {
        let entry = entry.map_err(scan_error)?;
        let pid = entry.file_name();
        if !pid.as_bytes().iter().all(u8::is_ascii_digit) {
            continue;
        }
        let process = entry.path();
        let inspect = || {
            process_uses_view(&process, uid, view, &cwd, &environ).or_else(|access| {
                if access.allows_cmdline_fallback()
                    && fs::read(process.join("cmdline"))
                        .is_ok_and(|cmdline| unrelated(&cmdline, view))
                {
                    Ok(ViewUse::UnreadableNonProvider)
                } else {
                    Err(access)
                }
            })
        };
        // An exec, exit or UID change can race a process attribute read.
        // Repeat the whole check before giving up on this view.
        match inspect().or_else(|_| inspect()) {
            Ok(ViewUse::Active) => return Ok(true),
            Ok(ViewUse::Inactive) => {}
            Ok(ViewUse::UnreadableNonProvider) => {
                ignored.insert(pid);
            }
            Err(access) => {
                let cmdline = fs::read(process.join("cmdline"));
                match may_use_store(&process, uid) {
                    Ok(false) => continue,
                    Err(_) if gone(&process) => continue,
                    Ok(true)
                        if access.allows_cmdline_fallback()
                            && cmdline
                                .as_ref()
                                .is_ok_and(|cmdline| unrelated(cmdline, view)) =>
                    {
                        ignored.insert(pid);
                        continue;
                    }
                    _ => {}
                }
                return Err(LivenessError {
                    reason: PROCESS_LIVENESS_ERROR,
                    blocker: Some(ProcessBlocker {
                        pid,
                        excerpt: cmdline_excerpt(&cmdline),
                        access: Some(access),
                    }),
                });
            }
        }
    }
    Ok(false)
}

enum ViewUse {
    Active,
    Inactive,
    UnreadableNonProvider,
}

fn gone(process: &Path) -> bool {
    matches!(fs::metadata(process), Err(e) if e.kind() == ErrorKind::NotFound)
}

fn may_use_store(process: &Path, uid: u32) -> io::Result<bool> {
    let status = fs::read(process.join("status"))?;
    let field = |prefix: &[u8]| {
        status
            .split(|b| *b == b'\n')
            .find_map(|line| line.strip_prefix(prefix))
    };
    let uid_fields = field(b"Uid:").ok_or_else(|| io::Error::other("missing process UIDs"))?;
    let uids: Vec<u32> = std::str::from_utf8(uid_fields)
        .ok()
        .and_then(|s| {
            s.split_ascii_whitespace()
                .map(|id| id.parse().ok())
                .collect()
        })
        .filter(|uids: &Vec<_>| uids.len() == 4)
        .ok_or_else(|| io::Error::other("invalid process UIDs"))?;
    // Runtimes are private to this Unix user. Other users' process state
    // is ordinarily unreadable. UID transitions involving this user count.
    Ok(uids.contains(&uid)
        && !matches!(
            field(b"State:\t").and_then(|s| s.first()),
            Some(b'Z' | b'X')
        )
        && field(b"Kthread:\t") != Some(b"1"))
}

fn process_uses_view(
    process: &Path,
    uid: u32,
    view: &Path,
    cwd: impl Fn(&Path) -> io::Result<PathBuf>,
    environ: impl Fn(&Path) -> io::Result<Vec<u8>>,
) -> std::result::Result<ViewUse, AccessError> {
    if !may_use_store(process, uid).map_err(|error| AccessError::new("status", error))? {
        return Ok(ViewUse::Inactive);
    }
    let cwd = cwd(&process.join("cwd")).map_err(|error| AccessError::new("cwd", error))?;
    if cwd.starts_with(view) {
        return Ok(ViewUse::Active);
    }
    let env =
        environ(&process.join("environ")).map_err(|error| AccessError::new("environ", error))?;
    for value in env.split(|b| *b == 0).filter_map(|var| {
        var.strip_prefix(b"CODEX_HOME=")
            .or_else(|| var.strip_prefix(b"CLAUDE_CONFIG_DIR="))
            .or_else(|| var.strip_prefix(b"XDG_CONFIG_HOME="))
            .filter(|path| !path.is_empty())
    }) {
        let path = cwd.join(OsStr::from_bytes(value));
        if path.starts_with(view) {
            return Ok(ViewUse::Active);
        }
        // Also recognize a provider home spelled via an alias or .. component.
        match path.canonicalize() {
            Ok(path) if path.starts_with(view) => return Ok(ViewUse::Active),
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(AccessError::new("provider home resolution", error)),
        }
    }
    match fs::read(process.join("cmdline")) {
        Ok(cmdline) => {
            for value in agy_view_dir_args(&cmdline) {
                let path = cwd.join(OsStr::from_bytes(value));
                if path.starts_with(view) {
                    return Ok(ViewUse::Active);
                }
                match path.canonicalize() {
                    Ok(path) if path.starts_with(view) => return Ok(ViewUse::Active),
                    Ok(_) => {}
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(AccessError::new("provider home resolution", error));
                    }
                }
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(AccessError::new("cmdline", error)),
    }
    Ok(ViewUse::Inactive)
}

fn unrelated(cmdline: &[u8], view: &Path) -> bool {
    let view = view.as_os_str().as_bytes();
    !(cmdline.iter().all(|&b| b == 0)
        || provider_marker(cmdline).is_some()
        || (!view.is_empty() && cmdline.windows(view.len()).any(|part| part == view)))
}

fn provider_marker(cmdline: &[u8]) -> Option<&'static str> {
    ["claude", "codex", "agy", "antigravity", "aswap", "node"]
        .into_iter()
        .find(|name| {
            cmdline
                .windows(name.len())
                .any(|part| part.eq_ignore_ascii_case(name.as_bytes()))
        })
}

const FD_LIVENESS_ERROR: &str = "cannot establish file descriptor liveness";
const PROCESS_LIVENESS_ERROR: &str = "cannot establish process liveness";

#[derive(Debug)]
struct AccessError {
    field: &'static str,
    kind: ErrorKind,
}

impl AccessError {
    fn new(field: &'static str, error: io::Error) -> Self {
        Self {
            field,
            kind: error.kind(),
        }
    }

    fn allows_cmdline_fallback(&self) -> bool {
        matches!(self.field, "cwd" | "environ") && self.kind == ErrorKind::PermissionDenied
    }
}

#[derive(Debug)]
pub(super) struct LivenessError {
    pub(super) reason: &'static str,
    pub(super) blocker: Option<ProcessBlocker>,
}

#[derive(Debug)]
pub(super) struct ProcessBlocker {
    pid: OsString,
    excerpt: String,
    access: Option<AccessError>,
}

impl fmt::Display for ProcessBlocker {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            out,
            "PID {}, cmdline excerpt {}",
            self.pid.to_string_lossy(),
            self.excerpt
        )?;
        if let Some(access) = &self.access {
            write!(out, ", {} {:?}", access.field, access.kind)?;
        }
        Ok(())
    }
}

impl From<LivenessError> for Error {
    fn from(error: LivenessError) -> Self {
        Error(error.reason)
    }
}

fn cmdline_excerpt(cmdline: &io::Result<Vec<u8>>) -> String {
    let data = match cmdline {
        Ok(data) if data.iter().any(|&b| b != 0) => data,
        Ok(_) => return "<empty>".into(),
        Err(error) => return format!("<unreadable: {:?}>", error.kind()),
    };
    // Arguments and unfamiliar executable names can contain credentials.
    // Only a recognized basename and fixed provider markers are reportable.
    let argv0 = data
        .split(|&b| matches!(b, 0 | b':' | b' '))
        .next()
        .unwrap_or_default();
    let basename = argv0.rsplit(|&b| b == b'/').next().unwrap_or_default();
    let name = [
        "sshd",
        "sshd-session",
        "ssh-agent",
        "sftp-server",
        "systemd",
        "(sd-pam)",
        "claude",
        "codex",
        "agy",
        ".agy-wrapped",
        "antigravity",
        "aswap",
        "node",
    ]
    .into_iter()
    .find(|name| basename.eq_ignore_ascii_case(name.as_bytes()))
    .unwrap_or("<argv0 redacted>");
    match provider_marker(data) {
        Some(marker) => format!("{name} (marker {marker})"),
        None => name.into(),
    }
}

struct UnreadableFds {
    pid: OsString,
    path: PathBuf,
    cmdline: io::Result<Vec<u8>>,
}

pub(super) struct Fds {
    paths: BTreeSet<PathBuf>,
    unreadable: Vec<UnreadableFds>,
    uid: u32,
}

impl Fds {
    pub(super) fn for_paths(roots: &[&Path]) -> Result<Self> {
        Self::read(
            Path::new("/proc"),
            own_uid(),
            roots,
            Some(std::process::id()),
        )
        .safe("cannot scan process file descriptors")
    }

    pub(super) fn read(
        proc_root: &Path,
        uid: u32,
        roots: &[&Path],
        skip_pid: Option<u32>,
    ) -> io::Result<Self> {
        Self::read_with_links(proc_root, uid, roots, skip_pid, |path| fs::read_link(path))
    }

    pub(super) fn read_with_links(
        proc_root: &Path,
        uid: u32,
        roots: &[&Path],
        skip_pid: Option<u32>,
        mut read_link: impl FnMut(&Path) -> io::Result<PathBuf>,
    ) -> io::Result<Self> {
        let mut fds = Self {
            paths: BTreeSet::new(),
            unreadable: Vec::new(),
            uid,
        };
        let skip_pid = skip_pid.map(|pid| pid.to_string());
        for entry in fs::read_dir(proc_root)? {
            let entry = entry?;
            let pid = entry.file_name();
            if !pid.as_bytes().iter().all(u8::is_ascii_digit) || pid.to_str() == skip_pid.as_deref()
            {
                continue;
            }
            let process = entry.path();
            match may_use_store(&process, uid) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) if gone(&process) => continue,
                Err(error) => return Err(error),
            }
            match fds.read_process(&process, roots, &mut read_link) {
                Ok(()) => {}
                Err(_) if gone(&process) => {}
                Err(error) if error.kind() == ErrorKind::PermissionDenied => {
                    let cmdline = fs::read(process.join("cmdline"));
                    fds.unreadable.push(UnreadableFds {
                        pid,
                        path: process,
                        cmdline,
                    });
                }
                Err(error) => return Err(error),
            }
        }
        Ok(fds)
    }

    fn read_process(
        &mut self,
        process: &Path,
        roots: &[&Path],
        mut read_link: impl FnMut(&Path) -> io::Result<PathBuf>,
    ) -> io::Result<()> {
        for fd in fs::read_dir(process.join("fd"))? {
            let path = match read_link(&fd?.path()) {
                Ok(path) => path,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let bytes = path.as_os_str().as_bytes();
            let actual = Path::new(OsStr::from_bytes(
                bytes.strip_suffix(b" (deleted)").unwrap_or(bytes),
            ));
            if roots.iter().any(|root| actual.starts_with(root)) {
                self.paths.insert(actual.to_owned());
            }
        }
        Ok(())
    }

    pub(super) fn uses_view(
        &self,
        view: &Path,
        ignored: &mut HashSet<OsString>,
    ) -> std::result::Result<bool, LivenessError> {
        if self
            .paths
            .range(view.to_owned()..)
            .next()
            .is_some_and(|path| path.starts_with(view))
        {
            return Ok(true);
        }
        for entry in &self.unreadable {
            if entry
                .cmdline
                .as_ref()
                .is_ok_and(|cmdline| unrelated(cmdline, view))
            {
                ignored.insert(entry.pid.clone());
                continue;
            }
            // A process can exit or exec between inspecting status, reading
            // its descriptors and reading cmdline. Do not let an ambiguous
            // observation stay in the batch-wide snapshot indefinitely.
            let cmdline = fs::read(entry.path.join("cmdline"));
            match may_use_store(&entry.path, self.uid) {
                Ok(false) => continue,
                Err(_) if gone(&entry.path) => continue,
                Ok(true)
                    if cmdline
                        .as_ref()
                        .is_ok_and(|cmdline| unrelated(cmdline, view)) =>
                {
                    ignored.insert(entry.pid.clone());
                }
                Ok(true) | Err(_) => {
                    return Err(LivenessError {
                        reason: FD_LIVENESS_ERROR,
                        blocker: Some(ProcessBlocker {
                            pid: entry.pid.clone(),
                            excerpt: cmdline_excerpt(&cmdline),
                            access: None,
                        }),
                    });
                }
            }
        }
        Ok(false)
    }
}
