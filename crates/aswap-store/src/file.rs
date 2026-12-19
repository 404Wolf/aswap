//! `FileStore`: the [`TokenStore`] for tests and a single machine.
//!
//! One private directory (0700) holding:
//!
//! - `store.json` (0600): every table of schema v1 in one JSON document,
//!   secrets sealed. Each write goes to a temp file, is synced, and renamed
//!   over it, so a reader or a crash sees the old or the new store, never a
//!   mix.
//! - `store.lock`: `flock`ed around every transaction (shared to read,
//!   exclusive to write), which makes `put_secret`'s compare-and-swap
//!   atomic across threads and processes.
//! - `daemon.lock`: `flock`ed by the [`DaemonLease`] holder for its whole
//!   life; the kernel drops it when the holder dies.
use crate::crypto::{MasterKey, NONCE_LEN};
use crate::{
    AccountRow, AccountSpec, AccountState, Block, DaemonLease, DaemonRow, Error, Event, Generation,
    HostName, HostRow, LeaseGuard, Result, SealedRow, Secret, Settings, TokenStore, UsageRow, now,
};
use aswap_core::AccountId;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The schema version this build writes and reads.
pub const SCHEMA: u32 = 1;
/// Events kept by default.
pub const DEFAULT_EVENT_CAP: usize = 10_000;

const STORE: &str = "store.json";
const TEMP: &str = ".store.json.tmp";
const LOCK: &str = "store.lock";
const DAEMON_LOCK: &str = "daemon.lock";

/// The file-backed store. See the module docs.
pub struct FileStore {
    dir: PathBuf,
    key: MasterKey,
    event_cap: usize,
}

impl FileStore {
    /// Opens (creating if needed) the store in `dir`. Refuses a directory
    /// or store file that group or others can access, and a store written
    /// by a newer schema.
    pub fn open(dir: &Path, key: MasterKey) -> Result<Self> {
        match std::fs::symlink_metadata(dir) {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {
                std::fs::create_dir_all(dir)?;
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
            }
            Err(e) => return Err(e.into()),
        }
        check_private(&std::fs::symlink_metadata(dir)?, true)?;
        let store = Self {
            dir: dir.to_path_buf(),
            key,
            event_cap: DEFAULT_EVENT_CAP,
        };
        store.read(|_| Ok(()))?;
        Ok(store)
    }

    /// Keeps at most `cap` (at least 1) events.
    pub fn with_event_cap(mut self, cap: usize) -> Self {
        self.event_cap = cap.max(1);
        self
    }

    pub fn event_cap(&self) -> usize {
        self.event_cap
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The sealed row of `id`'s secret, as stored (for tests and audits).
    pub fn sealed(&self, id: &AccountId) -> Result<Option<SealedRow>> {
        self.read(|s| s.secrets.get(id).map(SealedFile::row).transpose())
    }

    /// Overwrites `id`'s sealed row as is (for tests: tampering).
    pub fn put_sealed(&self, id: &AccountId, row: &SealedRow) -> Result<()> {
        self.write(|s| {
            s.secrets.insert(id.clone(), SealedFile::from(row));
            Ok(())
        })
    }

    /// The daemon row of the last lease holder.
    pub fn daemon(&self) -> Result<Option<DaemonRow>> {
        self.read(|s| Ok(s.daemon.clone()))
    }

    fn read<T>(&self, f: impl FnOnce(&State) -> Result<T>) -> Result<T> {
        transaction(&self.dir, false, |s| f(s))
    }

    fn write<T>(&self, f: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        transaction(&self.dir, true, f)
    }
}

impl TokenStore for FileStore {
    fn lease_daemon(&self, host: &str) -> Result<DaemonLease> {
        let host = HostName::new(host)?;
        let file = open_private(&self.dir.join(DAEMON_LOCK))?;
        if let Err(e) = file.try_lock_exclusive() {
            return Err(if e.kind() == fs2::lock_contended_error().kind() {
                Error::LeaseHeld
            } else {
                e.into()
            });
        }
        let (pid, at) = (std::process::id(), now());
        self.write(|s| {
            s.daemon = Some(DaemonRow {
                host: host.clone(),
                pid,
                rev: env!("CARGO_PKG_VERSION").into(),
                started_at: at,
                heartbeat_at: at,
            });
            Ok(())
        })?;
        let guard = FileLease {
            dir: self.dir.clone(),
            _lock: file,
        };
        Ok(DaemonLease::new(host, pid, at, Box::new(guard)))
    }

    fn accounts(&self) -> Result<Vec<AccountRow>> {
        self.read(|s| Ok(s.accounts.clone()))
    }

    fn upsert_account(&self, a: &AccountSpec) -> Result<AccountId> {
        a.check()?;
        self.write(|s| {
            let at = now();
            if let Some(row) = s
                .accounts
                .iter_mut()
                .find(|r| r.kind == a.kind && r.label == a.label)
            {
                row.identity = a.identity.clone();
                row.reserved = a.reserved;
                row.updated_at = at;
                return Ok(row.id.clone());
            }
            let id = crate::new_account_id()?;
            s.accounts.push(AccountRow {
                id: id.clone(),
                kind: a.kind.clone(),
                label: a.label.clone(),
                identity: a.identity.clone(),
                reserved: a.reserved,
                state: AccountState::NeedsLogin,
                updated_at: at,
            });
            Ok(id)
        })
    }

    fn set_state(&self, id: AccountId, state: AccountState) -> Result<()> {
        self.write(|s| {
            let row = s.account_mut(&id)?;
            row.state = state;
            row.updated_at = now();
            Ok(())
        })
    }

    fn secret(&self, id: AccountId) -> Result<Option<(Generation, Secret)>> {
        let sealed = self.read(|s| {
            s.account(&id)?;
            s.secrets.get(&id).map(SealedFile::row).transpose()
        })?;
        sealed
            .map(|row| Ok((row.generation, self.key.open(&id, &row)?)))
            .transpose()
    }

    fn put_secret(&self, id: AccountId, expect: Generation, secret: &Secret) -> Result<Generation> {
        self.write(|s| {
            s.account(&id)?;
            let current = s
                .secrets
                .get(&id)
                .map_or(Generation::NONE, |f| f.generation);
            if current != expect {
                return Err(Error::Conflict { current });
            }
            let next = expect.next();
            let row = self.key.seal(&id, next, secret, now())?;
            s.secrets.insert(id, SealedFile::from(&row));
            Ok(next)
        })
    }

    fn put_usage(&self, id: AccountId, u: &UsageRow) -> Result<()> {
        u.check()?;
        if u.account != id {
            return Err(Error::Invalid("invalid-usage-account"));
        }
        self.write(|s| {
            s.account(&id)?;
            let mut row = u.clone();
            match s.usage.iter_mut().find(|r| r.account == id) {
                Some(old) => {
                    row.version = old.version + 1;
                    *old = row;
                }
                None => {
                    row.version = 1;
                    s.usage.push(row);
                }
            }
            Ok(())
        })
    }

    fn usage(&self) -> Result<Vec<UsageRow>> {
        self.read(|s| Ok(s.usage.clone()))
    }

    fn settings(&self) -> Result<Settings> {
        self.read(|s| Ok(s.settings.clone()))
    }

    fn put_settings(&self, settings: &Settings) -> Result<()> {
        self.write(|s| {
            s.settings = settings.clone();
            Ok(())
        })
    }

    fn hosts(&self) -> Result<Vec<HostRow>> {
        self.read(|s| Ok(s.hosts.clone()))
    }

    fn put_host(&self, h: &HostRow) -> Result<()> {
        h.policy.check()?;
        self.write(|s| {
            match s.hosts.iter_mut().find(|r| r.name == h.name) {
                Some(old) => *old = h.clone(),
                None => s.hosts.push(h.clone()),
            }
            Ok(())
        })
    }

    fn record(&self, e: &Event) -> Result<()> {
        let cap = self.event_cap;
        self.write(|s| {
            s.events.push_back(e.clone());
            while s.events.len() > cap {
                s.events.pop_front();
            }
            Ok(())
        })
    }

    fn events(&self, limit: usize) -> Result<Vec<Event>> {
        self.read(|s| {
            let skip = s.events.len().saturating_sub(limit);
            Ok(s.events.iter().skip(skip).cloned().collect())
        })
    }

    fn put_blocks(&self, blocks: &[Block]) -> Result<()> {
        let mut seen = BTreeSet::new();
        if !blocks.iter().all(|b| seen.insert(&b.account)) {
            return Err(Error::Invalid("invalid-blocks-duplicate"));
        }
        self.write(|s| {
            for b in blocks {
                s.account(&b.account)?;
            }
            s.blocks = blocks.to_vec();
            Ok(())
        })
    }

    fn blocks(&self) -> Result<Vec<Block>> {
        self.read(|s| Ok(s.blocks.clone()))
    }
}

/// Holds `daemon.lock` for the lease's life.
struct FileLease {
    dir: PathBuf,
    _lock: File,
}

impl LeaseGuard for FileLease {
    fn heartbeat(&mut self, at: u64) -> Result<()> {
        transaction(&self.dir, true, |s| {
            if let Some(row) = &mut s.daemon {
                row.heartbeat_at = at;
            }
            Ok(())
        })
    }
}

/// Every table, as stored in `store.json`.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    schema: u32,
    accounts: Vec<AccountRow>,
    secrets: BTreeMap<AccountId, SealedFile>,
    usage: Vec<UsageRow>,
    blocks: Vec<Block>,
    settings: Settings,
    hosts: Vec<HostRow>,
    events: VecDeque<Event>,
    daemon: Option<DaemonRow>,
}

impl State {
    fn account(&self, id: &AccountId) -> Result<&AccountRow> {
        self.accounts
            .iter()
            .find(|r| &r.id == id)
            .ok_or(Error::NotFound)
    }
    fn account_mut(&mut self, id: &AccountId) -> Result<&mut AccountRow> {
        self.accounts
            .iter_mut()
            .find(|r| &r.id == id)
            .ok_or(Error::NotFound)
    }
}

/// Only the version, read before the rest so a newer store is refused
/// rather than misread.
#[derive(Deserialize)]
struct Header {
    schema: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SealedFile {
    generation: Generation,
    key_id: String,
    nonce: String,
    ciphertext: String,
    harvested_at: u64,
}

impl SealedFile {
    fn row(&self) -> Result<SealedRow> {
        let nonce: [u8; NONCE_LEN] = B64
            .decode(&self.nonce)
            .ok()
            .and_then(|n| n.try_into().ok())
            .ok_or(Error::Corrupt)?;
        Ok(SealedRow {
            generation: self.generation,
            key_id: self.key_id.clone(),
            nonce,
            ciphertext: B64.decode(&self.ciphertext).map_err(|_| Error::Corrupt)?,
            harvested_at: self.harvested_at,
        })
    }
}

impl From<&SealedRow> for SealedFile {
    fn from(row: &SealedRow) -> Self {
        Self {
            generation: row.generation,
            key_id: row.key_id.clone(),
            nonce: B64.encode(row.nonce),
            ciphertext: B64.encode(&row.ciphertext),
            harvested_at: row.harvested_at,
        }
    }
}

/// Runs `f` on the store under `store.lock` (exclusive when `write`), and
/// when writing saves the result atomically. Nothing is saved if `f` fails.
fn transaction<T>(dir: &Path, write: bool, f: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
    let lock = open_private(&dir.join(LOCK))?;
    if write {
        lock.lock_exclusive()?;
    } else {
        lock.lock_shared()?;
    }
    let mut state = load(dir)?;
    let out = f(&mut state)?;
    if write {
        save(dir, &state)?;
    }
    Ok(out)
}

fn load(dir: &Path) -> Result<State> {
    let mut file = match File::open(dir.join(STORE)) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Ok(State {
                schema: SCHEMA,
                ..State::default()
            });
        }
        Err(e) => return Err(e.into()),
    };
    check_private(&file.metadata()?, false)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let header: Header = serde_json::from_slice(&bytes).map_err(|_| Error::Corrupt)?;
    if header.schema > SCHEMA {
        return Err(Error::NewerSchema);
    }
    if header.schema < SCHEMA {
        return Err(Error::Corrupt);
    }
    serde_json::from_slice(&bytes).map_err(|_| Error::Corrupt)
}

fn save(dir: &Path, state: &State) -> Result<()> {
    let bytes = serde_json::to_vec(state).map_err(|_| Error::Corrupt)?;
    let temp = dir.join(TEMP);
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temp)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temp, dir.join(STORE))?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn open_private(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    check_private(&file.metadata()?, false)?;
    Ok(file)
}

/// The store's directory must be ours and 0700 (or stricter), its files
/// ours and 0600 (or stricter).
fn check_private(meta: &std::fs::Metadata, dir: bool) -> Result<()> {
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    let kind_ok = if dir { meta.is_dir() } else { meta.is_file() };
    if !kind_ok || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(Error::Permissions);
    }
    Ok(())
}
