//! A temporary user home with its own XDG directories.

use std::ffi::OsString;
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

/// A temporary home: `home/`, `data/`, `config/`, `cache/`, `state/` and
/// `runtime/` under one private (0700) directory, removed on drop.
///
/// [`TempHome::command`] starts a program with a cleared environment that
/// points only at these directories, so nothing reads the real home.
#[derive(Debug)]
pub struct TempHome {
    root: tempfile::TempDir,
}

const DIRS: [&str; 6] = ["home", "data", "config", "cache", "state", "runtime"];

impl TempHome {
    /// Create the directory tree.
    pub fn new() -> io::Result<Self> {
        let root = tempfile::Builder::new().prefix("aswap-home-").tempdir()?;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))?;
        for name in DIRS {
            private_dir(&root.path().join(name))?;
        }
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        self.root.path()
    }
    pub fn home(&self) -> PathBuf {
        self.root().join("home")
    }
    pub fn data(&self) -> PathBuf {
        self.root().join("data")
    }
    pub fn config(&self) -> PathBuf {
        self.root().join("config")
    }
    pub fn cache(&self) -> PathBuf {
        self.root().join("cache")
    }
    pub fn state(&self) -> PathBuf {
        self.root().join("state")
    }
    pub fn runtime(&self) -> PathBuf {
        self.root().join("runtime")
    }

    /// Create (if needed) and return a private directory under the root,
    /// e.g. a kind's config directory for a test.
    pub fn dir(&self, relative: impl AsRef<Path>) -> io::Result<PathBuf> {
        let path = self.root().join(relative);
        private_dir(&path)?;
        Ok(path)
    }

    /// The variables that point a process at this home.
    pub fn envs(&self) -> Vec<(OsString, OsString)> {
        [
            ("HOME", self.home()),
            ("XDG_DATA_HOME", self.data()),
            ("XDG_CONFIG_HOME", self.config()),
            ("XDG_CACHE_HOME", self.cache()),
            ("XDG_STATE_HOME", self.state()),
            ("XDG_RUNTIME_DIR", self.runtime()),
        ]
        .into_iter()
        .map(|(name, path)| (OsString::from(name), path.into_os_string()))
        .collect()
    }

    /// A command with a cleared environment: `PATH` from this process,
    /// `TERM=xterm-256color`, `LANG=C.UTF-8`, and [`TempHome::envs`]. The
    /// working directory is the temporary home.
    pub fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = Command::new(program);
        command.env_clear();
        if let Some(path) = std::env::var_os("PATH") {
            command.env("PATH", path);
        }
        command
            .env("TERM", "xterm-256color")
            .env("LANG", "C.UTF-8")
            .envs(self.envs())
            .current_dir(self.home());
        command
    }
}

pub(crate) fn private_dir(path: &Path) -> io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}
