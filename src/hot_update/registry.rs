//! Only fixed, private filenames below a per-incarnation random directory.
//! A held lock, never kill(pid, 0), distinguishes live owners from crash debris.
use super::{REV, worker::Worker};
use crate::{Error, Result, Safe, store::Store};
use fs2::FileExt;
use ring::digest;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const REFUSED: &str = "unsafe or unavailable hot-update path";
const INVALID: &str = "invalid hot-update record";

fn owned(m: &fs::Metadata) -> bool {
    // SAFETY: geteuid takes no arguments.
    m.uid() == unsafe { libc::geteuid() }
}

// Check the symlink's parent AND the expanded target. Permit a private
// directory below a sticky shared directory such as /tmp, never a shared pin.
fn trusted(path: &Path, links: u8) -> Result<()> {
    if links > 32 || !path.is_absolute() {
        return Err(Error(REFUSED));
    }
    let mut here = PathBuf::new();
    let mut sticky = false;
    for part in path.components() {
        here.push(part);
        let m = fs::symlink_metadata(&here).safe(REFUSED)?;
        if !owned(&m) && m.uid() != 0 {
            return Err(Error(REFUSED));
        }
        if sticky && !m.is_dir() {
            return Err(Error(REFUSED));
        }
        sticky = m.is_dir() && m.mode() & 0o1000 != 0 && m.uid() == 0;
        if m.is_symlink() {
            let target = here
                .parent()
                .ok_or(Error(REFUSED))?
                .join(fs::read_link(&here).safe(REFUSED)?);
            trusted(&target, links + 1)?;
            here = fs::canonicalize(target).safe(REFUSED)?;
        } else if !sticky && m.mode() & 0o022 != 0 {
            return Err(Error(REFUSED));
        }
    }
    Ok(())
}

fn executable(pin: &Path) -> Result<PathBuf> {
    trusted(pin, 0)?;
    let path = fs::canonicalize(pin).safe(REFUSED)?;
    trusted(&path, 0)?;
    let m = fs::metadata(&path).safe(REFUSED)?;
    if !m.is_file() || m.mode() & 0o111 == 0 || m.mode() & 0o6000 != 0 {
        return Err(Error(REFUSED));
    }
    Ok(path)
}

pub(super) fn pin() -> Result<PathBuf> {
    let pin = env::var_os("ASWAP_UPDATE_BIN")
        .map(PathBuf::from)
        .ok_or(Error(
            "set ASWAP_UPDATE_BIN to the absolute trusted aswap installation path",
        ))?;
    if !cfg!(any(target_os = "linux", target_os = "macos"))
        || executable(&pin)? != fs::canonicalize(env::current_exe().safe(REFUSED)?).safe(REFUSED)?
    {
        return Err(Error(
            "hot-update requires launching the pinned aswap executable",
        ));
    }
    Ok(pin)
}

fn digest(bytes: &[u8]) -> String {
    hex(digest::digest(&digest::SHA256, bytes))
}

fn hex(d: digest::Digest) -> String {
    use std::fmt::Write;
    let mut s = String::new();
    for byte in d.as_ref() {
        let _ = write!(s, "{byte:02x}");
    }
    s
}

fn fingerprint(path: &Path) -> Result<String> {
    let mut file = File::open(path).safe(REFUSED)?;
    let mut ctx = digest::Context::new(&digest::SHA256);
    let mut buffer = [0; 65536];
    loop {
        let n = file.read(&mut buffer).safe(REFUSED)?;
        if n == 0 {
            return Ok(hex(ctx.finish()));
        }
        ctx.update(&buffer[..n]);
    }
}

fn root() -> Result<PathBuf> {
    Ok(Store::root_from_env()?.with_file_name("aswap-hot-update-v1"))
}

fn private(path: &Path) -> Result<()> {
    let m = fs::symlink_metadata(path).safe(REFUSED)?;
    if !m.is_dir() || !owned(&m) || m.mode() & 0o077 != 0 {
        return Err(Error(REFUSED));
    }
    Ok(())
}

fn open(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .safe(INVALID)?;
    let m = file.metadata().safe(INVALID)?;
    if !m.is_file() || !owned(&m) || m.mode() & 0o077 != 0 || m.nlink() != 1 || m.len() > 2048 {
        return Err(Error(INVALID));
    }
    Ok(file)
}

fn read<T: DeserializeOwned>(path: &Path) -> Result<T> {
    serde_json::from_reader(open(path)?.take(2049)).safe(INVALID)
}

fn write(dir: &Path, name: &str, value: &impl Serialize) -> Result<()> {
    private(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir).safe(REFUSED)?;
    tmp.write_all(&serde_json::to_vec(value).safe(INVALID)?)
        .safe(REFUSED)?;
    tmp.persist(dir.join(name)).safe(REFUSED)?;
    Ok(())
}

#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    pub nonce: String,
    rev: String,
    hash: String,
    expires: u64,
}

impl Request {
    pub fn valid(&self) -> bool {
        self.expires > crate::now()
            && self.expires <= crate::now().saturating_add(5)
            && self.nonce.len() == 32
            && self.nonce.bytes().all(|c| c.is_ascii_hexdigit())
            && valid_rev(&self.rev)
            && valid_hash(&self.hash)
    }

    // This runs off the PTY thread. Both the installation and the owner
    // are trusted, but an atomic deployment can overlap an update request.
    pub fn prepare(&self, pin: &Path) -> Result<Prepared> {
        let path = executable(pin)?;
        let original = identity(&path)?;
        if fingerprint(&path)? != self.hash
            || !self.valid()
            || executable(pin)? != path
            || identity(&path)? != original
        {
            return Err(Error(REFUSED));
        }
        let worker = Worker::start(&path, self.rev.clone())?;
        let ready = Prepared {
            worker,
            identity: original,
        };
        if fingerprint(&path)? != self.hash || !ready.matches(pin) {
            return Err(Error(REFUSED));
        }
        Ok(ready)
    }
}

type Identity = (u64, u64, i64, i64);
fn identity(path: &Path) -> Result<Identity> {
    let m = fs::metadata(path).safe(REFUSED)?;
    Ok((m.dev(), m.ino(), m.ctime(), m.ctime_nsec()))
}

pub(super) struct Prepared {
    pub worker: Worker,
    identity: Identity,
}
impl Prepared {
    pub fn matches(&self, pin: &Path) -> bool {
        executable(pin)
            .and_then(|p| identity(&p))
            .is_ok_and(|id| id == self.identity)
    }
}

fn valid_rev(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-.".contains(&c))
}
fn valid_hash(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    status: Status,
    pin: String,
    ack: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Status {
    pid: u32,
    role: String,
    owner_rev: String,
    worker_pid: Option<u32>,
    worker_rev: Option<String>,
    state: String,
}

pub(super) struct Registration {
    dir: tempfile::TempDir,
    _lock: File,
    record: Record,
}

impl Registration {
    pub fn new(pin: &Path, role: &str) -> Result<Self> {
        let root = root()?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)
            .safe(REFUSED)?;
        trusted(&root, 0)?;
        private(&root)?;
        let dir = tempfile::Builder::new()
            .prefix("host-")
            .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .tempdir_in(root)
            .safe(REFUSED)?;
        let lock = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(dir.path().join("live"))
            .safe(REFUSED)?;
        lock.try_lock_exclusive().safe(REFUSED)?;
        let status = Record {
            status: Status {
                pid: std::process::id(),
                role: role.into(),
                owner_rev: REV.into(),
                worker_pid: None,
                worker_rev: None,
                state: "embedded".into(),
            },
            pin: digest(pin.as_os_str().as_bytes()),
            ack: None,
        };
        write(dir.path(), "status", &status)?;
        Ok(Self {
            dir,
            _lock: lock,
            record: status,
        })
    }
    pub fn request(&self) -> Option<Request> {
        let req: Request = read(&self.dir.path().join("request")).ok()?;
        (req.valid() && Some(&req.nonce) != self.record.ack.as_ref()).then_some(req)
    }
    pub fn report(&mut self, req: Option<&Request>, worker: Option<&Worker>, ok: bool) -> bool {
        self.record.status.worker_pid = worker.map(|w| w.child.id());
        self.record.status.worker_rev = worker.map(|w| w.rev.clone());
        self.record.status.state = if ok { "active" } else { "failed" }.into();
        if let Some(req) = req {
            self.record.ack = Some(req.nonce.clone());
        }
        write(self.dir.path(), "status", &self.record).is_ok()
    }
}

fn live(dir: &Path, pin: &str) -> Option<Record> {
    private(dir).ok()?;
    let lock = open(&dir.join("live")).ok()?;
    let s: Record = read(&dir.join("status")).ok()?;
    // Only an owner's exclusive lock indicates liveness. Concurrent scanners
    // must be able to probe the same stale registration together.
    if FileExt::try_lock_shared(&lock).err()?.kind() != std::io::ErrorKind::WouldBlock
        || s.pin != pin
        || !valid_rev(&s.status.owner_rev)
        || s.status
            .worker_rev
            .as_deref()
            .is_some_and(|r| !valid_rev(r))
        || !matches!(s.status.role.as_str(), "supervisor" | "monitor")
        || !matches!(s.status.state.as_str(), "embedded" | "active" | "failed")
    {
        return None;
    }
    Some(s)
}

#[derive(Serialize)]
pub struct Report {
    mode: &'static str,
    target_rev: &'static str,
    hosts: Vec<Status>,
    #[serde(skip)]
    pub success: bool,
}

impl Report {
    pub fn text(&self) -> String {
        let mut lines = vec![format!(
            "Policy {} for {} (resource owners stay on their original builds)",
            self.mode, self.target_rev
        )];
        for host in &self.hosts {
            let worker = match (&host.worker_rev, host.worker_pid) {
                (Some(rev), Some(pid)) => format!("worker {rev} PID {pid}"),
                _ => "embedded policy".into(),
            };
            lines.push(format!(
                "{} PID {} owner {} · {} · {worker}",
                host.role, host.pid, host.owner_rev, host.state
            ));
        }
        if self.hosts.is_empty() {
            lines.push("No matching opted-in owners".into());
        }
        lines.join("\n")
    }
}

pub fn command(status: bool, dry_run: bool) -> Result<Report> {
    let pin = pin()?;
    let key = digest(pin.as_os_str().as_bytes());
    let root = root()?;
    let mut hosts = Vec::new();
    if root.try_exists().safe(REFUSED)? {
        trusted(&root, 0)?;
        private(&root)?;
        for file in fs::read_dir(&root).safe(REFUSED)? {
            let dir = file.safe(REFUSED)?.path();
            if let Some(s) = live(&dir, &key) {
                hosts.push((dir, s));
            }
        }
    }
    let mode = if status {
        "status"
    } else if dry_run {
        "dry-run"
    } else {
        "apply"
    };
    let mut success = true;
    if mode == "apply" {
        use ring::rand::{SecureRandom, SystemRandom};
        let mut bytes = [0; 16];
        SystemRandom::new()
            .fill(&mut bytes)
            .safe("cannot generate request id")?;
        let path = executable(&pin)?;
        let original = identity(&path)?;
        let hash = fingerprint(&path)?;
        if identity(&executable(&self::pin()?)?)? != original {
            return Err(Error(REFUSED));
        }
        let req = Request {
            nonce: digest(&bytes)[..32].to_owned(),
            rev: REV.into(),
            hash,
            expires: crate::now().saturating_add(5),
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        success = !hosts.is_empty();
        for (dir, s) in &mut hosts {
            s.status.state = if write(dir, "request", &req).is_ok() {
                "pending"
            } else {
                "failed"
            }
            .into();
        }
        while Instant::now() < deadline && hosts.iter().any(|(_, s)| s.status.state == "pending") {
            std::thread::sleep(Duration::from_millis(50));
            for (dir, s) in &mut hosts {
                if s.status.state != "pending" {
                    continue;
                }
                match live(dir, &key) {
                    Some(next) if next.ack.as_ref() == Some(&req.nonce) => *s = next,
                    None => s.status.state = "failed".into(),
                    _ => {}
                }
            }
        }
        success &= hosts.iter().all(|(_, s)| {
            s.status.state == "active" && s.status.worker_rev.as_deref() == Some(REV)
        });
    }
    Ok(Report {
        mode,
        target_rev: REV,
        hosts: hosts.into_iter().map(|(_, s)| s.status).collect(),
        success,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn stale_or_malformed_records_cannot_target_a_process() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        let lock = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join("live"))
            .unwrap();
        let key = digest(b"test");
        let mut record = Record {
            status: Status {
                pid: std::process::id(),
                role: "monitor".into(),
                owner_rev: "test".into(),
                worker_pid: None,
                worker_rev: None,
                state: "embedded".into(),
            },
            pin: key.clone(),
            ack: None,
        };
        write(dir, "status", &record).unwrap();
        lock.try_lock_exclusive().unwrap();
        assert!(live(dir, &key).is_some());
        assert!(live(dir, "different-installation").is_none());
        record.status.role = "invalid".into();
        write(dir, "status", &record).unwrap();
        assert!(live(dir, &key).is_none());
        write(dir, "status", &"invalid").unwrap();
        assert!(live(dir, &key).is_none());

        // Probe the unlocked record last. A concurrent fork can inherit the
        // probe's lock until exec, making an immediate reacquisition race.
        record.status.role = "monitor".into();
        write(dir, "status", &record).unwrap();
        FileExt::unlock(&lock).unwrap();
        assert!(live(dir, &key).is_none());

        // Keep a second scanner's shared probe open throughout discovery.
        let scanner = open(&dir.join("live")).unwrap();
        FileExt::try_lock_shared(&scanner).unwrap();
        assert!(live(dir, &key).is_none());
    }

    #[test]
    fn expired_and_unbounded_requests_are_rejected() {
        let mut request = Request {
            nonce: "a".repeat(32),
            rev: "test".into(),
            hash: digest(b"test"),
            expires: 0,
        };
        assert!(!request.valid());
        request.expires = u64::MAX;
        assert!(!request.valid());
        request.expires = crate::now() + 5;
        assert!(request.valid());
        request.rev = "../bad".into();
        assert!(!request.valid());
    }
}
