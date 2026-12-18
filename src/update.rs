//! Zero-downtime self-update for `aswap`.
//!
//! Design invariants:
//! - Never overwrite an executing binary in place: stage on the same filesystem,
//!   `fsync`, and swap with atomic `rename(2)`. Running sessions keep their
//!   mapped inode untouched while new invocations immediately pick up the new
//!   binary.
//! - Every candidate binary must pass SHA-256 verification (and optional Ed25519
//!   signature verification when configured or provided) before staging.
//! - Pre-swap and post-swap healthcheck gates run the candidate with a bounded
//!   timeout; post-swap failure triggers automatic atomic rollback to the
//!   previous known-good binary.
//! - Exclusive flock serialization prevents concurrent updates from racing.
//! - Nix/Home Manager installs (`/nix/store/...`) are detected and protected
//!   against accidental in-place mutation.

use crate::{Error, Result, Safe, now};
use fs2::FileExt;
use ring::{digest, signature};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub const DEFAULT_HEALTHCHECK_TIMEOUT_SECS: u64 = 10;
const MIN_HEALTHCHECK_TIMEOUT_SECS: u64 = 1;
const MAX_HEALTHCHECK_TIMEOUT_SECS: u64 = 120;
const BACKUP_SUFFIX: &str = ".aswap-prev";
const LOCK_FILE_NAME: &str = "update.lock";
const STATE_FILE_NAME: &str = "update-state.json";

/// Declarative `[update]` configuration loaded from `config.toml`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UpdateConfig {
    /// Opt-in gate for self-update operations (default: `false`).
    pub enabled: bool,
    /// Allow long-running monitor daemons (`auto watch`) to cleanly re-exec
    /// between poll cycles when the on-disk binary changes (default: `true`).
    pub auto_reexec: bool,
    /// Optional explicit absolute path to the managed `aswap` binary.
    pub target_path: Option<PathBuf>,
    /// Optional hex-encoded 32-byte Ed25519 public key. When set, every update
    /// MUST carry a valid Ed25519 signature over the candidate binary bytes.
    pub public_key_ed25519: Option<String>,
    /// Timeout in seconds for pre-swap and post-swap healthcheck gates.
    #[serde(deserialize_with = "deserialize_healthcheck_timeout")]
    pub healthcheck_timeout_secs: u64,
    /// Retain `<target>.aswap-prev` for instant rollback (default: `true`).
    pub keep_backups: bool,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            auto_reexec: true,
            target_path: None,
            public_key_ed25519: None,
            healthcheck_timeout_secs: DEFAULT_HEALTHCHECK_TIMEOUT_SECS,
            keep_backups: true,
        }
    }
}

fn deserialize_healthcheck_timeout<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<u64, D::Error> {
    let secs = u64::deserialize(deserializer)?;
    if !(MIN_HEALTHCHECK_TIMEOUT_SECS..=MAX_HEALTHCHECK_TIMEOUT_SECS).contains(&secs) {
        return Err(serde::de::Error::custom(
            "update.healthcheck_timeout_secs must be between 1 and 120",
        ));
    }
    Ok(secs)
}

/// Detected installation mode for a target binary path.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InstallMode {
    /// Mutable standalone binary (e.g. `~/.local/bin/aswap`).
    Standalone,
    /// Immutable Nix store binary (`/nix/store/...`), managed declaratively by
    /// Nix or Home Manager.
    NixStore,
}

impl InstallMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standalone => "standalone",
            Self::NixStore => "nix-store",
        }
    }
}

/// Detect whether `target` resolves into the immutable `/nix/store`.
pub fn detect_install_mode(target: &Path) -> InstallMode {
    if is_nix_store_path(target) {
        return InstallMode::NixStore;
    }
    if let Ok(canonical) = fs::canonicalize(target)
        && is_nix_store_path(&canonical)
    {
        return InstallMode::NixStore;
    }
    InstallMode::Standalone
}

fn is_nix_store_path(path: &Path) -> bool {
    path.starts_with("/nix/store")
}

/// Persisted state of the last update or rollback operation.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct UpdateState {
    pub last_action: String,
    pub updated_at: u64,
    pub target_path: PathBuf,
    pub current_sha256: String,
    pub previous_sha256: Option<String>,
    pub backup_path: Option<PathBuf>,
    pub reported_version: Option<String>,
}

/// Parameters for applying a staged binary update.
#[derive(Clone, Debug)]
pub struct ApplyRequest {
    pub candidate_binary: PathBuf,
    pub expected_sha256: String,
    pub signature_hex: Option<String>,
    pub public_key_hex: Option<String>,
    pub target_path: PathBuf,
    pub state_dir: PathBuf,
    pub healthcheck_timeout: Duration,
    pub keep_backups: bool,
    pub require_enabled: bool,
    pub enabled: bool,
    pub force: bool,
}

/// Outcome of a successful `apply_update` call.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ApplyReport {
    pub target_path: PathBuf,
    pub install_mode: InstallMode,
    pub previous_sha256: Option<String>,
    pub new_sha256: String,
    pub backup_path: Option<PathBuf>,
    pub verified_signature: bool,
    pub reported_version: Option<String>,
    pub updated_at: u64,
}

/// Outcome of a successful `rollback_update` call.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RollbackReport {
    pub target_path: PathBuf,
    pub restored_from: PathBuf,
    pub restored_sha256: String,
    pub previous_sha256: Option<String>,
    pub reported_version: Option<String>,
    pub rolled_back_at: u64,
}

/// Snapshot of current auto-update status.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StatusReport {
    pub version: String,
    pub target_path: PathBuf,
    pub install_mode: InstallMode,
    pub enabled: bool,
    pub auto_reexec: bool,
    pub signature_required: bool,
    pub healthcheck_timeout_secs: u64,
    pub backup_available: bool,
    pub backup_path: PathBuf,
    pub last_state: Option<UpdateState>,
}

/// Compute the lowercase hex SHA-256 digest of a file.
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).safe("cannot open file for sha256")?;
    let mut ctx = digest::Context::new(&digest::SHA256);
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).safe("cannot read file for sha256")?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
    }
    Ok(hex_encode(ctx.finish().as_ref()))
}

/// Verify an Ed25519 signature (hex-encoded) over a file's contents using a
/// hex-encoded 32-byte public key.
pub fn verify_ed25519_file(path: &Path, public_key_hex: &str, signature_hex: &str) -> Result<()> {
    let pk_bytes = hex_decode(public_key_hex).safe("invalid ed25519 public key hex")?;
    if pk_bytes.len() != 32 {
        return Err(Error("ed25519 public key must be 32 bytes"));
    }
    let sig_bytes = hex_decode(signature_hex).safe("invalid ed25519 signature hex")?;
    if sig_bytes.len() != 64 {
        return Err(Error("ed25519 signature must be 64 bytes"));
    }
    let data = fs::read(path).safe("cannot read candidate binary for signature check")?;
    let public_key = signature::UnparsedPublicKey::new(&signature::ED25519, &pk_bytes);
    public_key
        .verify(&data, &sig_bytes)
        .map_err(|_| Error("ed25519 signature verification failed"))
}

/// Compute the backup path adjacent to `target` (same directory for atomic rename).
pub fn backup_path_for(target: &Path) -> PathBuf {
    let mut os = target.as_os_str().to_os_string();
    os.push(BACKUP_SUFFIX);
    PathBuf::from(os)
}

/// Acquire the exclusive update lock in `state_dir`.
fn acquire_update_lock(state_dir: &Path) -> Result<File> {
    fs::create_dir_all(state_dir).safe("cannot create update state directory")?;
    let lock_path = state_dir.join(LOCK_FILE_NAME);
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .safe("cannot open update lock file")?;
    file.lock_exclusive()
        .safe("cannot acquire exclusive update lock")?;
    Ok(file)
}

/// Run the healthcheck gate on `binary`: invokes `<binary> update healthcheck --json`
/// with a strict wall-clock timeout and verifies exit 0 + `{"ok":true}`.
pub fn run_healthcheck(binary: &Path, timeout: Duration) -> Result<Option<String>> {
    let mut child = Command::new(binary)
        .args(["update", "healthcheck", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .safe("cannot spawn candidate binary for healthcheck")?;

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Error("candidate binary healthcheck timed out"));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Error("failed waiting for candidate binary healthcheck"));
            }
        }
    };

    if !status.success() {
        return Err(Error("candidate binary healthcheck exited non-zero"));
    }

    let mut stdout = String::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_string(&mut stdout);
    }
    let parsed: serde_json::Value =
        serde_json::from_str(stdout.trim()).safe("candidate healthcheck returned invalid json")?;
    if parsed.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        return Err(Error("candidate healthcheck did not report ok=true"));
    }
    let version = parsed
        .get("version")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned);
    Ok(version)
}

/// Apply a verified, healthchecked binary update atomically with automatic
/// rollback on post-swap failure.
pub fn apply_update(req: &ApplyRequest) -> Result<ApplyReport> {
    if req.require_enabled && !req.enabled && !req.force {
        return Err(Error(
            "auto-update is disabled in config.toml (set [update] enabled = true or pass --force)",
        ));
    }
    if !req.target_path.is_absolute() {
        return Err(Error("update target path must be absolute"));
    }
    let install_mode = detect_install_mode(&req.target_path);
    if install_mode == InstallMode::NixStore {
        return Err(Error(
            "target binary is managed by Nix (/nix/store); update declaratively via Nix/Home Manager",
        ));
    }
    if !req.candidate_binary.is_file() {
        return Err(Error("candidate binary does not exist or is not a file"));
    }

    let expected_sha = normalize_sha256(&req.expected_sha256)?;
    let _lock = acquire_update_lock(&req.state_dir)?;

    // 1. Verify SHA-256 of candidate binary before staging.
    let actual_sha = sha256_file(&req.candidate_binary)?;
    if !constant_time_eq(actual_sha.as_bytes(), expected_sha.as_bytes()) {
        return Err(Error("candidate binary sha256 mismatch"));
    }

    // 2. Verify Ed25519 signature if a public key is configured or provided.
    let verified_signature = match (&req.public_key_hex, &req.signature_hex) {
        (Some(pk), Some(sig)) => {
            verify_ed25519_file(&req.candidate_binary, pk, sig)?;
            true
        }
        (Some(_), None) => {
            return Err(Error(
                "ed25519 public key is configured but no signature was provided",
            ));
        }
        (None, Some(_)) => {
            return Err(Error(
                "signature provided but no ed25519 public key is configured",
            ));
        }
        (None, None) => false,
    };

    let parent = req
        .target_path
        .parent()
        .ok_or(Error("update target path has no parent directory"))?;
    fs::create_dir_all(parent).safe("cannot create target binary parent directory")?;

    // 3. Stage candidate on the SAME filesystem as target so rename(2) is atomic.
    let staged_path = stage_binary_atomic(parent, &req.candidate_binary)?;
    let _cleanup = TempFileGuard::new(staged_path.clone());

    // 4. Pre-swap healthcheck gate on the staged binary.
    let reported_version = run_healthcheck(&staged_path, req.healthcheck_timeout)?;

    // 5. Capture previous binary SHA-256 and write rollback backup if target exists.
    let previous_sha256 = if req.target_path.is_file() {
        Some(sha256_file(&req.target_path)?)
    } else {
        None
    };
    let backup_path = backup_path_for(&req.target_path);
    let wrote_backup = if req.target_path.is_file() {
        let backup_tmp = stage_binary_atomic(parent, &req.target_path)?;
        fs::rename(&backup_tmp, &backup_path).safe("cannot save rollback backup")?;
        sync_dir(parent);
        true
    } else {
        false
    };

    // 6. Atomic swap: rename(2) replaces the directory entry without touching
    //    any running process's mapped inode.
    fs::rename(&staged_path, &req.target_path).safe("atomic binary rename failed")?;
    sync_dir(parent);

    // 7. Post-swap verification gate; automatically roll back if it fails.
    if let Err(err) = run_healthcheck(&req.target_path, req.healthcheck_timeout) {
        if wrote_backup && backup_path.is_file() {
            let _ = fs::rename(&backup_path, &req.target_path);
            sync_dir(parent);
        }
        return Err(err);
    }

    let kept_backup = if req.keep_backups && wrote_backup {
        Some(backup_path)
    } else {
        if wrote_backup {
            let _ = fs::remove_file(&backup_path);
        }
        None
    };

    let ts = now();
    let state = UpdateState {
        last_action: "apply".into(),
        updated_at: ts,
        target_path: req.target_path.clone(),
        current_sha256: actual_sha.clone(),
        previous_sha256: previous_sha256.clone(),
        backup_path: kept_backup.clone(),
        reported_version: reported_version.clone(),
    };
    write_state(&req.state_dir, &state)?;

    Ok(ApplyReport {
        target_path: req.target_path.clone(),
        install_mode,
        previous_sha256,
        new_sha256: actual_sha,
        backup_path: kept_backup,
        verified_signature,
        reported_version,
        updated_at: ts,
    })
}

/// Atomically roll back `target_path` to its `<target>.aswap-prev` backup.
pub fn rollback_update(
    target_path: &Path,
    state_dir: &Path,
    healthcheck_timeout: Duration,
) -> Result<RollbackReport> {
    if !target_path.is_absolute() {
        return Err(Error("rollback target path must be absolute"));
    }
    if detect_install_mode(target_path) == InstallMode::NixStore {
        return Err(Error(
            "target binary is managed by Nix (/nix/store); roll back via Nix/Home Manager generations",
        ));
    }

    let _lock = acquire_update_lock(state_dir)?;
    let backup_path = backup_path_for(target_path);
    if !backup_path.is_file() {
        return Err(Error("no rollback backup available"));
    }

    // Verify backup passes healthcheck before restoring.
    let reported_version = run_healthcheck(&backup_path, healthcheck_timeout)?;
    let restored_sha256 = sha256_file(&backup_path)?;
    let previous_sha256 = if target_path.is_file() {
        Some(sha256_file(target_path)?)
    } else {
        None
    };

    let parent = target_path
        .parent()
        .ok_or(Error("rollback target path has no parent directory"))?;
    let staged = stage_binary_atomic(parent, &backup_path)?;
    let _cleanup = TempFileGuard::new(staged.clone());
    fs::rename(&staged, target_path).safe("atomic rollback rename failed")?;
    sync_dir(parent);

    let ts = now();
    let state = UpdateState {
        last_action: "rollback".into(),
        updated_at: ts,
        target_path: target_path.to_path_buf(),
        current_sha256: restored_sha256.clone(),
        previous_sha256: previous_sha256.clone(),
        backup_path: Some(backup_path.clone()),
        reported_version: reported_version.clone(),
    };
    write_state(state_dir, &state)?;

    Ok(RollbackReport {
        target_path: target_path.to_path_buf(),
        restored_from: backup_path,
        restored_sha256,
        previous_sha256,
        reported_version,
        rolled_back_at: ts,
    })
}

/// Read the last recorded update state, if any.
pub fn read_state(state_dir: &Path) -> Option<UpdateState> {
    let bytes = fs::read(state_dir.join(STATE_FILE_NAME)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Build a status report for `aswap update status`.
pub fn status_report(target_path: PathBuf, state_dir: &Path, cfg: &UpdateConfig) -> StatusReport {
    let install_mode = detect_install_mode(&target_path);
    let backup_path = backup_path_for(&target_path);
    StatusReport {
        version: env!("ASWAP_VERSION").into(),
        target_path,
        install_mode,
        enabled: cfg.enabled,
        auto_reexec: cfg.auto_reexec,
        signature_required: cfg.public_key_ed25519.is_some(),
        healthcheck_timeout_secs: cfg.healthcheck_timeout_secs,
        backup_available: backup_path.is_file(),
        backup_path,
        last_state: read_state(state_dir),
    }
}

/// Tracks the `(dev, ino)` identity of the running binary so long-lived daemons
/// (`aswap auto <provider> watch`) can detect an atomic swap and cleanly re-exec
/// at an idle boundary without interrupting any active agent session.
#[derive(Clone, Debug)]
pub struct BinaryWatch {
    path: PathBuf,
    initial_dev: u64,
    initial_ino: u64,
}

impl BinaryWatch {
    /// Capture the current on-disk identity of `path`.
    pub fn capture(path: PathBuf) -> Option<Self> {
        let meta = fs::metadata(&path).ok()?;
        Some(Self {
            path,
            initial_dev: meta.dev(),
            initial_ino: meta.ino(),
        })
    }

    /// Capture the identity of the current executable (`std::env::current_exe()`).
    pub fn current_exe() -> Option<Self> {
        let exe = std::env::current_exe().ok()?;
        Self::capture(exe)
    }

    /// Returns `true` if the binary at `self.path` now refers to a different
    /// inode/device (i.e. was atomically replaced).
    pub fn has_changed(&self) -> bool {
        let Ok(meta) = fs::metadata(&self.path) else {
            return false;
        };
        meta.dev() != self.initial_dev || meta.ino() != self.initial_ino
    }

    /// If the binary on disk has changed and passes the healthcheck gate,
    /// cleanly `exec(2)` the new binary with the same arguments (never returns
    /// on success). If the healthcheck fails, logs a warning and continues on
    /// the current binary.
    pub fn reexec_if_changed(&self, timeout: Duration) {
        if !self.has_changed() {
            return;
        }
        if let Err(err) = run_healthcheck(&self.path, timeout) {
            eprintln!(
                "aswap: detected updated binary at {} but healthcheck failed ({err}); staying on current process",
                self.path.display()
            );
            return;
        }
        let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
        eprintln!(
            "aswap: detected healthy updated binary at {}; performing zero-downtime re-exec",
            self.path.display()
        );
        let err = Command::new(&self.path).args(&args).exec();
        eprintln!(
            "aswap: re-exec of {} failed ({err}); continuing on current process",
            self.path.display()
        );
    }
}

fn stage_binary_atomic(parent: &Path, source: &Path) -> Result<PathBuf> {
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let staged = parent.join(format!(".aswap-update-{pid}-{nanos}.tmp"));

    let mut src = File::open(source).safe("cannot open source binary for staging")?;
    let mut dst = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&staged)
        .safe("cannot create staged binary file")?;

    std::io::copy(&mut src, &mut dst).safe("cannot copy binary to staging file")?;
    dst.set_permissions(fs::Permissions::from_mode(0o755))
        .safe("cannot set executable permissions on staged binary")?;
    dst.sync_all().safe("cannot fsync staged binary")?;
    Ok(staged)
}

fn sync_dir(dir: &Path) {
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

fn write_state(state_dir: &Path, state: &UpdateState) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(state).safe("cannot serialize update state")?;
    let tmp = state_dir.join(format!(".{STATE_FILE_NAME}.{}.tmp", std::process::id()));
    let mut f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&tmp)
        .safe("cannot write update state temp file")?;
    f.write_all(&bytes).safe("cannot write update state")?;
    f.sync_all().safe("cannot fsync update state")?;
    fs::rename(&tmp, state_dir.join(STATE_FILE_NAME)).safe("cannot commit update state")?;
    sync_dir(state_dir);
    Ok(())
}

struct TempFileGuard(PathBuf);
impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self(path)
    }
}
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn normalize_sha256(input: &str) -> Result<String> {
    let trimmed = input.trim().to_ascii_lowercase();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error("expected_sha256 must be a 64-character hex string"));
    }
    Ok(trimmed)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn hex_decode(s: &str) -> crate::Result<Vec<u8>> {
    const INVALID: crate::Error = crate::Error("invalid hex");
    let s = s.trim();
    if !s.len().is_multiple_of(2) {
        return Err(INVALID);
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for [hi, lo] in bytes.as_chunks::<2>().0 {
        let hi = from_hex_digit(*hi).map_err(|()| INVALID)?;
        let lo = from_hex_digit(*lo).map_err(|()| INVALID)?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn from_hex_digit(b: u8) -> std::result::Result<u8, ()> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_mode_detects_nix_store_and_standalone() {
        assert_eq!(
            detect_install_mode(Path::new("/nix/store/abc123-aswap-0.2.2/bin/aswap")),
            InstallMode::NixStore
        );
        assert_eq!(
            detect_install_mode(Path::new("/home/user/.local/bin/aswap")),
            InstallMode::Standalone
        );
    }

    #[test]
    fn hex_roundtrip_and_sha256_validation() {
        let raw = [0x00u8, 0x0f, 0xa5, 0xff];
        let encoded = hex_encode(&raw);
        assert_eq!(encoded, "000fa5ff");
        assert_eq!(hex_decode(&encoded).unwrap(), raw);
        assert!(hex_decode("abc").is_err());
        assert!(hex_decode("zzzz").is_err());
        assert!(normalize_sha256(&"a".repeat(64)).is_ok());
        assert!(normalize_sha256(&"A".repeat(64)).is_ok());
        assert!(normalize_sha256("short").is_err());
        assert!(normalize_sha256(&"g".repeat(64)).is_err());
    }

    #[test]
    fn update_config_defaults_and_bounds() {
        let cfg: UpdateConfig = toml::from_str("").unwrap();
        assert!(!cfg.enabled);
        assert!(cfg.auto_reexec);
        assert_eq!(cfg.healthcheck_timeout_secs, 10);
        assert!(cfg.keep_backups);

        assert!(toml::from_str::<UpdateConfig>("healthcheck_timeout_secs = 0").is_err());
        assert!(toml::from_str::<UpdateConfig>("healthcheck_timeout_secs = 121").is_err());
        assert!(toml::from_str::<UpdateConfig>("unknown_key = true").is_err());
    }
}
