//! A temporary on-disk store directory.
//!
//! The `TokenStore` trait arrives in P6a; this is the generic fixture part:
//! a private directory with helpers that write files the way a store must
//! (0600 files, 0700 directories) and a check that nothing is wider.

use crate::home::private_dir;
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// A private temporary directory for store files, removed on drop.
#[derive(Debug)]
pub struct TempStore {
    root: tempfile::TempDir,
}

impl TempStore {
    pub fn new() -> io::Result<Self> {
        let root = tempfile::Builder::new().prefix("aswap-store-").tempdir()?;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))?;
        Ok(Self { root })
    }

    pub fn path(&self) -> &Path {
        self.root.path()
    }

    /// Absolute path of `relative` inside the store.
    pub fn join(&self, relative: impl AsRef<Path>) -> PathBuf {
        self.path().join(relative)
    }

    /// Write a file (0600), creating private parent directories.
    pub fn write(&self, relative: impl AsRef<Path>, bytes: &[u8]) -> io::Result<PathBuf> {
        let path = self.join(relative);
        if let Some(parent) = path.parent() {
            private_dir(parent)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)?;
        file.write_all(bytes)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        Ok(path)
    }

    /// Write `value` as pretty JSON.
    pub fn write_json(
        &self,
        relative: impl AsRef<Path>,
        value: &serde_json::Value,
    ) -> io::Result<PathBuf> {
        let text = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
        self.write(relative, &text)
    }

    pub fn read(&self, relative: impl AsRef<Path>) -> io::Result<Vec<u8>> {
        std::fs::read(self.join(relative))
    }

    /// Every directory and file in the store whose mode grants anything to
    /// group or others (directories must be 0700, files 0600 or stricter).
    pub fn too_open(&self) -> io::Result<Vec<PathBuf>> {
        let mut found = Vec::new();
        let mut pending = vec![self.path().to_path_buf()];
        while let Some(dir) = pending.pop() {
            if mode(&dir)? & 0o077 != 0 {
                found.push(dir.clone());
            }
            for entry in std::fs::read_dir(&dir)? {
                let path = entry?.path();
                let meta = std::fs::symlink_metadata(&path)?;
                if meta.is_dir() {
                    pending.push(path);
                } else if meta.permissions().mode() & 0o077 != 0 {
                    found.push(path);
                }
            }
        }
        found.sort();
        Ok(found)
    }
}

fn mode(path: &Path) -> io::Result<u32> {
    Ok(std::fs::symlink_metadata(path)?.permissions().mode())
}
