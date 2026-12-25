//! Shared provider state with private, disposable authentication views.
//! No provider data is logged. Development uses synthetic homes only.
use crate::{
    Error, Result, Safe,
    provider::{self, Provider},
    store::{self, Account, Store},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

// Based on the published Claude CLI's login/logout, identity and quota caches.
// Unknown account/auth-prefixed fields are private too; never copy default auth.
pub fn account_key(key: &str) -> bool {
    matches!(
        key,
        "oauthAccount"
            | "userID"
            | "anonymousId"
            | "primaryApiKey"
            | "customApiKeyResponses"
            | "hasAvailableSubscription"
            | "subscriptionNoticeCount"
            | "hasCompletedOnboarding"
            | "cachedExtraUsageDisabledReason"
            | "cachedStatsigGates"
            | "cachedDynamicConfigs"
            | "cachedGrowthBookFeatures"
    ) || [
        "oauth",
        "account",
        "organization",
        "subscription",
        "auth",
        "cachedOAuth",
        "cachedAccount",
        "cachedSubscription",
    ]
    .iter()
    .any(|prefix| key.starts_with(prefix))
}
pub fn account_config(config: &Value) -> Value {
    Value::Object(
        config
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(k, _)| account_key(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    )
}
// Claude's fullscreen boot canary tracks process liveness. Copying it between
// launches makes stale pids look like failed boots after an account switch.
const PER_PROCESS_KEYS: &[&str] = &[
    "fullscreenBootPending",
    "fullscreenBootStrikes",
    "fullscreenAutoDisabled",
];
fn shared_config(config: &Value) -> Value {
    Value::Object(
        config
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(k, _)| !account_key(k) && !PER_PROCESS_KEYS.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    )
}
/// Runtime lock files and directories (such as Claude Code's `proper-lockfile`
/// `.storage-write.lock` and `mcp-refresh-*.lock*`, `daemon.lock`,
/// `scheduled_tasks.lock`, `history.jsonl.lock`) are transient per-process
/// coordination artifacts and must never be linked or copied into launch views
/// or merged back into the shared provider home.
pub(crate) fn is_lock_entry(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    name == ".storage-write"
        || name.ends_with(".lock")
        || name.contains(".lock.")
        || name.ends_with(".lockfile")
}
pub(crate) fn private(provider: Provider, name: &OsStr) -> bool {
    if is_lock_entry(name) {
        return true;
    }
    let name = name.to_string_lossy();
    // agy's directory holds its login; its view's plugin secrets too.
    if provider == Provider::Agy && matches!(name.as_ref(), crate::agy::APP | ".config") {
        return true;
    }
    name == provider.auth_file()
        || matches!(
            name.as_ref(),
            ".claude.json"
                | ".config.json"
                | "usage-cache.json"
                | ".aswap-shared-migrated"
                | "backups"
                | "remote-settings.json"
                | "policy-limits.json"
                | VIEW_LIFETIME_LOCK
        )
        || name.starts_with(".credentials")
        || name.starts_with("auth")
        || name.starts_with(".auth")
        || name.starts_with(".claude.json.")
        || name.contains("oauth")
        || name.contains("token")
        || name.contains("credential")
}
fn entries(path: &Path) -> Result<Vec<PathBuf>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    fs::read_dir(path)
        .safe("cannot inspect provider state")?
        .map(|e| e.map(|e| e.path()).safe("cannot inspect provider state"))
        .collect()
}
fn link(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}
fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}
fn dir(path: &Path) -> Result<bool> {
    if store::no_links(path).is_err() {
        return Ok(false);
    }
    if exists(path) {
        return Ok(path.is_dir());
    }
    if let Some(parent) = path.parent()
        && !dir(parent)?
    {
        return Ok(false);
    }
    fs::DirBuilder::new()
        .mode(0o700)
        .create(path)
        .safe("cannot create shared provider directory")?;
    Ok(true)
}
/// SQLite sidecars are transient and belong to the connection's database path.
fn sqlite_sidecar(path: &Path) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| {
            ["-wal", "-shm", "-journal"].iter().any(|suffix| {
                name.strip_suffix(suffix).is_some_and(|base| {
                    base.ends_with(".sqlite") || base.ends_with(".sqlite3") || base.ends_with(".db")
                })
            })
        })
}
fn sqlite_file(path: &Path) -> bool {
    let mut header = [0; 16];
    File::open(path)
        .and_then(|mut f| f.read_exact(&mut header))
        .is_ok()
        && &header == b"SQLite format 3\0"
}
/// Copy committed pages through SQLite so live WAL writes cannot tear snapshots.
pub(crate) fn sqlite_snapshot(source: &Path, dest: &Path) -> Result<()> {
    let source =
        rusqlite::Connection::open_with_flags(source, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .safe("cannot open SQLite snapshot source")?;
    sqlite_snapshot_from(&source, dest, || Ok(()))
}

pub(crate) fn sqlite_snapshot_from(
    source: &rusqlite::Connection,
    dest: &Path,
    mut check_pressure: impl FnMut() -> Result<()>,
) -> Result<()> {
    check_pressure()?;
    source
        .busy_timeout(Duration::from_secs(5))
        .safe("cannot set SQLite timeout")?;
    let mut target =
        rusqlite::Connection::open(dest).safe("cannot open SQLite snapshot destination")?;
    let backup = rusqlite::backup::Backup::new(source, &mut target)
        .safe("cannot prepare SQLite snapshot")?;
    copy_sqlite_pages(&backup, &mut check_pressure, Duration::from_secs(10))?;
    drop(backup);
    check_pressure()?;
    let check: String = target
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .safe("cannot validate SQLite snapshot")?;
    if check != "ok" {
        return Err(Error(
            "SQLite snapshot source is corrupt; original retained",
        ));
    }
    check_pressure()
}

fn copy_sqlite_pages(
    backup: &rusqlite::backup::Backup<'_, '_>,
    mut check_pressure: impl FnMut() -> Result<()>,
    stall_timeout: Duration,
) -> Result<()> {
    use rusqlite::backup::StepResult;

    let mut stalled_since = None;
    let mut fewest_remaining = i32::MAX;
    loop {
        check_pressure()?;
        let started = Instant::now();
        if stalled_since.is_some_and(|since: Instant| since.elapsed() >= stall_timeout) {
            return Err(Error(
                "SQLite snapshot made no progress before timeout; original retained",
            ));
        }
        match backup.step(128).safe("cannot snapshot SQLite database")? {
            StepResult::Done => return Ok(()),
            StepResult::More => {
                let remaining = backup.progress().remaining;
                if remaining < fewest_remaining {
                    fewest_remaining = remaining;
                    stalled_since = None;
                    continue;
                }
            }
            _ => {} // Busy or locked.
        }
        // Live writes can restart a backup. Count only net progress and
        // sleep only while nothing advances.
        stalled_since.get_or_insert(started);
        std::thread::sleep(Duration::from_millis(10));
    }
}
/// Stream into a private temporary file, then publish without replacing anything.
fn new_file(source: &Path, dest: &Path) -> Result<()> {
    let parent = dest.parent().ok_or(Error("missing shared directory"))?;
    if exists(dest) || !dir(parent)? {
        return Ok(());
    }
    if sqlite_sidecar(source) {
        return Ok(());
    }
    let mut temp = tempfile::NamedTempFile::new_in(parent).safe("cannot prepare shared file")?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))
        .safe("cannot secure shared file")?;
    if sqlite_file(source) {
        sqlite_snapshot(source, temp.path())?;
    } else {
        let mut input = File::open(source).safe("cannot read migration source")?;
        std::io::copy(&mut input, &mut temp).safe("cannot copy shared file")?;
    }
    temp.as_file().sync_all().safe("cannot sync shared file")?;
    match temp.persist_noclobber(dest) {
        Ok(_) => Ok(()),
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(_) => Err(Error("cannot publish shared file")),
    }
}
/// Migration never follows source/destination links and never overwrites a file.
pub fn merge_new(source: &Path, dest: &Path) -> Result<()> {
    if link(source) || store::no_links(dest).is_err() {
        return Ok(());
    }
    if source.is_dir() {
        if !dir(dest)? {
            return Ok(());
        }
        for child in entries(source)? {
            merge_new(&child, &dest.join(child.file_name().unwrap()))?;
        }
    } else if source.is_file() {
        new_file(source, dest)?;
    }
    Ok(())
}
// Managed entries are read-only inputs: snapshot their targets, never link them
// into the provider's writable namespace, and never merge edits back.
fn snapshot(source: &Path, dest: &Path, depth: usize) -> Result<()> {
    if depth > 40 {
        return Err(Error("managed provider entry exceeds nesting limit"));
    }
    if source.is_dir() {
        store::private_dir(dest)?;
        for child in entries(source)? {
            snapshot(&child, &dest.join(child.file_name().unwrap()), depth + 1)?;
        }
    } else if source.is_file() {
        new_file(source, dest)?;
    }
    Ok(())
}
fn read_config(path: &Path) -> Result<Value> {
    if !exists(path) {
        return Ok(json!({}));
    }
    let mut bytes = Vec::new();
    File::open(path)
        .safe("cannot read shared config")?
        .take(4 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .safe("cannot read shared config")?;
    if bytes.len() > 4 * 1024 * 1024 {
        return Err(Error("shared config exceeds size limit"));
    }
    let value: Value =
        serde_json::from_slice(&bytes).safe("invalid shared config; contents redacted")?;
    if !value.is_object() {
        return Err(Error("provider config must be an object"));
    }
    Ok(value)
}
/// Leaf-wise optimistic merge: preserve concurrent edits; unchanged keys do not
/// get written back. Account fields never enter this merge.
pub fn merge_changes(base: &Value, after: &Value, current: &mut Value) {
    if base == after {
        return;
    }
    if let (Some(base), Some(after), Some(current)) =
        (base.as_object(), after.as_object(), current.as_object_mut())
    {
        let keys: BTreeSet<_> = base.keys().chain(after.keys()).collect();
        for key in keys {
            match (base.get(key), after.get(key), current.get_mut(key)) {
                (Some(b), Some(a), Some(c)) => merge_changes(b, a, c),
                (None, Some(a), None) => {
                    current.insert(key.clone(), a.clone());
                }
                (Some(b), None, Some(c)) if b == c => {
                    current.remove(key);
                }
                _ => {}
            }
        }
    } else if current == base {
        *current = after.clone();
    }
}
fn merge_missing(source: &Value, dest: &mut Value) {
    if let (Some(source), Some(dest)) = (source.as_object(), dest.as_object_mut()) {
        for (k, v) in source {
            if let Some(old) = dest.get_mut(k) {
                merge_missing(v, old);
            } else {
                dest.insert(k.clone(), v.clone());
            }
        }
    }
}
/// Claude keeps MCP server OAuth (client registrations, access and refresh
/// tokens) beside the account login in .credentials.json. It belongs to the
/// user, not to the account: one store-wide record feeds every launch view and
/// survives account switches, and native logins, registrations and rotations
/// in a view merge back into it atomically per server and push immediately to
/// every live Claude view. aswap never refreshes MCP tokens, so views keep
/// their MCP refresh tokens exactly as a native Claude home would.
const MCP_OAUTH: &str = "mcpOAuth";
const CLAUDE_STORAGE_WRITE_LOCK: &str = ".storage-write.lock";
const CLAUDE_STORAGE_WRITE_STALE: Duration = Duration::from_secs(15);

fn non_empty_str(entry: &Value, field: &str) -> bool {
    entry
        .get(field)
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
}
fn mcp_has_tokens(entry: &Value) -> bool {
    non_empty_str(entry, "accessToken") || non_empty_str(entry, "refreshToken")
}
fn mcp_has_refresh(entry: &Value) -> bool {
    non_empty_str(entry, "refreshToken")
}
fn mcp_has_client_id(entry: &Value) -> bool {
    non_empty_str(entry, "clientId")
}
fn mcp_freshness(entry: &Value) -> (u64, u64) {
    let expires = entry.get("expiresAt").and_then(Value::as_u64).unwrap_or(0);
    let received = entry.get("receivedAt").and_then(Value::as_u64).unwrap_or(0);
    (expires, received)
}
/// When two sessions modify the same MCP server grant concurrently, choose a
/// single complete grant atomically (never leaf-merge fields across grants):
/// - Valid tokens always beat a cleared/tokenless entry (so a fresh sign-in
///   after an invalid_grant wipe is never dropped, and a stale wipe never
///   clobbers a concurrent rotation).
/// - Among two valid grants, strictly newer expiry/receipt time wins (breaking
///   ties in favor of a grant that carries a refresh token).
/// - Among two tokenless entries, one with a client registration wins.
fn prefer_native_mcp(native: &Value, current: &Value) -> bool {
    match (mcp_has_tokens(native), mcp_has_tokens(current)) {
        (true, false) => true,
        (false, true) => false,
        (true, true) => match mcp_freshness(native).cmp(&mcp_freshness(current)) {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Less => false,
            std::cmp::Ordering::Equal => mcp_has_refresh(native) && !mcp_has_refresh(current),
        },
        (false, false) => mcp_has_client_id(native) && !mcp_has_client_id(current),
    }
}
/// Atomic per-server merge of a view's `mcpOAuth` map into the store-wide
/// shared MCP record. Unlike `merge_changes`, individual server entries are
/// replaced as whole grants rather than leaf-merged, and fresh sign-ins or
/// rotations always win over stale clears or older grants.
pub fn merge_mcp_record(base: &Value, native: &Value, current: &mut Value) {
    if base == native {
        return;
    }
    let Some(native_map) = native.as_object() else {
        return;
    };
    if !current.is_object() {
        *current = json!({});
    }
    let current_map = current.as_object_mut().unwrap();
    let empty = serde_json::Map::new();
    let base_map = base.as_object().unwrap_or(&empty);
    let keys: BTreeSet<_> = base_map.keys().chain(native_map.keys()).collect();
    for key in keys {
        match (base_map.get(key), native_map.get(key)) {
            (Some(b), Some(a)) if b == a => {}
            (None, None) => {}
            (None, Some(a)) => match current_map.get(key) {
                None => {
                    current_map.insert(key.clone(), a.clone());
                }
                Some(c) if prefer_native_mcp(a, c) => {
                    current_map.insert(key.clone(), a.clone());
                }
                Some(_) => {}
            },
            (Some(b), None) => {
                // Honor an explicit removal (e.g. Clear Authentication) only
                // when nobody else has already rotated/re-authenticated it.
                if current_map.get(key) == Some(b) {
                    current_map.remove(key);
                }
            }
            (Some(b), Some(a)) => match current_map.get(key) {
                None => {
                    // Another session cleared this server, while this view
                    // signed in or registered a client afterward: keep it.
                    if mcp_has_tokens(a) || (mcp_has_client_id(a) && !mcp_has_client_id(b)) {
                        current_map.insert(key.clone(), a.clone());
                    }
                }
                Some(c) if c == b => {
                    // Uncontended edit by this view (rotation, client
                    // registration step, or explicit clear).
                    current_map.insert(key.clone(), a.clone());
                }
                Some(c) => {
                    // Concurrent edit: pick the winning grant atomically.
                    if prefer_native_mcp(a, c) {
                        current_map.insert(key.clone(), a.clone());
                    }
                }
            },
        }
    }
}
fn home_mcp_entries(
    home: &Path,
) -> Option<(std::time::SystemTime, serde_json::Map<String, Value>)> {
    let path = home.join(Provider::Claude.auth_file());
    if link(&path) {
        return None;
    }
    let modified = fs::symlink_metadata(&path).ok()?.modified().ok()?;
    let auth: Value = store::json_read(&path).ok()?;
    let servers = auth.get(MCP_OAUTH).and_then(Value::as_object)?.clone();
    Some((modified, servers))
}
fn mcp_record(store: &Store, home: &Path) -> Result<(Value, bool)> {
    let path = store.mcp_auth(Provider::Claude);
    if path.exists() {
        let mut record: Value = store::json_read(&path)?;
        let mut adopted_from_home = false;
        // If the user ran `claude mcp login` directly against ~/.claude after
        // aswap last wrote mcp/claude.json, adopt any strictly fresher tokens
        // without ever writing to ~/.claude/.credentials.json or resurrecting
        // tokens that were cleared after the home file's mtime.
        if let Ok(record_mtime) = fs::symlink_metadata(&path).and_then(|m| m.modified())
            && let Some((home_mtime, home_servers)) = home_mcp_entries(home)
            && home_mtime > record_mtime
            && let Some(map) = record.as_object_mut()
        {
            for (server, entry) in home_servers {
                if !mcp_has_tokens(&entry) {
                    continue;
                }
                let take = match map.get(&server) {
                    None => true,
                    Some(existing) => prefer_native_mcp(&entry, existing),
                };
                if take {
                    map.insert(server, entry);
                    adopted_from_home = true;
                }
            }
            if adopted_from_home {
                store::json_write(&path, &record)?;
            }
        }
        return Ok((record, adopted_from_home));
    }
    // First use: adopt what earlier releases left in the profiles and any
    // direct login in the user's shared Claude home; the freshest grant wins.
    let mut seed = serde_json::Map::new();
    let mut absorb = |servers: &serde_json::Map<String, Value>| {
        for (server, entry) in servers {
            let take = match seed.get(server) {
                None => true,
                Some(old) => prefer_native_mcp(entry, old),
            };
            if take {
                seed.insert(server.clone(), entry.clone());
            }
        }
    };
    for account in store.load()?.accounts {
        if account.provider != Provider::Claude {
            continue;
        }
        let profile = store.profile(account.provider, &account.label)?;
        let Ok(auth) = store::json_read::<Value>(&profile.join(account.provider.auth_file()))
        else {
            continue;
        };
        if let Some(servers) = auth.get(MCP_OAUTH).and_then(Value::as_object) {
            absorb(servers);
        }
    }
    if let Some((_, home_servers)) = home_mcp_entries(home) {
        absorb(&home_servers);
    }
    let non_empty = !seed.is_empty();
    let seed = Value::Object(seed);
    store::json_write(&path, &seed)?;
    Ok((seed, non_empty))
}
fn with_mcp(mut auth: Value, record: &Value) -> Value {
    if let Some(auth) = auth.as_object_mut() {
        if record.as_object().is_some_and(|r| !r.is_empty()) {
            auth.insert(MCP_OAUTH.into(), record.clone());
        } else {
            auth.remove(MCP_OAUTH);
        }
    }
    auth
}
/// Coordinate with Claude Code's `proper-lockfile` write lock
/// (`<CLAUDE_CONFIG_DIR>/.storage-write.lock` directory) before reading or
/// rewriting a view's `.credentials.json`, so aswap never races with Claude's
/// own credential mutations and self-heals any broken `.storage-write.lock`
/// symlink left by an earlier release.
struct ClaudeStorageWriteLock(PathBuf);
impl Drop for ClaudeStorageWriteLock {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.0);
    }
}
fn acquire_claude_storage_write_lock(
    view: &Path,
    wait: Duration,
) -> Option<ClaudeStorageWriteLock> {
    let lock_dir = view.join(CLAUDE_STORAGE_WRITE_LOCK);
    let deadline = Instant::now() + wait;
    loop {
        if link(&lock_dir) {
            // Self-heal a broken/legacy symlink copied from ~/.claude.
            let _ = fs::remove_file(&lock_dir);
        }
        match fs::DirBuilder::new().mode(0o700).create(&lock_dir) {
            Ok(()) => return Some(ClaudeStorageWriteLock(lock_dir)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if let Ok(meta) = fs::symlink_metadata(&lock_dir) {
                    if meta.file_type().is_symlink() {
                        let _ = fs::remove_file(&lock_dir);
                        continue;
                    }
                    let stale = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_some_and(|age| age >= CLAUDE_STORAGE_WRITE_STALE);
                    if stale {
                        if meta.is_dir() {
                            let _ = fs::remove_dir(&lock_dir);
                        } else {
                            let _ = fs::remove_file(&lock_dir);
                        }
                        continue;
                    }
                }
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return None,
        }
    }
}
/// A file's identity and version: atomic replacement changes the inode.
#[derive(Clone, PartialEq)]
pub(crate) struct Stamp(u64, u64, u64, i64, i64);
impl Stamp {
    pub(crate) fn from_metadata(m: &fs::Metadata) -> Self {
        Self(m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec())
    }
}
pub(crate) fn stamp(path: &Path) -> Option<Stamp> {
    let m = fs::symlink_metadata(path).ok()?;
    m.is_file().then(|| Stamp::from_metadata(&m))
}
/// A launch view's own lock file, beside the view and never inside the
/// provider home. It holds the label of the account whose credentials the view
/// carries, so a hand-out never gives one account's token to a view that has
/// switched to another. Closing the file releases the lock.
pub(crate) fn view_lock_path(view: &Path) -> PathBuf {
    let mut name = view.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}
/// In a view (private: never shared or kept): touched each time aswap
/// writes the view's login, so a config the provider wrote after it can be
/// told from one left from before. Another run's aswap may write a view (a
/// hand-out), so this is a file, not process state.
fn auth_written_path(view: &Path) -> PathBuf {
    view.join(".auth-written")
}
fn mark_auth_written(view: &Path) -> Result<()> {
    let path = auth_written_path(view);
    store::no_links(&path)?;
    fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .and_then(|f| f.set_modified(std::time::SystemTime::now()))
        .safe("cannot mark the launch view's login")
}
fn view_lock(view: &Path, create: bool) -> Result<File> {
    let path = view_lock_path(view);
    store::no_links(&path)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .safe("cannot open launch view lock")?;
    fs2::FileExt::lock_exclusive(&file).safe("cannot lock launch view")?;
    Ok(file)
}
fn carry(lock: &File, account: &Account) -> Result<()> {
    lock.set_len(0).safe("cannot record launch view account")?;
    lock.write_all_at(account.label.as_bytes(), 0)
        .safe("cannot record launch view account")
}
/// The label of the account a view carries, read without locking it.
fn carried(view: &Path) -> Option<String> {
    let label = fs::read_to_string(view_lock_path(view)).ok()?;
    (!label.is_empty()).then_some(label)
}
fn carries(mut lock: &File, account: &Account) -> bool {
    let mut label = String::new();
    lock.read_to_string(&mut label).is_ok() && label == account.label
}
/// Replace a view's auth file by rename, so its provider reads the old file or
/// the new one and never a partial write. Views are disposable, so there is
/// no fsync. The temporary name is one `private` skips: a run syncing its view
/// at the same moment never copies it into the shared home.
fn replace_view_auth(path: &Path, bytes: &[u8]) -> Result<()> {
    store::no_links(path)?;
    let parent = path.parent().ok_or(Error("missing launch view"))?;
    let name = path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or(Error("missing launch view"))?;
    let mut temp = tempfile::Builder::new()
        .prefix(&format!("{name}.handout-"))
        .permissions(fs::Permissions::from_mode(0o600))
        .tempfile_in(parent)
        .safe("cannot create private temporary file")?;
    temp.write_all(bytes).safe("cannot write private file")?;
    temp.persist(path).safe("cannot replace private file")?;
    Ok(())
}
/// Hand a rotated account token to every live run's view in one pass, right
/// after its profile changes. The provider revokes the old access token at
/// once, so this cannot wait for each run's tick, and it takes no store lock:
/// each view is replaced by rename under that view's own lock. A view that
/// switched to another account, or a run from an older release without a
/// view lock, is left to its run's own sync. Returns the views updated.
pub(crate) fn hand_out(store: &Store, account: &Account, auth: &Value) -> usize {
    let fresh = crate::refresh::launch_auth(account.provider, auth);
    let runtimes = store.root.join("runtimes");
    crate::live::views(store, account)
        .into_iter()
        .filter(|view| {
            view.starts_with(&runtimes) && hand_to(view, account, &fresh).is_ok_and(|done| done)
        })
        .count()
}
fn hand_to(view: &Path, account: &Account, fresh: &Value) -> Result<bool> {
    let lock = view_lock(view, false)?;
    if !carries(&lock, account) {
        return Ok(false);
    }
    let _storage_lock = if account.provider == Provider::Claude {
        match acquire_claude_storage_write_lock(view, Duration::from_millis(150)) {
            Some(guard) => Some(guard),
            // Claude is mid-mutation in this view; its own tick retries shortly.
            None => return Ok(false),
        }
    } else {
        None
    };
    let path = view.join(account.provider.auth_file());
    let seen: Value = store::json_read(&path)?;
    // A login made in that run and not saved yet: its own sync saves or
    // backs it up first, then takes the new login.
    if crate::provider::native_login(account.provider, &seen) {
        return Ok(false);
    }
    let mut next = fresh.clone();
    if account.provider == Provider::Claude
        && let Some(next) = next.as_object_mut()
    {
        // MCP OAuth in the view is the user's; the run's own sync merges it.
        match seen.get(MCP_OAUTH) {
            Some(mcp) => next.insert(MCP_OAUTH.into(), mcp.clone()),
            None => next.remove(MCP_OAUTH),
        };
    }
    if seen == next {
        return Ok(false);
    }
    // The mark first: one that fails stops the write, and one written for
    // a write that then fails only makes the view's config vouch later.
    mark_auth_written(view)?;
    replace_view_auth(
        &path,
        &serde_json::to_vec(&next).safe("cannot encode launch auth")?,
    )?;
    Ok(true)
}
/// Hand updated MCP server OAuth credentials to every live Claude launch view
/// across all accounts in one pass, right after the store-wide MCP record
/// changes. Each view keeps its own `claudeAiOauth` account token and is
/// updated atomically under both its view lock and Claude's `.storage-write.lock`.
/// Must be called without holding `store.lock()`. Returns the views updated.
pub(crate) fn hand_out_mcp(store: &Store, record: &Value, skip: Option<&Path>) -> usize {
    let runtimes = store.root.join("runtimes");
    crate::live::provider_views(store, Provider::Claude)
        .into_iter()
        .filter(|view| {
            skip.is_none_or(|s| s != view.as_path())
                && view.starts_with(&runtimes)
                && hand_mcp_to(view, record).is_ok_and(|done| done)
        })
        .count()
}
fn hand_mcp_to(view: &Path, record: &Value) -> Result<bool> {
    let _lock = view_lock(view, false)?;
    let Some(_storage_lock) = acquire_claude_storage_write_lock(view, Duration::from_millis(150))
    else {
        return Ok(false);
    };
    let path = view.join(Provider::Claude.auth_file());
    let seen: Value = store::json_read(&path)?;
    // Preserve any unsaved native Claude account login untouched; that run's
    // own sync will adopt/back it up and merge MCP auth.
    if crate::provider::native_login(Provider::Claude, &seen) {
        return Ok(false);
    }
    let next = with_mcp(seen.clone(), record);
    if seen == next {
        return Ok(false);
    }
    replace_view_auth(
        &path,
        &serde_json::to_vec(&next).safe("cannot encode launch auth")?,
    )?;
    Ok(true)
}
fn global_config(provider: Provider, home: &Path) -> Result<PathBuf> {
    if provider != Provider::Claude {
        return Ok(home.join(".unused-config"));
    }
    let legacy = home.join(".config.json");
    if exists(&legacy) {
        return Ok(legacy);
    }
    if std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|s| !s.is_empty())
        .is_some()
    {
        Ok(home.join(".claude.json"))
    } else {
        Ok(provider::home()?.join(".claude.json"))
    }
}
fn migrate_root(
    store: &Store,
    provider: Provider,
    source: &Path,
    home: &Path,
    config_path: &Path,
) -> Result<()> {
    // agy profiles never had the older in-profile layout, and theirs holds
    // the login: nothing to migrate, ever.
    if provider == Provider::Agy || !source.is_dir() || link(source) {
        return Ok(());
    }
    let config = source.join(".claude.json");
    if provider == Provider::Claude && config.exists() {
        let old: Value = store::json_read(&config)?;
        let mut shared = read_config(config_path)?;
        let before = shared.clone();
        merge_missing(&shared_config(&old), &mut shared);
        if before != shared && store::no_links(config_path).is_ok() {
            store::json_write(config_path, &shared)?;
        }
        if old != account_config(&old) {
            let backup = store.root.join("migration-backups").join(provider.as_str());
            store::private_dir(&backup)?;
            let backup = tempfile::Builder::new()
                .prefix("config-")
                .tempdir_in(backup)
                .safe("cannot preserve isolated config")?
                .keep();
            store::json_write(&backup.join(".claude.json"), &old)?;
        }
        store::json_write(&config, &account_config(&old))?;
    }
    let candidates: Vec<_> = entries(source)?
        .into_iter()
        .filter(|p| !private(provider, p.file_name().unwrap()) && !link(p))
        .collect();
    if candidates.is_empty() {
        return Ok(());
    }
    let backup = store.root.join("migration-backups").join(provider.as_str());
    store::private_dir(&backup)?;
    let backup = tempfile::Builder::new()
        .prefix("isolated-")
        .tempdir_in(backup)
        .safe("cannot preserve isolated state")?
        .keep();
    for path in candidates {
        let name = path.file_name().unwrap();
        merge_new(&path, &home.join(name))?;
        fs::rename(&path, backup.join(name)).safe("cannot retain isolated migration source")?;
    }
    Ok(())
}
/// Entries a launch view always links to the shared home of the same name.
fn shared_names(provider: Provider) -> &'static [&'static str] {
    if provider == Provider::Agy {
        // An agy view is laid out by crate::agy::prepare_view.
        return &[];
    }
    if provider == Provider::Claude {
        &[
            "projects",
            "sessions",
            "todos",
            "shell-snapshots",
            "statsig",
            "plans",
            "file-history",
            "skills",
            "plugins",
            "agents",
            "commands",
            "tasks",
            "debug",
            "cache",
        ]
    } else {
        &[
            "sessions",
            "archived_sessions",
            "skills",
            "plugins",
            "rules",
            "memories",
            "tmp",
            "logs",
        ]
    }
}
/// A provider started inside an aswap run inherits CODEX_HOME or
/// CLAUDE_CONFIG_DIR pointing at that run's launch view. Treating the view
/// as home would snapshot every shared entry (each is a symlink there),
/// copying the whole session history into the new view. Follow the view's
/// links back to the home it shares instead.
pub(crate) fn shared_home(root: &Path, provider: Provider, mut home: PathBuf) -> Result<PathBuf> {
    let runtimes = root.join("runtimes");
    for _ in 0..8 {
        if !home.starts_with(&runtimes) {
            return Ok(home);
        }
        let names = shared_names(provider)
            .iter()
            .copied()
            .chain(["history.jsonl"]);
        let target = names.into_iter().find_map(|name| {
            let target = fs::read_link(home.join(name)).ok()?;
            (target.is_absolute() && target.file_name() == Some(OsStr::new(name)))
                .then(|| target.parent().map(Path::to_path_buf))
                .flatten()
        });
        // Views copied by earlier releases have no links left; their real
        // home is the provider's default one.
        home = match target {
            Some(target) => target,
            None => provider::home()?.join(match provider {
                Provider::Claude => ".claude",
                Provider::Codex => ".codex",
                Provider::Agy => ".gemini",
            }),
        };
    }
    Err(Error("provider home is a chain of aswap launch views"))
}
/// What a login made in a view needs from the view now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hold {
    /// Nothing: none, saved, or refused and backed up.
    Free,
    /// The view keeps it (held or not settled yet; backed up when it had to be).
    Kept,
    /// The view keeps it and it is the only copy: its backup failed.
    Unsaved,
}
/// A private auth/config view; actual history lives in the caller's home.
pub struct View {
    pub path: PathBuf,
    pub home: PathBuf,
    provider: Provider,
    config_path: PathBuf,
    baseline: Value,
    account_baseline: Value,
    /// The MCP record this view last received; native edits are diffed
    /// against it.
    mcp_baseline: Value,
    managed: BTreeSet<OsString>,
    stamps: BTreeMap<OsString, Stamp>,
    /// The canonical profile auth this view last copied; a different stamp
    /// means the owner rotated or a follower installed a new token.
    auth_stamp: Option<Stamp>,
    /// The view's own auth file stamp after our last sync/select; a change
    /// means the provider wrote natively (e.g. MCP OAuth login/refresh/clear).
    view_auth_stamp: Option<Stamp>,
    /// The store-wide MCP auth file stamp after our last sync/select; a change
    /// means another session updated MCP OAuth.
    mcp_stamp: Option<Stamp>,
    /// The user's shared Claude home auth file stamp after our last sync; a
    /// change lets direct `claude mcp` logins reach live sessions promptly.
    home_auth_stamp: Option<Stamp>,
    /// Whether this view holds an unsaved native login whose backup failed;
    /// if true, Drop must leave the view's auth file intact.
    unsaved_login: bool,
    /// Backups of logins made in this view that weren't saved, by
    /// credential, so each is backed up once.
    kept_logins: BTreeMap<String, PathBuf>,
    /// Logins (by credential) already reported.
    reported_logins: BTreeSet<String>,
    /// A login seen once whose credential and account may not have both
    /// landed yet (credential, account): saved only when the next sync sees
    /// the same pair.
    unsettled_login: Option<(String, Option<String>, std::time::Instant)>,
    /// How long a login and its account must stay the same before it is
    /// saved ([`LOGIN_SETTLE`]).
    login_settle: std::time::Duration,
    _lifetime: File,
}
pub(crate) const VIEW_LIFETIME_LOCK: &str = ".aswap-active";
/// How long a login made in a run, and its account, must stay the same
/// before it is saved.
pub const LOGIN_SETTLE: std::time::Duration = std::time::Duration::from_secs(10);
impl Drop for View {
    /// Remove refresh-capable view credentials when the run ends cleanly:
    /// - agy views hold a refresh-capable account login;
    /// - Claude views hold refresh-capable MCP OAuth tokens; leaving them in
    ///   finished run-* directories leaves hundreds of stale copies on disk.
    ///
    /// Never remove a Claude view's credentials if it holds an unsaved native
    /// Claude account login.
    fn drop(&mut self) {
        if self.provider == Provider::Agy {
            crate::agy::remove_view_ephemera(&self.path, &self._lifetime);
        } else if self.provider == Provider::Claude && !self.unsaved_login {
            let auth_path = self.path.join(Provider::Claude.auth_file());
            if let Ok(seen) = store::json_read::<Value>(&auth_path)
                && !provider::native_login(Provider::Claude, &seen)
            {
                let _storage_lock =
                    acquire_claude_storage_write_lock(&self.path, Duration::from_millis(50));
                let _ = fs::remove_file(&auth_path);
            }
        }
    }
}
impl View {
    /// The global store lock covers migration, shared-home creation and the
    /// credential/MCP writes in `select_locked`. Linking and snapshotting into
    /// the new run directory, which no other process knows about, happen
    /// outside it: a large managed entry must never stall other launches.
    pub fn prepare(store: &Store, account: &Account) -> Result<Self> {
        let home = shared_home(
            &store.root,
            account.provider,
            store.provider_home(account.provider)?,
        )?;
        if home.ancestors().any(|p| p.join(".git").exists()) {
            return Err(Error("provider state must live outside a Git checkout"));
        }
        let lock = store.lock()?;
        if !dir(&home)? {
            return Err(Error("provider home must be an unmanaged directory"));
        }
        let config_path = global_config(account.provider, &home)?;
        let mut all_idle = true;
        let mut leases = Vec::new();
        for candidate in store
            .load()?
            .accounts
            .into_iter()
            .filter(|a| a.provider == account.provider)
        {
            if candidate.label == account.label {
                // Managed peers only write shared state, never these legacy
                // directories. The first prepare may migrate them even if several
                // new sessions registered before reaching this store lock.
                all_idle &= store.live_count(&candidate)? <= 1;
                match store.legacy_lock(&candidate) {
                    Ok(guard) => leases.push(guard),
                    Err(_) => {
                        all_idle = false;
                        continue;
                    }
                }
            } else {
                match store.lease_label(&candidate) {
                    Ok(lease) => leases.push(lease),
                    Err(_) => {
                        all_idle = false;
                        continue;
                    }
                }
            }
            let profile = store.profile(candidate.provider, &candidate.label)?;
            migrate_root(store, candidate.provider, &profile, &home, &config_path)?;
            for legacy in entries(&store.sessions(candidate.provider, &candidate.label)?)? {
                migrate_root(store, candidate.provider, &legacy, &home, &config_path)?;
            }
        }
        if all_idle {
            for legacy in entries(&store.root.join("sessions"))? {
                if legacy
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("run-"))
                    && legacy.join(account.provider.auth_file()).is_file()
                {
                    migrate_root(store, account.provider, &legacy, &home, &config_path)?;
                }
            }
        }
        let parent = store
            .root
            .join("runtimes")
            .join(account.provider.as_str())
            .join(&account.label);
        store::private_dir(&parent)?;
        let pending = tempfile::Builder::new()
            .prefix(".preparing-")
            .tempdir_in(parent)
            .safe("cannot create private launch view")?;
        // Credential hand-outs use a separate lock. This one spans setup,
        // child restarts and final sync, and pins the view's shared home for GC.
        let mut lifetime = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(pending.path().join(VIEW_LIFETIME_LOCK))
            .safe("cannot open launch view lifetime lock")?;
        fs2::FileExt::lock_exclusive(&lifetime).safe("cannot hold launch view lifetime lock")?;
        lifetime
            .write_all(home.as_os_str().as_bytes())
            .safe("cannot record launch view home")?;
        let mut run = OsString::from("run-");
        run.push(OsStr::from_bytes(
            pending
                .path()
                .file_name()
                .unwrap()
                .as_bytes()
                .strip_prefix(b".preparing-")
                .unwrap(),
        ));
        let path = pending.path().with_file_name(run);
        rustix::fs::renameat_with(
            rustix::fs::CWD,
            pending.path(),
            rustix::fs::CWD,
            &path,
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .safe("cannot publish private launch view")?;
        let _ = pending.keep();
        let agy = account.provider == Provider::Agy;
        let mut names: BTreeSet<OsString> = if agy {
            // Only what crate::agy lists is shared; ~/.gemini also holds the
            // Gemini CLI's own login, never linked.
            BTreeSet::new()
        } else {
            entries(&home)?
                .into_iter()
                .map(|p| p.file_name().unwrap().to_owned())
                .collect()
        };
        let dirs = shared_names(account.provider);
        for name in dirs {
            names.insert((*name).into());
            if !exists(&home.join(name)) {
                dir(&home.join(name))?;
            }
        }
        let history = home.join("history.jsonl");
        if !agy && !exists(&history) {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&history)
                .safe("cannot create shared history")?;
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .safe("cannot secure shared history")?;
        }
        if !agy {
            names.insert("history.jsonl".into());
        } else {
            crate::agy::prepare_view(&path, &home)?;
            crate::agy::sweep_finished_views(&store.root.join("runtimes").join("agy"));
        }
        drop(lock);
        let mut view = Self {
            path,
            home,
            provider: account.provider,
            config_path,
            baseline: json!({}),
            account_baseline: json!({}),
            mcp_baseline: json!({}),
            managed: BTreeSet::new(),
            stamps: BTreeMap::new(),
            auth_stamp: None,
            view_auth_stamp: None,
            mcp_stamp: None,
            home_auth_stamp: None,
            unsaved_login: false,
            kept_logins: BTreeMap::new(),
            reported_logins: BTreeSet::new(),
            unsettled_login: None,
            login_settle: LOGIN_SETTLE,
            _lifetime: lifetime,
        };
        for name in names {
            if private(view.provider, &name) {
                continue;
            }
            let src = view.home.join(&name);
            let dst = view.path.join(&name);
            if link(&src) {
                // Never copy or link a dangling symlink into a launch view.
                if src.exists() {
                    snapshot(&src, &dst, 0)?;
                    view.managed.insert(name);
                }
            } else if exists(&src) {
                if let Some(stamp) = stamp(&src) {
                    view.stamps.insert(name.clone(), stamp);
                }
                symlink(&src, &dst).safe("cannot link shared provider state")?;
            }
        }
        let mcp_pushed = {
            let _lock = store.lock()?;
            if view.provider == Provider::Claude {
                view.baseline = shared_config(&read_config(&view.config_path)?);
            }
            view.select_locked(store, account)?
        };
        if let Some(record) = mcp_pushed {
            hand_out_mcp(store, &record, Some(&view.path));
        }
        Ok(view)
    }
    fn select_locked(&mut self, store: &Store, account: &Account) -> Result<Option<Value>> {
        let profile = store.profile(account.provider, &account.label)?;
        let observed = stamp(&profile.join(account.provider.auth_file()));
        let auth = store::read_private(&profile.join(account.provider.auth_file()))?;
        provider::validate_auth(account.provider, &auth)?;
        let mut auth = crate::refresh::launch_auth(
            account.provider,
            &serde_json::from_slice(&auth).safe("invalid profile auth")?,
        );
        let auth_path = self.path.join(account.provider.auth_file());
        // Switch the view and its account label together: a hand-out for the
        // previous account that arrives after this sees the new label.
        let lock = view_lock(&self.path, true)?;
        let _storage_lock = if account.provider == Provider::Claude {
            acquire_claude_storage_write_lock(&self.path, Duration::from_secs(2))
        } else {
            None
        };
        let mut mcp_pushed = None;
        if account.provider == Provider::Claude {
            let seen = store::json_read::<Value>(&auth_path).ok();
            let (record, changed) = self.merge_mcp(store, seen.as_ref())?;
            auth = with_mcp(auth, &record);
            if changed {
                mcp_pushed = Some(record);
            }
        }
        let auth = serde_json::to_vec(&auth).safe("cannot encode launch auth")?;
        // The mark first (see hand_to), so a failed mark never leaves the
        // new login under the previous account's label.
        mark_auth_written(&self.path)?;
        store::atomic(&auth_path, &auth)?;
        carry(&lock, account)?;
        self.view_auth_stamp = stamp(&auth_path);
        if account.provider == Provider::Claude {
            self.mcp_stamp = stamp(&store.mcp_auth(Provider::Claude));
            self.home_auth_stamp = stamp(&self.home.join(Provider::Claude.auth_file()));
        }
        drop(_storage_lock);
        drop(lock);
        self.auth_stamp = observed;
        if account.provider == Provider::Claude {
            let mut config = if self.path.join(".claude.json").exists() {
                shared_config(&store::json_read(&self.path.join(".claude.json"))?)
            } else {
                self.baseline.clone()
            };
            let own = profile.join(".claude.json");
            let own = if own.exists() {
                store::json_read(&own)?
            } else {
                json!({})
            };
            config
                .as_object_mut()
                .unwrap()
                .extend(account_config(&own).as_object().unwrap().clone());
            config
                .as_object_mut()
                .unwrap()
                .entry("hasCompletedOnboarding")
                .or_insert(Value::Bool(true));
            self.account_baseline = account_config(&config);
            store::json_write(&self.path.join(".claude.json"), &config)?;
            // aswap's own config write vouches for nothing: mark after it.
            mark_auth_written(&self.path)?;
        }
        Ok(mcp_pushed)
    }
    /// Merge this view's native MCP OAuth edits into the user's record and
    /// return `(record, changed)` where `changed` indicates that the store-wide
    /// record was updated and should be handed out to other live Claude views.
    /// An unreadable or MCP-less view (mid-write, or not launched yet) deletes
    /// nothing.
    fn merge_mcp(&mut self, store: &Store, seen: Option<&Value>) -> Result<(Value, bool)> {
        let (mut record, mut changed) = mcp_record(store, &self.home)?;
        if let Some(native) = seen.and_then(|auth| auth.get(MCP_OAUTH)) {
            let before = record.clone();
            merge_mcp_record(&self.mcp_baseline, native, &mut record);
            if record != before {
                store::json_write(&store.mcp_auth(Provider::Claude), &record)?;
                changed = true;
            }
        }
        self.mcp_baseline = record.clone();
        Ok((record, changed))
    }
    /// Whether the account's canonical auth changed since this view last
    /// copied it. One stat and no store lock, so a run can ask every tick and
    /// hand a rotated token to its provider within a tick instead of 30s.
    pub fn auth_changed(&self, store: &Store, account: &Account) -> bool {
        store
            .profile(account.provider, &account.label)
            .is_ok_and(|p| stamp(&p.join(account.provider.auth_file())) != self.auth_stamp)
    }
    /// Whether this view should sync now (no store lock, stat-only):
    /// - the account's canonical profile auth changed, OR
    /// - for Claude, either this view's own `.credentials.json` changed (e.g.
    ///   native MCP OAuth login/refresh/clear) or the store-wide MCP OAuth
    ///   record changed (updated by another session).
    pub fn needs_sync(&self, store: &Store, account: &Account) -> bool {
        if self.auth_changed(store, account) {
            return true;
        }
        if self.provider == Provider::Claude {
            let view_changed =
                stamp(&self.path.join(self.provider.auth_file())) != self.view_auth_stamp;
            let mcp_changed = stamp(&store.mcp_auth(Provider::Claude)) != self.mcp_stamp;
            let home_changed =
                stamp(&self.home.join(Provider::Claude.auth_file())) != self.home_auth_stamp;
            return view_changed || mcp_changed || home_changed;
        }
        false
    }
    pub fn select(&mut self, store: &Store, account: &Account) -> Result<()> {
        let mcp_pushed = {
            let _lock = store.lock()?;
            // A login made in this view for the account it carried is saved
            // (or backed up) before the switch replaces it.
            if let Some(previous) = carried(&self.path) {
                let previous = Account {
                    provider: self.provider,
                    label: previous,
                };
                if self.save_native_login(store, &previous, true)? == Hold::Unsaved {
                    self.unsaved_login = true;
                    return Err(Error(
                        "this run's login is neither saved nor backed up; not switching accounts",
                    ));
                }
            }
            self.select_locked(store, account)?
        };
        if let Some(record) = mcp_pushed {
            hand_out_mcp(store, &record, Some(&self.path));
        }
        Ok(())
    }
    /// A provider login made in this view (`claude auth login`, `codex
    /// login`): saved to the profile when it is provably the same account,
    /// otherwise backed up and reported once. Returns whether the view must
    /// keep it for now ([`Hold`]: held or not settled yet, and the next sync
    /// tries again; or its backup failed, so it is the only copy). A launch copy is never taken for a login. With `last` (the
    /// run ends, or the view switches account) a login that can't be saved
    /// now is backed up and reported, so it is never lost.
    fn save_native_login(&mut self, store: &Store, account: &Account, last: bool) -> Result<Hold> {
        if !matches!(self.provider, Provider::Claude | Provider::Codex) {
            return Ok(Hold::Free);
        }
        let provider = self.provider;
        let label = &account.label;
        let auth_path = self.path.join(provider.auth_file());
        if provider == Provider::Codex && !auth_path.exists() {
            if self.reported_logins.insert(String::new()) {
                eprintln!(
                    "aswap: this run's Codex login file was removed (a logout, or a login Codex saved outside its file store, such as the keyring). aswap can't save that login; sign in again with: aswap reauth codex {label}"
                );
            }
            return Ok(Hold::Free);
        }
        let Ok(login) = store::json_read::<Value>(&auth_path) else {
            return Ok(Hold::Free);
        };
        if !provider::native_login(provider, &login) {
            self.unsettled_login = None;
            return Ok(Hold::Free);
        }
        let config_path = self.path.join(".claude.json");
        let config = if provider == Provider::Claude {
            store::json_read(&config_path).unwrap_or_else(|_| json!({}))
        } else {
            json!({})
        };
        let note = provider::credential_pair(provider, &login).unwrap_or_default();
        let key = crate::identity::account_key(provider, &login, &config);
        // Claude writes the account, then the login (at a sign-in and at
        // its own refreshes), and rewrites its config all the time. So a
        // login is settled only once the same login and account have been
        // seen for LOGIN_SETTLE of monotonic time, with the config written
        // after aswap last wrote this view's login (a config from before
        // never vouches for a login). Codex's login names its own account.
        let modified = |path: &Path| fs::metadata(path).and_then(|m| m.modified()).ok();
        let since = match &self.unsettled_login {
            Some((seen, seen_key, at)) if *seen == note && *seen_key == key => *at,
            _ => {
                let now = std::time::Instant::now();
                self.unsettled_login = Some((note.clone(), key.clone(), now));
                now
            }
        };
        let settled = provider == Provider::Codex
            || (modified(&config_path)
                .zip(modified(&auth_written_path(&self.path)))
                .is_some_and(|(config, written)| config > written)
                && since.elapsed() >= self.login_settle);
        let outcome = if settled {
            self.unsettled_login = None;
            match provider::adopt_view_login(store, account, &login, &config) {
                Ok(outcome) => outcome,
                Err(_) => provider::ViewLogin::Held("aswap couldn't check it"),
            }
        } else {
            if !last {
                return Ok(Hold::Kept);
            }
            provider::ViewLogin::Held("its account wasn't written yet")
        };
        let (held, why) = match outcome {
            provider::ViewLogin::Installed => {
                self.reported_logins.remove(&note);
                return Ok(Hold::Free);
            }
            provider::ViewLogin::Held(why) => (true, why),
            provider::ViewLogin::Refused(why) => (false, why),
        };
        let backup = match self.kept_logins.get(&note) {
            Some(backup) => backup.clone(),
            None => {
                match provider::back_up_view_login(store, account, &login, &config, held) {
                    Ok(backup) => {
                        self.kept_logins.insert(note.clone(), backup.clone());
                        backup
                    }
                    Err(e) => {
                        // Never silent: the login is still in the view.
                        if self.reported_logins.insert(format!("{note}:unsaved")) || last {
                            eprintln!(
                                "aswap: the {provider} login made in this run couldn't be saved to {provider}:{label} ({why}) or backed up ({e}); it is still in {}",
                                auth_path.display()
                            );
                        }
                        // Kept in the view, so nothing overwrites it.
                        return Ok(Hold::Unsaved);
                    }
                }
            }
        };
        if self.reported_logins.insert(note) || (held && last) {
            let backup = backup.display();
            if held {
                eprintln!(
                    "aswap: the {provider} login made in this run isn't saved to {provider}:{label} yet ({why}); it is kept in {backup}. {}aswap restore {provider} {label} --from {backup}",
                    if last {
                        "Save it with: "
                    } else {
                        "The next sync tries again; if this run ends first, save it with: "
                    }
                );
            } else {
                eprintln!(
                    "aswap: the {provider} login made in this run was not saved to {provider}:{label}: {why}. It is in {backup}; to replace that profile's login, use: aswap reauth {provider} {label}"
                );
            }
        }
        Ok(if held { Hold::Kept } else { Hold::Free })
    }
    /// The run's last sync, as it ends: a login made in it that can't be
    /// saved now is backed up and reported rather than left behind.
    pub fn sync_last(&mut self, store: &Store, account: &Account) -> Result<()> {
        self.sync_with(store, account, true)
    }
    /// How long a login made in the view must stay unchanged before it is
    /// saved (tests only shorten it).
    #[doc(hidden)]
    pub fn set_login_settle(&mut self, settle: std::time::Duration) {
        self.login_settle = settle;
    }
    pub fn sync(&mut self, store: &Store, account: &Account) -> Result<()> {
        self.sync_with(store, account, false)
    }
    fn sync_with(&mut self, store: &Store, account: &Account, last: bool) -> Result<()> {
        let mut mcp_pushed = None;
        {
            let _lock = store.lock()?;
            let profile = store.profile(account.provider, &account.label)?;
            // A login made inside the run is saved first (it hands the new login
            // to every view, this one included, so no view lock is held), or
            // kept in the view until it can be.
            let hold = self.save_native_login(store, account, last)?;
            self.unsaved_login = hold == Hold::Unsaved;
            let keep_login = hold != Hold::Free;
            // Read the profile and write the view under the view's lock, so a
            // hand-out cannot land in between and be rolled back to the old token.
            let held = view_lock(&self.path, true)?;
            // Coordinate with Claude Code's `.storage-write.lock` so we never
            // read or overwrite `.credentials.json` mid-mutation.
            let storage_lock = if self.provider == Provider::Claude {
                acquire_claude_storage_write_lock(&self.path, Duration::from_millis(150))
            } else {
                None
            };
            let claude_busy = self.provider == Provider::Claude && storage_lock.is_none();
            if !claude_busy {
                // Launch views never own refresh tokens. Re-read the authority rather than
                // letting a stale/late native write roll canonical credentials backwards.
                // Stamp before reading: a write after the read shows up as a change.
                let mut observed = stamp(&profile.join(account.provider.auth_file()));
                let mut canonical: Value =
                    store::json_read(&profile.join(account.provider.auth_file()))?;
                let auth_path = self.path.join(account.provider.auth_file());
                // agy rewrites its login in place: a torn read is None and waits a tick.
                let seen = store::json_read::<Value>(&auth_path).ok();
                // agy refreshes its own login in the view. Adopt a newer one into
                // the profile under the profile's refresh lock, rather than roll the
                // view back to the older login.
                // Under the store lock the refresh lock is only tried (lock order):
                // while it is busy the view keeps its newer login for the next sync.
                let mut agy_busy = false;
                if self.provider == Provider::Agy
                    && let Some(view) = seen.as_ref()
                    && crate::agy::newer_view_login(view, &canonical).is_some()
                {
                    if let Some(_refresh) = store.try_refresh_lock(account)? {
                        let path = profile.join(account.provider.auth_file());
                        let current: Value = store::json_read(&path)?;
                        if let Some(newer) = crate::agy::newer_view_login(view, &current) {
                            store::json_write(&path, &newer)?;
                            canonical = newer;
                            observed = stamp(&path);
                        } else {
                            canonical = current;
                        }
                    } else {
                        agy_busy = true;
                    }
                }
                let mut auth = crate::refresh::launch_auth(account.provider, &canonical);
                if self.provider == Provider::Claude {
                    let (record, changed) = self.merge_mcp(store, seen.as_ref())?;
                    auth = with_mcp(auth, &record);
                    if changed {
                        mcp_pushed = Some(record);
                    }
                }
                // Rewrite only on change, and never over a native write that landed
                // after the read above: that edit merges on the next pass instead.
                // An unreadable agy login is mid-write by agy itself: never write
                // over it; the next tick sees the finished file.
                let mid_write =
                    (self.provider == Provider::Agy && seen.is_none()) || keep_login || agy_busy;
                if !mid_write && seen.as_ref() != Some(&auth) {
                    if store::json_read::<Value>(&auth_path).ok() == seen {
                        mark_auth_written(&self.path)?;
                        store::json_write(&auth_path, &auth)?;
                        self.auth_stamp = observed;
                        self.view_auth_stamp = stamp(&auth_path);
                    } else if let Some(native) = seen.as_ref().and_then(|s| s.get(MCP_OAUTH)) {
                        // Leave the stamps: the next tick retries the canonical copy.
                        self.mcp_baseline = native.clone();
                    }
                } else if !mid_write {
                    self.auth_stamp = observed;
                    self.view_auth_stamp = stamp(&auth_path);
                }
                if self.provider == Provider::Claude {
                    self.mcp_stamp = stamp(&store.mcp_auth(Provider::Claude));
                    self.home_auth_stamp = stamp(&self.home.join(Provider::Claude.auth_file()));
                }
            }
            drop(storage_lock);
            drop(held);
            if self.provider == Provider::Claude {
                let config: Value = store::json_read(&self.path.join(".claude.json"))?;
                if !crate::coordination::follower(store)? {
                    let after = account_config(&config);
                    let own = profile.join(".claude.json");
                    let mut current = if own.exists() {
                        store::json_read(&own)?
                    } else {
                        json!({})
                    };
                    // The account fields merge back only while the view names
                    // the profile's own account: a logout (no account) or a
                    // login of another account inside the run never changes
                    // the account the profile records.
                    let identity =
                        |c: &Value| crate::identity::account_key(Provider::Claude, &json!({}), c);
                    let own_account =
                        identity(&after).is_some() && identity(&after) == identity(&current);
                    if own_account {
                        merge_changes(&self.account_baseline, &after, &mut current);
                        store::json_write(&own, &current)?;
                        self.account_baseline = after;
                    }
                }
                let after = shared_config(&config);
                let mut current = read_config(&self.config_path)?;
                let before = current.clone();
                // Only shared keys enter the diff; home-owned account and process
                // state stays untouched, even when the run adds or removes it.
                merge_changes(&self.baseline, &after, &mut current);
                if current != before && store::no_links(&self.config_path).is_ok() {
                    store::json_write(&self.config_path, &current)?;
                }
                self.baseline = after;
            }
            if self.provider == Provider::Agy {
                // Everything an agy view shares is a link; the rest is its own.
                return Ok(());
            }
            for path in entries(&self.path)? {
                let name = path.file_name().unwrap();
                if private(self.provider, name) || self.managed.contains(name) || link(&path) {
                    continue;
                }
                let dest = self.home.join(name);
                if link(&dest) {
                    continue;
                }
                // Providers may atomically replace a launch-view symlink. Only
                // publish ordinary configuration files when the source is unchanged.
                let configurable = matches!(
                    name.to_str(),
                    Some("settings.json" | "config.toml" | "CLAUDE.md" | "keybindings.json")
                );
                if configurable
                    && path.is_file()
                    && self
                        .stamps
                        .get(name)
                        .is_some_and(|before| stamp(&dest).as_ref() == Some(before))
                {
                    let mut temp = tempfile::NamedTempFile::new_in(&self.home)
                        .safe("cannot prepare shared config")?;
                    std::io::copy(
                        &mut File::open(&path).safe("cannot read launch config")?,
                        &mut temp,
                    )
                    .safe("cannot copy launch config")?;
                    temp.flush().safe("cannot flush shared config")?;
                    temp.as_file()
                        .sync_all()
                        .safe("cannot sync shared config")?;
                    temp.persist(&dest).safe("cannot publish shared config")?;
                    if let Some(stamp) = stamp(&dest) {
                        self.stamps.insert(name.to_owned(), stamp);
                    }
                } else {
                    merge_new(&path, &dest)?;
                }
            }
        }
        if let Some(record) = mcp_pushed {
            hand_out_mcp(store, &record, Some(&self.path));
        }
        Ok(())
    }
}

#[cfg(test)]
mod config_tests {
    use super::*;
    #[test]
    fn snapshot_omits_only_account_and_top_level_process_keys() {
        let config = json!({
            "oauthAccount": {"accountUuid": "synthetic"},
            "fullscreenBootPending": {"123": {"startedAt": 1}},
            "fullscreenBootStrikes": {"count": 2},
            "fullscreenAutoDisabled": {"strikes": 2},
            "fullscreenUpsellSeenCount": 3,
            "theme": "dark",
            "projects": {"synthetic": {"fullscreenBootPending": true}}
        });
        assert_eq!(
            shared_config(&config),
            json!({
                "fullscreenUpsellSeenCount": 3,
                "theme": "dark",
                "projects": {"synthetic": {"fullscreenBootPending": true}}
            })
        );
    }
    #[test]
    fn process_changes_preserve_home_state_while_other_keys_merge() {
        let base = shared_config(&json!({"theme": "dark"}));
        let after = shared_config(&json!({
            "theme": "light",
            "fullscreenBootPending": {"456": {"startedAt": 2}},
            "fullscreenBootStrikes": {"count": 3},
            "fullscreenAutoDisabled": {"strikes": 3}
        }));
        for mut current in [
            json!({"theme": "dark"}),
            json!({
                "theme": "dark",
                "fullscreenBootPending": {"123": {"startedAt": 1}},
                "fullscreenBootStrikes": {"count": 1},
                "fullscreenAutoDisabled": {"strikes": 2}
            }),
        ] {
            let mut expected = current.clone();
            expected["theme"] = json!("light");
            merge_changes(&base, &after, &mut current);
            assert_eq!(current, expected);
        }
    }
}

#[cfg(test)]
mod mcp_and_lock_tests {
    use super::*;

    #[test]
    fn lock_entries_are_classified_as_private() {
        for provider in [Provider::Claude, Provider::Codex] {
            for name in [
                ".storage-write",
                ".storage-write.lock",
                "mcp-refresh-plugin_hm_macro_bb2248a532036671.lock",
                "mcp-refresh-plugin_hm_macro_bb2248a532036671.lock.lock",
                ".oauth_refresh.lock",
                ".oauth_refresh.lock.owner",
                "daemon.lock",
                "scheduled_tasks.lock",
                "history.jsonl.lock",
                ".claude.json.lock",
                "custom.lockfile",
            ] {
                assert!(
                    private(provider, OsStr::new(name)),
                    "expected {name} to be private for {provider}"
                );
            }
            for shared in [
                "projects",
                "sessions",
                "settings.json",
                "history.jsonl",
                "mcp-needs-auth-cache.json",
                "skills",
                "plugins",
                "CLAUDE.md",
            ] {
                assert!(
                    !private(provider, OsStr::new(shared)),
                    "expected {shared} to remain shared for {provider}"
                );
            }
        }
    }

    #[test]
    fn merge_mcp_record_reauth_beats_concurrent_clear_and_never_reverts() {
        let t1 = json!({
            "macro|1": {
                "serverName": "macro",
                "accessToken": "synthetic-t1",
                "refreshToken": "synthetic-r1",
                "expiresAt": 1000,
                "clientId": "synthetic-c1"
            }
        });
        // Session A cleared tokens on invalid_grant -> empty accessToken, no refreshToken.
        let mut current = json!({
            "macro|1": {
                "serverName": "macro",
                "accessToken": "",
                "discoveryState": {"oauthMetadataFound": true}
            }
        });
        // Session B (still at baseline t1) re-authenticated with brand new grant t3.
        let t3 = json!({
            "macro|1": {
                "serverName": "macro",
                "accessToken": "synthetic-t3",
                "refreshToken": "synthetic-r3",
                "expiresAt": 5000,
                "clientId": "synthetic-c3"
            }
        });
        merge_mcp_record(&t1, &t3, &mut current);
        assert_eq!(current["macro|1"], t3["macro|1"]);

        // Same when Session A removed the entry completely from current.
        let mut removed = json!({});
        merge_mcp_record(&t1, &t3, &mut removed);
        assert_eq!(removed["macro|1"], t3["macro|1"]);
    }

    #[test]
    fn merge_mcp_record_stale_wipe_never_clobbers_newer_rotation() {
        let t1 = json!({
            "macro|1": {
                "serverName": "macro",
                "accessToken": "synthetic-t1",
                "refreshToken": "synthetic-r1",
                "expiresAt": 1000
            }
        });
        // Session A already rotated to t2.
        let t2 = json!({
            "macro|1": {
                "serverName": "macro",
                "accessToken": "synthetic-t2",
                "refreshToken": "synthetic-r2",
                "expiresAt": 2000
            }
        });
        // Session B hit invalid_grant on t1 and cleared its tokens.
        let wiped = json!({
            "macro|1": {
                "serverName": "macro",
                "accessToken": "",
                "discoveryState": {"oauthMetadataFound": true}
            }
        });
        let mut current = t2.clone();
        merge_mcp_record(&t1, &wiped, &mut current);
        assert_eq!(current, t2);

        // A stale full removal from Session B also must not delete t2.
        let mut current2 = t2.clone();
        merge_mcp_record(&t1, &json!({}), &mut current2);
        assert_eq!(current2, t2);
    }

    #[test]
    fn merge_mcp_record_replaces_grants_atomically_without_frankentokens() {
        let base = json!({
            "macro|1": {
                "serverName": "macro",
                "accessToken": "synthetic-t1",
                "refreshToken": "synthetic-r1",
                "expiresAt": 1000,
                "clientId": "synthetic-c1",
                "scope": "old"
            }
        });
        // Concurrent rotation A (expires 2000, client c1).
        let mut current = json!({
            "macro|1": {
                "serverName": "macro",
                "accessToken": "synthetic-t2",
                "refreshToken": "synthetic-r2",
                "expiresAt": 2000,
                "clientId": "synthetic-c1",
                "scope": "old"
            }
        });
        // Concurrent fresh re-auth B (expires 5000, new DCR client c2, no scope field).
        let native = json!({
            "macro|1": {
                "serverName": "macro",
                "accessToken": "synthetic-t3",
                "refreshToken": "synthetic-r3",
                "expiresAt": 5000,
                "clientId": "synthetic-c2"
            }
        });
        merge_mcp_record(&base, &native, &mut current);
        assert_eq!(current["macro|1"], native["macro|1"]);
        assert!(current["macro|1"].get("scope").is_none());
    }

    #[test]
    fn merge_mcp_record_honors_uncontended_clear_authentication() {
        let t1 = json!({
            "macro|1": {
                "serverName": "macro",
                "accessToken": "synthetic-t1",
                "refreshToken": "synthetic-r1",
                "expiresAt": 1000
            },
            "linear|1": {
                "serverName": "linear",
                "accessToken": "synthetic-l1",
                "expiresAt": 9000
            }
        });
        let after_clear = json!({
            "linear|1": {
                "serverName": "linear",
                "accessToken": "synthetic-l1",
                "expiresAt": 9000
            }
        });
        let mut current = t1.clone();
        merge_mcp_record(&t1, &after_clear, &mut current);
        assert!(current.get("macro|1").is_none());
        assert_eq!(current["linear|1"]["accessToken"], "synthetic-l1");
    }
}

#[cfg(test)]
mod sqlite_tests {
    use super::*;

    #[test]
    fn progressing_backup_uses_no_lock_wait_budget_and_checks_pressure_between_steps() {
        let source = rusqlite::Connection::open_in_memory().unwrap();
        source
            .execute_batch(
                "CREATE TABLE payload (data BLOB);
                 WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<200)
                 INSERT INTO payload SELECT zeroblob(8192) FROM ids;",
            )
            .unwrap();
        let mut target = rusqlite::Connection::open_in_memory().unwrap();
        let mut checks = 0;
        let backup = rusqlite::backup::Backup::new(&source, &mut target).unwrap();
        copy_sqlite_pages(
            &backup,
            || {
                checks += 1;
                if checks == 2 {
                    return Err(Error("synthetic I/O pressure stop"));
                }
                Ok(())
            },
            Duration::ZERO,
        )
        .unwrap_err();
        assert_eq!(checks, 2);
        copy_sqlite_pages(&backup, || Ok(()), Duration::ZERO).unwrap();
        drop(backup);
        let rows: u32 = target
            .query_row("SELECT count(*) FROM payload", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 200);
    }

    #[test]
    fn locked_backup_respects_its_stall_timeout() {
        let source = rusqlite::Connection::open_in_memory().unwrap();
        source
            .execute_batch(
                "CREATE TABLE payload (id INTEGER); BEGIN; INSERT INTO payload VALUES (1);",
            )
            .unwrap();
        let mut target = rusqlite::Connection::open_in_memory().unwrap();
        let backup = rusqlite::backup::Backup::new(&source, &mut target).unwrap();
        let failure = copy_sqlite_pages(&backup, || Ok(()), Duration::ZERO).unwrap_err();
        assert_eq!(
            failure.0,
            "SQLite snapshot made no progress before timeout; original retained"
        );
    }

    #[test]
    fn live_wal_snapshots_include_committed_rows_and_omit_sidecars() {
        let t = tempfile::tempdir().unwrap();
        let source = t.path().join("source");
        fs::create_dir(&source).unwrap();
        let db = source.join("thread_history_1.sqlite");
        let writer = rusqlite::Connection::open(&db).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE items (id INTEGER); INSERT INTO items VALUES (42);").unwrap();
        assert!(source.join("thread_history_1.sqlite-wal").exists());
        for managed in [false, true] {
            let dest = t
                .path()
                .join(if managed { "snapshot" } else { "migration" });
            if managed {
                snapshot(&source, &dest, 0).unwrap();
            } else {
                merge_new(&source, &dest).unwrap();
            }
            assert!(!dest.join("thread_history_1.sqlite-wal").exists());
            assert!(!dest.join("thread_history_1.sqlite-shm").exists());
            let reader = rusqlite::Connection::open(dest.join("thread_history_1.sqlite")).unwrap();
            assert_eq!(
                reader
                    .query_row("SELECT id FROM items", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                42
            );
            assert_eq!(
                reader
                    .query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
                    .unwrap(),
                "ok"
            );
        }
    }
    #[test]
    fn failed_sqlite_snapshot_is_not_published_and_original_is_retained() {
        let t = tempfile::tempdir().unwrap();
        let source = t.path().join("broken.sqlite");
        fs::write(
            &source,
            [b"SQLite format 3\0".as_slice(), &[0u8; 200]].concat(),
        )
        .unwrap();
        let dest = t.path().join("new.sqlite");
        assert!(new_file(&source, &dest).is_err());
        assert!(!dest.exists());
        assert!(source.exists());
    }

    #[test]
    fn agy_view_drop_removes_auth_and_four_exact_index_files_only() {
        let t = tempfile::tempdir().unwrap();
        let view_path = t.path().join("run-drop-agy");
        let app = view_path.join(crate::agy::APP);
        fs::create_dir_all(&app).unwrap();
        let lock_path = view_path.join(VIEW_LIFETIME_LOCK);
        let lifetime = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
            .unwrap();
        fs2::FileExt::lock_exclusive(&lifetime).unwrap();
        fs::write(view_path.join(crate::agy::AUTH_FILE), b"{}").unwrap();
        for f in crate::agy::DISPOSABLE_INDEX_FILES {
            fs::write(app.join(f), b"index").unwrap();
        }
        fs::write(app.join("conversation_summaries.db.bak"), b"keep").unwrap();
        fs::write(app.join("settings.json"), b"{}").unwrap();

        let view = View {
            path: view_path.clone(),
            home: t.path().join("home"),
            provider: Provider::Agy,
            config_path: t.path().join("cfg"),
            baseline: json!({}),
            account_baseline: json!({}),
            mcp_baseline: json!({}),
            managed: BTreeSet::new(),
            stamps: BTreeMap::new(),
            auth_stamp: None,
            view_auth_stamp: None,
            mcp_stamp: None,
            home_auth_stamp: None,
            unsaved_login: false,
            kept_logins: BTreeMap::new(),
            reported_logins: BTreeSet::new(),
            unsettled_login: None,
            login_settle: LOGIN_SETTLE,
            _lifetime: lifetime,
        };
        drop(view);

        assert!(!view_path.join(crate::agy::AUTH_FILE).exists());
        for f in crate::agy::DISPOSABLE_INDEX_FILES {
            assert!(!app.join(f).exists(), "{f} should be removed on View::drop");
        }
        assert_eq!(
            fs::read(app.join("conversation_summaries.db.bak")).unwrap(),
            b"keep"
        );
        assert_eq!(fs::read(app.join("settings.json")).unwrap(), b"{}");
    }
}
