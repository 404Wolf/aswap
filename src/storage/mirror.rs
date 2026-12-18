//! Keeps a remote backend in step with the store's local working copy.
//!
//! Provider CLIs read credentials from files, runtime views link to them,
//! and every writer in aswap already holds the store lock. So the working
//! copy stays on disk and the remote backend is its durable copy:
//!
//! * when the first store lock in a process is taken, [`Mirror::hydrate`]
//!   loads what the backend holds and restores any tracked file that is
//!   missing locally (a rebuilt disk recovers from the database), and
//!   brings `state.json` in line with the authoritative remote state;
//! * just before every store lock is released, [`Mirror::commit`] writes
//!   each tracked file whose contents changed, and removes records of
//!   accounts that are no longer in the state, in one transaction.
//!
//! Tracked: each account's credential files and usage cache, the MCP OAuth
//! records and `coordination.json`. `state.json` is written through by
//! `Store::save` directly. Only digests are kept in memory, never contents.
use super::{Change, Key, StorageBackend, credential_files, fs::FsBackend};
use crate::provider::Provider;
use crate::{Error, Result, store};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// How long a successful refresh-owner check is trusted before re-checking.
const OWNER_TTL: Duration = Duration::from_secs(60);

/// The process-wide mirror of `root` into `backend`, so every store handle
/// shares one digest cache (and commits each change once).
pub fn shared(backend: &Arc<dyn StorageBackend>, root: &Path) -> Arc<Mirror> {
    type Cache = Mutex<Vec<((usize, PathBuf), Arc<Mirror>)>>;
    static CACHE: std::sync::OnceLock<Cache> = std::sync::OnceLock::new();
    let id = (
        Arc::as_ptr(backend) as *const () as usize,
        root.to_path_buf(),
    );
    let mut cache = CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some((_, mirror)) = cache.iter().find(|(k, _)| *k == id) {
        return mirror.clone();
    }
    let mirror = Arc::new(Mirror::new(backend.clone(), root.to_path_buf()));
    cache.push((id, mirror.clone()));
    mirror
}

pub struct Mirror {
    backend: Arc<dyn StorageBackend>,
    local: FsBackend,
    /// SHA-256 of what the backend holds for each tracked key, or `None`
    /// before the first hydrate.
    known: Mutex<Option<BTreeMap<Key, [u8; 32]>>>,
    owner_checked: Mutex<Option<(String, Instant)>>,
}

impl Mirror {
    pub fn new(backend: Arc<dyn StorageBackend>, root: PathBuf) -> Self {
        Self {
            backend,
            local: FsBackend::new(root),
            known: Mutex::new(None),
            owner_checked: Mutex::new(None),
        }
    }

    pub fn backend(&self) -> &Arc<dyn StorageBackend> {
        &self.backend
    }

    fn root(&self) -> &Path {
        self.local.root()
    }

    /// The accounts named by the local `state.json`, or `None` when it is
    /// missing or unreadable (then nothing is ever deleted remotely).
    fn accounts(&self) -> Option<Vec<(Provider, String)>> {
        let path = self.root().join("state.json");
        let state: store::State = store::json_read(&path).ok()?;
        Some(
            state
                .accounts
                .iter()
                .map(|a| (a.provider, a.label.clone()))
                .collect(),
        )
    }

    /// Every key the mirror is responsible for, given the account list.
    fn tracked(accounts: &[(Provider, String)]) -> Vec<Key> {
        let mut keys = vec![Key::Coordination];
        for provider in [Provider::Claude, Provider::Codex, Provider::Agy] {
            keys.push(Key::McpAuth { provider });
        }
        for (provider, label) in accounts {
            for file in credential_files(*provider) {
                keys.push(Key::Credential {
                    provider: *provider,
                    label: label.clone(),
                    file,
                });
            }
            keys.push(Key::Usage {
                provider: *provider,
                label: label.clone(),
            });
        }
        keys
    }

    /// First contact in this process: learn the remote digests, make the
    /// local state match the remote state, and restore tracked files that
    /// are missing locally. Local files that exist are never overwritten
    /// here: a newer local write that was not committed yet (a crash
    /// between write and unlock) wins and is committed on release.
    pub fn hydrate(&self) -> Result<()> {
        let mut known = self.known.lock().unwrap_or_else(|e| e.into_inner());
        if known.is_some() {
            return Ok(());
        }
        let mut digests = BTreeMap::new();
        let mut remote = BTreeMap::new();
        for key in self.backend.keys()? {
            if key == Key::SwitchGate {
                continue;
            }
            if let Some(bytes) = self.backend.read(&key)? {
                digests.insert(key.clone(), super::crypto::sha256(&bytes));
                remote.insert(key, bytes);
            }
        }
        match remote.remove(&Key::State) {
            Some(state) => {
                if self.local.read(&Key::State)?.as_deref() != Some(state.as_slice()) {
                    self.local.write(&Key::State, &state)?;
                }
            }
            // Committing local files into a backend that holds no state
            // would be a partial, unverified migration.
            None if self.local.read(&Key::State)?.is_some() => {
                return Err(Error(super::NOT_MIGRATED));
            }
            None => {}
        }
        let accounts = self.accounts().unwrap_or_default();
        for key in Self::tracked(&accounts) {
            if let Some(bytes) = remote.get(&key)
                && self.local.read(&key)?.is_none()
            {
                self.local.write(&key, bytes)?;
            }
        }
        *known = Some(digests);
        Ok(())
    }

    /// Persist every tracked file that changed since the backend last saw
    /// it, and drop records of removed accounts. Returns how many records
    /// changed. On failure nothing is marked as persisted, so the next
    /// release retries.
    pub fn commit(&self) -> Result<usize> {
        let mut guard = self.known.lock().unwrap_or_else(|e| e.into_inner());
        let Some(known) = guard.as_mut() else {
            // Never hydrated (the lock was taken without the backend):
            // there is nothing safe to compare against.
            return Ok(0);
        };
        let accounts = self.accounts();
        let tracked = Self::tracked(accounts.as_deref().unwrap_or_default());
        let mut puts: Vec<(Key, Vec<u8>, [u8; 32])> = Vec::new();
        for key in &tracked {
            if let Some(bytes) = self.local.read(key)? {
                let digest = super::crypto::sha256(&bytes);
                if known.get(key) != Some(&digest) {
                    puts.push((key.clone(), bytes, digest));
                }
            }
        }
        // Remote records of accounts no longer in the state (removed or
        // renamed) go too, but only when the state was readable.
        let removals: Vec<Key> = match &accounts {
            Some(accounts) => known
                .keys()
                .filter(|key| match key {
                    Key::Credential {
                        provider, label, ..
                    }
                    | Key::Usage { provider, label } => {
                        !accounts.iter().any(|(p, l)| p == provider && l == label)
                    }
                    _ => false,
                })
                .cloned()
                .collect(),
            None => Vec::new(),
        };
        if puts.is_empty() && removals.is_empty() {
            return Ok(0);
        }
        let mut changes: Vec<Change<'_>> = puts
            .iter()
            .map(|(key, bytes, _)| Change::Put(key, bytes))
            .collect();
        changes.extend(removals.iter().map(Change::Remove));
        self.backend.apply(&changes)?;
        let count = changes.len();
        for (key, _, digest) in puts {
            known.insert(key, digest);
        }
        for key in removals {
            known.remove(&key);
        }
        Ok(count)
    }

    /// Note that `key` now holds `bytes` remotely (written outside commit).
    pub fn record(&self, key: &Key, bytes: &[u8]) {
        if let Some(known) = self
            .known
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            known.insert(key.clone(), super::crypto::sha256(bytes));
        }
    }

    /// Claim (or confirm) this host as the only refresh owner, at most
    /// once per [`OWNER_TTL`].
    pub fn require_owner(&self, host: &str) -> Result<()> {
        let mut checked = self.owner_checked.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((name, at)) = checked.as_ref()
            && name == host
            && at.elapsed() < OWNER_TTL
        {
            return Ok(());
        }
        self.backend.claim_refresh_owner(host)?;
        *checked = Some((host.to_owned(), Instant::now()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::fs::FsBackend;

    /// A second file store stands in for the remote backend.
    fn pair() -> (tempfile::TempDir, Mirror, Arc<FsBackend>) {
        let dir = tempfile::tempdir().unwrap();
        let remote = Arc::new(FsBackend::new(dir.path().join("remote")));
        let mirror = Mirror::new(remote.clone(), dir.path().join("local"));
        (dir, mirror, remote)
    }

    fn state(labels: &[&str]) -> Vec<u8> {
        let accounts: Vec<_> = labels
            .iter()
            .map(|l| serde_json::json!({"provider":"claude","label":l}))
            .collect();
        serde_json::to_vec(&serde_json::json!({"accounts":accounts,"active":{}})).unwrap()
    }

    fn cred(label: &str) -> Key {
        Key::Credential {
            provider: Provider::Claude,
            label: label.into(),
            file: ".credentials.json",
        }
    }

    #[test]
    fn commit_persists_changes_and_drops_removed_accounts() {
        let (_dir, mirror, remote) = pair();
        mirror.hydrate().unwrap();
        let local = FsBackend::new(mirror.root().to_path_buf());
        local.write(&Key::State, &state(&["a", "b"])).unwrap();
        local.write(&cred("a"), b"synthetic-a1").unwrap();
        local.write(&cred("b"), b"synthetic-b1").unwrap();
        local.write(&Key::Coordination, b"{}").unwrap();
        assert_eq!(mirror.commit().unwrap(), 3);
        assert_eq!(remote.read(&cred("a")).unwrap().unwrap(), b"synthetic-a1");
        // Nothing changed: nothing written.
        assert_eq!(mirror.commit().unwrap(), 0);
        local.write(&cred("a"), b"synthetic-a2").unwrap();
        assert_eq!(mirror.commit().unwrap(), 1);
        assert_eq!(remote.read(&cred("a")).unwrap().unwrap(), b"synthetic-a2");
        // Removing b from the state removes its remote credential.
        local.write(&Key::State, &state(&["a"])).unwrap();
        assert_eq!(mirror.commit().unwrap(), 1);
        assert_eq!(remote.read(&cred("b")).unwrap(), None);
        assert!(remote.read(&cred("a")).unwrap().is_some());
    }

    #[test]
    fn unreadable_state_never_deletes() {
        let (_dir, mirror, remote) = pair();
        remote.write(&cred("a"), b"synthetic").unwrap();
        mirror.hydrate().unwrap();
        let local = FsBackend::new(mirror.root().to_path_buf());
        std::fs::create_dir_all(mirror.root()).unwrap();
        std::fs::write(mirror.root().join("state.json"), b"{corrupt").unwrap();
        let _ = local;
        assert_eq!(mirror.commit().unwrap(), 0);
        assert!(remote.read(&cred("a")).unwrap().is_some());
    }

    #[test]
    fn hydrate_restores_missing_files_and_remote_state() {
        let (_dir, mirror, remote) = pair();
        remote.write(&Key::State, &state(&["a"])).unwrap();
        remote.write(&cred("a"), b"synthetic-remote").unwrap();
        let local = FsBackend::new(mirror.root().to_path_buf());
        local.write(&Key::State, &state(&[])).unwrap();
        mirror.hydrate().unwrap();
        assert_eq!(local.read(&Key::State).unwrap().unwrap(), state(&["a"]));
        assert_eq!(
            local.read(&cred("a")).unwrap().unwrap(),
            b"synthetic-remote"
        );
        assert_eq!(mirror.commit().unwrap(), 0);
    }

    #[test]
    fn hydrate_keeps_a_newer_local_file_and_commits_it() {
        let (_dir, mirror, remote) = pair();
        remote.write(&Key::State, &state(&["a"])).unwrap();
        remote.write(&cred("a"), b"synthetic-old").unwrap();
        let local = FsBackend::new(mirror.root().to_path_buf());
        local.write(&cred("a"), b"synthetic-new").unwrap();
        mirror.hydrate().unwrap();
        assert_eq!(local.read(&cred("a")).unwrap().unwrap(), b"synthetic-new");
        assert_eq!(mirror.commit().unwrap(), 1);
        assert_eq!(remote.read(&cred("a")).unwrap().unwrap(), b"synthetic-new");
    }
}
