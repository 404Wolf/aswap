//! The original private-file layout under the store root, unchanged:
//! every record is the same 0600 file at the same path that earlier
//! releases read and write, so selecting this backend (the default) is a
//! no-op for existing stores.
use super::{
    BackendKind, BackendLock, Change, Key, OwnerRecord, StorageBackend, UPDATE_BUSY, Updater,
    credential_files,
};
use crate::provider::Provider;
use crate::store;
use crate::{Error, Result, Safe};
use fs2::FileExt;
use std::{
    fs::{self, OpenOptions},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub struct FsBackend {
    root: PathBuf,
}

impl FsBackend {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The file holding `key` under this root.
    pub fn path(&self, key: &Key) -> PathBuf {
        match key {
            Key::State => self.root.join("state.json"),
            Key::Coordination => self.root.join("coordination.json"),
            Key::SwitchGate => self.root.join("switch-gate.json"),
            Key::Usage { provider, label } => {
                self.profile(*provider, label).join(super::USAGE_FILE)
            }
            Key::Credential {
                provider,
                label,
                file,
            } => self.profile(*provider, label).join(file),
            Key::McpAuth { provider } => self
                .root
                .join("mcp")
                .join(format!("{}.json", provider.as_str())),
        }
    }

    fn profile(&self, provider: Provider, label: &str) -> PathBuf {
        self.root
            .join("profiles")
            .join(provider.as_str())
            .join(label)
    }

    fn open_lock(&self, path: &Path) -> Result<fs::File> {
        store::no_links(path)?;
        if let Some(parent) = path.parent() {
            store::private_dir(parent)?;
        }
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .safe("cannot open storage lock")
    }

    fn try_lock_for(file: &fs::File, wait: Duration) -> Result<bool> {
        let deadline = Instant::now() + wait;
        let contended = fs2::lock_contended_error().raw_os_error();
        loop {
            match file.try_lock_exclusive() {
                Ok(()) => return Ok(true),
                Err(err) if err.raw_os_error() == contended => {
                    if Instant::now() >= deadline {
                        return Ok(false);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return Err(Error("cannot lock storage")),
            }
        }
    }

    fn lock_path(&self, name: &str) -> PathBuf {
        let safe: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || "._-".contains(c) {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.root.join(format!("{safe}.storage.lock"))
    }
}

/// Read a private file, `None` when it does not exist.
pub(crate) fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(Error("cannot inspect private file")),
        Ok(_) => store::read_private(path).map(Some),
    }
}

fn dirs(path: &Path) -> Result<Vec<String>> {
    let entries = match fs::read_dir(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(Error("cannot list private directory")),
        Ok(entries) => entries,
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.safe("cannot list private directory")?;
        let kind = entry.file_type().safe("cannot list private directory")?;
        if !kind.is_dir() {
            continue;
        }
        if let Ok(name) = entry.file_name().into_string()
            && store::label(&name).is_ok()
        {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(Error("cannot inspect private file")),
    }
}

impl StorageBackend for FsBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Fs
    }

    fn describe(&self) -> String {
        format!("files under {}", self.root.display())
    }

    fn read(&self, key: &Key) -> Result<Option<Vec<u8>>> {
        read_optional(&self.path(key))
    }

    fn apply(&self, changes: &[Change<'_>]) -> Result<()> {
        for change in changes {
            match change {
                Change::Put(key, bytes) => store::atomic(&self.path(key), bytes)?,
                Change::Remove(key) => {
                    let path = self.path(key);
                    store::no_links(&path)?;
                    match fs::remove_file(&path) {
                        Ok(()) => {}
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(_) => return Err(Error("cannot remove private file")),
                    }
                }
            }
        }
        Ok(())
    }

    fn keys(&self) -> Result<Vec<Key>> {
        let mut keys = Vec::new();
        for key in [Key::State, Key::Coordination, Key::SwitchGate] {
            if exists(&self.path(&key))? {
                keys.push(key);
            }
        }
        for provider in [Provider::Claude, Provider::Codex, Provider::Agy] {
            for label in dirs(&self.root.join("profiles").join(provider.as_str()))? {
                for file in credential_files(provider) {
                    let key = Key::Credential {
                        provider,
                        label: label.clone(),
                        file,
                    };
                    if exists(&self.path(&key))? {
                        keys.push(key);
                    }
                }
                let usage = Key::Usage {
                    provider,
                    label: label.clone(),
                };
                if exists(&self.path(&usage))? {
                    keys.push(usage);
                }
            }
            let mcp = Key::McpAuth { provider };
            if exists(&self.path(&mcp))? {
                keys.push(mcp);
            }
        }
        keys.sort();
        Ok(keys)
    }

    fn update(&self, key: &Key, wait: Duration, change: &mut Updater<'_>) -> Result<()> {
        let lock_path = match key {
            Key::SwitchGate => self.root.join("switch-gate.lock"),
            _ => self.root.join("storage-update.lock"),
        };
        let file = self.open_lock(&lock_path)?;
        if !Self::try_lock_for(&file, wait)? {
            return Err(Error(UPDATE_BUSY));
        }
        let current = self.read(key)?;
        if let Some(next) = change(current)? {
            self.write(key, &next)?;
        }
        drop(file);
        Ok(())
    }

    fn lock(&self, name: &str, wait: Duration) -> Result<Option<BackendLock>> {
        let file = self.open_lock(&self.lock_path(name))?;
        Ok(Self::try_lock_for(&file, wait)?.then(|| BackendLock::new(file)))
    }

    /// A file store lives on one machine; ownership is `coordination.json`.
    fn claim_refresh_owner(&self, _host: &str) -> Result<()> {
        Ok(())
    }

    fn refresh_owner(&self) -> Result<Option<OwnerRecord>> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn backend() -> (tempfile::TempDir, FsBackend) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        (dir, FsBackend::new(root))
    }

    #[test]
    fn records_map_to_the_original_layout() {
        let (_dir, fs) = backend();
        let root = fs.root().to_path_buf();
        assert_eq!(fs.path(&Key::State), root.join("state.json"));
        assert_eq!(fs.path(&Key::Coordination), root.join("coordination.json"));
        assert_eq!(fs.path(&Key::SwitchGate), root.join("switch-gate.json"));
        assert_eq!(
            fs.path(&Key::Credential {
                provider: Provider::Claude,
                label: "work".into(),
                file: ".credentials.json"
            }),
            root.join("profiles/claude/work/.credentials.json")
        );
        assert_eq!(
            fs.path(&Key::Usage {
                provider: Provider::Codex,
                label: "home".into()
            }),
            root.join("profiles/codex/home/usage-cache.json")
        );
        assert_eq!(
            fs.path(&Key::McpAuth {
                provider: Provider::Claude
            }),
            root.join("mcp/claude.json")
        );
    }

    #[test]
    fn write_read_list_remove() {
        let (_dir, fs) = backend();
        assert_eq!(fs.read(&Key::State).unwrap(), None);
        assert!(fs.keys().unwrap().is_empty());
        let cred = Key::Credential {
            provider: Provider::Codex,
            label: "home".into(),
            file: "auth.json",
        };
        let agy = Key::Credential {
            provider: Provider::Agy,
            label: "g".into(),
            file: crate::agy::AUTH_FILE,
        };
        fs.write(&Key::State, b"{}").unwrap();
        fs.write(&cred, b"{\"tokens\":{}}").unwrap();
        fs.write(&agy, b"synthetic-agy").unwrap();
        let mode = std::fs::metadata(fs.path(&cred))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        // Unrelated profile files and invalid directory names are ignored.
        std::fs::write(fs.root().join("profiles/codex/home/config.toml"), "x").unwrap();
        std::fs::create_dir_all(fs.root().join("profiles/codex/.tmp-rename")).unwrap();
        assert_eq!(fs.keys().unwrap(), {
            let mut keys = vec![Key::State, cred.clone(), agy.clone()];
            keys.sort();
            keys
        });
        assert_eq!(fs.read(&cred).unwrap().unwrap(), b"{\"tokens\":{}}");
        fs.remove(&cred).unwrap();
        fs.remove(&cred).unwrap();
        assert_eq!(fs.read(&cred).unwrap(), None);
    }

    #[test]
    fn symlinked_records_are_refused() {
        let (dir, fs) = backend();
        fs.write(&Key::State, b"{}").unwrap();
        let elsewhere = dir.path().join("elsewhere.json");
        std::fs::write(&elsewhere, b"{}").unwrap();
        std::os::unix::fs::symlink(&elsewhere, fs.path(&Key::Coordination)).unwrap();
        assert!(fs.read(&Key::Coordination).is_err());
        assert!(fs.write(&Key::Coordination, b"{}").is_err());
    }

    #[test]
    fn update_is_exclusive_and_bounded() {
        let (_dir, fs) = backend();
        fs.update(&Key::SwitchGate, Duration::from_millis(100), &mut |old| {
            assert!(old.is_none());
            Ok(Some(b"1".to_vec()))
        })
        .unwrap();
        fs.update(&Key::SwitchGate, Duration::from_millis(100), &mut |old| {
            assert_eq!(old.as_deref(), Some(&b"1"[..]));
            Ok(None)
        })
        .unwrap();
        assert_eq!(fs.read(&Key::SwitchGate).unwrap().unwrap(), b"1");
        // Another holder of the gate lock makes a short update give up.
        let held = fs.open_lock(&fs.root().join("switch-gate.lock")).unwrap();
        held.lock_exclusive().unwrap();
        let err = fs
            .update(&Key::SwitchGate, Duration::from_millis(20), &mut |_| {
                Ok(Some(b"2".to_vec()))
            })
            .unwrap_err();
        assert_eq!(err.0, UPDATE_BUSY);
    }

    #[test]
    fn named_locks_exclude_each_other() {
        let (_dir, fs) = backend();
        let first = fs.lock("store", Duration::ZERO).unwrap();
        assert!(first.is_some());
        assert!(
            fs.lock("store", Duration::from_millis(20))
                .unwrap()
                .is_none()
        );
        assert!(
            fs.lock("refresh:claude:x", Duration::ZERO)
                .unwrap()
                .is_some()
        );
        drop(first);
        assert!(fs.lock("store", Duration::ZERO).unwrap().is_some());
    }
}
