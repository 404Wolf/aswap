//! Pluggable persistence for the account store.
//!
//! The store keeps its working copy on local disk: provider CLIs read
//! credential files directly, runtime views are linked to them, and run
//! locks and liveness records are per-machine. A [`StorageBackend`] is where
//! that data is *persisted*:
//!
//! * [`fs::FsBackend`] (the default) is the original private-file layout
//!   under `$XDG_DATA_HOME/aswap`, byte for byte, so existing stores need no
//!   change at all.
//! * [`postgres::PostgresBackend`] (`[storage] backend = "postgres"`) makes a
//!   Postgres database the durable copy: `state.json` is read from and
//!   written to it, every credential blob is AES-256-GCM encrypted at rest,
//!   the switch gate lives in a row, and the store and refresh locks are
//!   `pg_advisory_lock`s. Files written under the store lock are committed
//!   to the database before the lock is released (see [`mirror`]).
//!
//! The backend also enforces the single refresh owner invariant: a Postgres
//! store records which host owns OAuth refresh, and any other host is
//! refused (followers keep using access-only SSH sync).
use crate::provider::Provider;
use crate::{Error, Result};
use serde::Deserialize;
use std::{path::PathBuf, sync::Arc, time::Duration};

pub mod commands;
pub mod crypto;
pub mod fs;
pub mod migrations;
pub mod mirror;
pub mod postgres;
pub mod transfer;

/// Environment variable overriding `[storage] url` (and selecting Postgres).
pub const URL_ENV: &str = "ASWAP_STORAGE_URL";
/// Environment variable overriding `[storage] host` (the refresh owner id).
pub const HOST_ENV: &str = "ASWAP_STORAGE_HOST";

/// Which backend persists the store.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendKind {
    #[default]
    Fs,
    Postgres,
}
impl BackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fs => "fs",
            Self::Postgres => "postgres",
        }
    }
}

/// The `[storage]` section of `config.toml`.
#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StorageConfig {
    pub backend: Option<BackendKind>,
    /// A libpq connection string or `postgres://` URL. May carry a password,
    /// so it is never printed; prefer peer auth over a unix socket.
    pub url: Option<String>,
    /// Absolute path of the 256-bit encryption key (0600 or stricter).
    pub key_file: Option<PathBuf>,
    /// Name of this machine as the refresh owner (default: the hostname).
    pub host: Option<String>,
    /// Row namespace, so several independent stores can share a database
    /// (default `main`, and `agy` for a separate agy store).
    pub namespace: Option<String>,
}

/// A fully resolved backend selection (config plus environment plus CLI).
#[derive(Clone)]
pub struct Selection {
    pub kind: BackendKind,
    pub url: Option<String>,
    pub key_file: Option<PathBuf>,
    pub host: Option<String>,
    pub namespace: Option<String>,
}
impl Selection {
    /// The original file layout and nothing else.
    pub fn fs() -> Self {
        Self {
            kind: BackendKind::Fs,
            url: None,
            key_file: None,
            host: None,
            namespace: None,
        }
    }
    /// Apply `ASWAP_STORAGE_URL` (which implies Postgres) and
    /// `ASWAP_STORAGE_HOST` over the configured section.
    pub fn resolve(config: &StorageConfig) -> Result<Self> {
        let env_url = std::env::var(URL_ENV).ok().filter(|v| !v.is_empty());
        let url = env_url.clone().or_else(|| config.url.clone());
        let kind = match (config.backend, env_url.is_some()) {
            (_, true) => BackendKind::Postgres,
            (Some(kind), false) => kind,
            (None, false) if config.url.is_some() => BackendKind::Postgres,
            (None, false) => BackendKind::Fs,
        };
        if kind == BackendKind::Postgres && url.is_none() {
            return Err(Error(
                "[storage] backend = \"postgres\" requires url or ASWAP_STORAGE_URL",
            ));
        }
        if let Some(path) = &config.key_file
            && !path.is_absolute()
        {
            return Err(Error("[storage] key_file must be an absolute path"));
        }
        let host = std::env::var(HOST_ENV)
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| config.host.clone());
        if let Some(host) = &host {
            valid_name(
                host,
                "storage host must be 1–128 letters, digits, '.', '-' or '_'",
            )?;
        }
        if let Some(namespace) = &config.namespace {
            valid_name(
                namespace,
                "storage namespace must be 1–128 letters, digits, '.', '-' or '_'",
            )?;
        }
        Ok(Self {
            kind,
            url,
            key_file: config.key_file.clone(),
            host,
            namespace: config.namespace.clone(),
        })
    }
    /// The namespace for a store scope (`main` or `agy`) unless configured.
    pub fn namespace_for(&self, scope: &str) -> String {
        match &self.namespace {
            Some(ns) if scope == "main" => ns.clone(),
            Some(ns) => format!("{ns}-{scope}"),
            None => scope.to_owned(),
        }
    }
    /// This machine's refresh-owner name.
    pub fn host_name(&self) -> Result<String> {
        match &self.host {
            Some(host) => Ok(host.clone()),
            None => local_hostname(),
        }
    }
}

fn valid_name(value: &str, message: &'static str) -> Result<()> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err(Error(message));
    }
    Ok(())
}

/// The kernel hostname, validated like a configured host.
pub fn local_hostname() -> Result<String> {
    let mut buffer = [0u8; 256];
    // SAFETY: the buffer is valid for its full length; gethostname
    // NUL-terminates on success when the name fits.
    let rc = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
    if rc != 0 {
        return Err(Error("cannot determine this machine's hostname"));
    }
    let end = buffer.iter().position(|&b| b == 0).unwrap_or(buffer.len());
    let name = std::str::from_utf8(&buffer[..end])
        .map_err(|_| Error("cannot determine this machine's hostname"))?
        .to_owned();
    valid_name(
        &name,
        "hostname is not a valid storage host; set [storage] host",
    )?;
    Ok(name)
}

/// Per-provider credential files inside a profile directory. Only these
/// names are ever persisted as credentials; everything else in a profile
/// (settings, histories, links) stays local.
pub fn credential_files(provider: Provider) -> &'static [&'static str] {
    match provider {
        Provider::Claude => &[".credentials.json", ".claude.json"],
        Provider::Codex => &["auth.json"],
        Provider::Agy => &[crate::agy::AUTH_FILE],
    }
}

/// File name for the user's MCP OAuth record (`mcp/<provider>.json`).
pub const MCP_FILE: &str = "mcp-auth.json";
/// File name of a profile's usage cache.
pub const USAGE_FILE: &str = "usage-cache.json";

/// One persisted record. Credentials (and the MCP OAuth record) are
/// secrets: a remote backend must encrypt them. Everything else is private
/// but not credential-bearing.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Key {
    /// `state.json`: accounts, active selection, auto policy.
    State,
    /// `coordination.json`: refresh owner / follower role and sync schedule.
    Coordination,
    /// `switch-gate.json`: the machine-wide switch queue.
    SwitchGate,
    /// `profiles/<provider>/<label>/usage-cache.json`.
    Usage { provider: Provider, label: String },
    /// `profiles/<provider>/<label>/<file>` for a [`credential_files`] name.
    Credential {
        provider: Provider,
        label: String,
        file: &'static str,
    },
    /// `mcp/<provider>.json`.
    McpAuth { provider: Provider },
}
impl Key {
    /// Whether the record holds secrets (encrypted at rest remotely).
    pub fn is_secret(&self) -> bool {
        matches!(self, Self::Credential { .. } | Self::McpAuth { .. })
    }
    /// A short stable name for reports; never includes contents.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::State => "state",
            Self::Coordination => "coordination",
            Self::SwitchGate => "switch_gate",
            Self::Usage { .. } => "usage",
            Self::Credential { .. } => "credential",
            Self::McpAuth { .. } => "mcp_auth",
        }
    }
    /// `(provider, label, file)` columns; empty strings where not applicable.
    pub fn columns(&self) -> (&'static str, &str, &'static str) {
        match self {
            Self::State | Self::Coordination | Self::SwitchGate => ("", "", ""),
            Self::Usage { provider, label } => (provider.as_str(), label, USAGE_FILE),
            Self::Credential {
                provider,
                label,
                file,
            } => (provider.as_str(), label, file),
            Self::McpAuth { provider } => (provider.as_str(), "", MCP_FILE),
        }
    }
    /// Rebuild a key from its stored columns, refusing anything this
    /// release would not have written.
    pub fn from_columns(kind: &str, provider: &str, label: &str, file: &str) -> Result<Self> {
        let provider_of =
            || Provider::from_name(provider).ok_or(Error("storage holds an unknown provider"));
        let label_of = || -> Result<String> {
            crate::store::label(label)?;
            Ok(label.to_owned())
        };
        Ok(match kind {
            "state" => Self::State,
            "coordination" => Self::Coordination,
            "switch_gate" => Self::SwitchGate,
            "usage" => Self::Usage {
                provider: provider_of()?,
                label: label_of()?,
            },
            "credential" => {
                let provider = provider_of()?;
                let file = credential_files(provider)
                    .iter()
                    .find(|name| **name == file)
                    .copied()
                    .ok_or(Error("storage holds an unknown credential file"))?;
                Self::Credential {
                    provider,
                    label: label_of()?,
                    file,
                }
            }
            "mcp_auth" => Self::McpAuth {
                provider: provider_of()?,
            },
            _ => return Err(Error("storage holds an unknown record kind")),
        })
    }
    /// `kind/provider/label/file` for human and JSON reports.
    pub fn display(&self) -> String {
        let (provider, label, file) = self.columns();
        [self.kind(), provider, label, file]
            .iter()
            .filter(|part| !part.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join("/")
    }
}

/// An exclusive lock held in a backend; dropping it releases the lock.
pub struct BackendLock(#[allow(dead_code)] Box<dyn Send>);
impl BackendLock {
    pub fn new(inner: impl Send + 'static) -> Self {
        Self(Box::new(inner))
    }
}

/// Who owns OAuth refresh for a namespace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnerRecord {
    pub host: String,
    pub claimed_at: u64,
    pub heartbeat_at: u64,
}

/// A change applied by [`StorageBackend::apply`].
pub enum Change<'a> {
    Put(&'a Key, &'a [u8]),
    Remove(&'a Key),
}

/// A read-modify-write callback: given the current bytes, return the new
/// bytes to store (`None` keeps the record unchanged).
pub type Updater<'a> = dyn FnMut(Option<Vec<u8>>) -> Result<Option<Vec<u8>>> + 'a;

/// Persistence for one store namespace. Implementations must be safe to
/// share between threads; every method is synchronous and bounded.
pub trait StorageBackend: Send + Sync {
    fn kind(&self) -> BackendKind;
    /// A redacted description of where data lives (never a password).
    fn describe(&self) -> String;
    /// The record's bytes (decrypted for secrets), or `None` if absent.
    fn read(&self, key: &Key) -> Result<Option<Vec<u8>>>;
    /// Replace one record durably.
    fn write(&self, key: &Key, bytes: &[u8]) -> Result<()> {
        self.apply(&[Change::Put(key, bytes)])
    }
    /// Delete one record; absent records are fine.
    fn remove(&self, key: &Key) -> Result<()> {
        self.apply(&[Change::Remove(key)])
    }
    /// Apply several changes, atomically where the backend can.
    fn apply(&self, changes: &[Change<'_>]) -> Result<()>;
    /// Every record present, in a stable order.
    fn keys(&self) -> Result<Vec<Key>>;
    /// Exclusive read-modify-write of one record, waiting at most `wait`
    /// for other updaters. Fails with [`UPDATE_BUSY`] when they outlast it.
    fn update(&self, key: &Key, wait: Duration, change: &mut Updater<'_>) -> Result<()>;
    /// Take the named exclusive lock, waiting at most `wait`; `None` when
    /// another holder kept it that long.
    fn lock(&self, name: &str, wait: Duration) -> Result<Option<BackendLock>>;
    /// Record this host as the namespace's only refresh owner, or fail if
    /// another host already is.
    fn claim_refresh_owner(&self, host: &str) -> Result<()>;
    /// The current refresh owner, if one is recorded.
    fn refresh_owner(&self) -> Result<Option<OwnerRecord>>;
    /// Schema version, for status reports (`None` for the file layout).
    fn schema_version(&self) -> Result<Option<i32>> {
        Ok(None)
    }
    /// The encryption key fingerprint, for status reports.
    fn key_id(&self) -> Option<String> {
        None
    }
    /// Record counts per kind, for status reports.
    fn counts(&self) -> Result<Vec<(String, i64)>> {
        let mut counts: std::collections::BTreeMap<String, i64> = Default::default();
        for key in self.keys()? {
            *counts.entry(key.kind().to_owned()).or_default() += 1;
        }
        Ok(counts.into_iter().collect())
    }
}

/// Error text for an update whose lock stayed busy.
pub const UPDATE_BUSY: &str = "cannot update storage record: lock busy";
/// Error text for a remote backend that was never migrated into.
pub const NOT_MIGRATED: &str =
    "postgres storage holds no state for this store yet; run `aswap storage migrate --to postgres`";
/// Error text when another host owns refresh.
pub const OWNER_CONFLICT: &str = "another host is the recorded refresh owner of this postgres store; this host must stay a follower";

/// Open the backend for a store `root` and scope (`main` or `agy`).
/// Postgres backends are cached per process, so every `Store` handle for
/// the same database and namespace shares one connection pool and mirror.
pub fn open(
    selection: &Selection,
    root: &std::path::Path,
    scope: &str,
    key_file: Option<&std::path::Path>,
) -> Result<Arc<dyn StorageBackend>> {
    match selection.kind {
        BackendKind::Fs => Ok(Arc::new(fs::FsBackend::new(root.to_path_buf()))),
        BackendKind::Postgres => {
            let url = selection
                .url
                .as_deref()
                .ok_or(Error("postgres storage requires a url"))?;
            let key = crypto::resolve_key(key_file, selection.key_file.as_deref())?;
            let namespace = selection.namespace_for(scope);
            let backend: Arc<dyn StorageBackend> =
                postgres::PostgresBackend::shared(url, &namespace, key)?;
            Ok(backend)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_parsing_and_resolution() {
        let parse = |text: &str| toml::from_str::<StorageConfig>(text);
        let fs = parse("").unwrap();
        // Environment may not carry a storage URL during tests.
        if std::env::var_os(URL_ENV).is_none() {
            assert_eq!(Selection::resolve(&fs).unwrap().kind, BackendKind::Fs);
            let implied = parse("url = \"host=/run/postgresql dbname=aswap\"").unwrap();
            assert_eq!(
                Selection::resolve(&implied).unwrap().kind,
                BackendKind::Postgres
            );
            let missing = parse("backend = \"postgres\"").unwrap();
            assert!(Selection::resolve(&missing).is_err());
            let explicit_fs = parse("backend = \"fs\"\nurl = \"host=/run/postgresql\"").unwrap();
            assert_eq!(
                Selection::resolve(&explicit_fs).unwrap().kind,
                BackendKind::Fs
            );
        }
        assert!(parse("backend = \"mysql\"").is_err());
        assert!(parse("unknown = 1").is_err());
        let relative = parse("key_file = \"key\"").unwrap();
        assert!(Selection::resolve(&relative).is_err());
        let bad_ns = parse("namespace = \"a b\"").unwrap();
        assert!(Selection::resolve(&bad_ns).is_err());
    }

    #[test]
    fn namespaces_per_scope() {
        let mut selection = Selection::fs();
        assert_eq!(selection.namespace_for("main"), "main");
        assert_eq!(selection.namespace_for("agy"), "agy");
        selection.namespace = Some("vm".into());
        assert_eq!(selection.namespace_for("main"), "vm");
        assert_eq!(selection.namespace_for("agy"), "vm-agy");
    }

    #[test]
    fn keys_round_trip_through_columns() {
        let keys = [
            Key::State,
            Key::Coordination,
            Key::SwitchGate,
            Key::Usage {
                provider: Provider::Codex,
                label: "home".into(),
            },
            Key::Credential {
                provider: Provider::Claude,
                label: "work".into(),
                file: ".claude.json",
            },
            Key::Credential {
                provider: Provider::Agy,
                label: "g".into(),
                file: crate::agy::AUTH_FILE,
            },
            Key::McpAuth {
                provider: Provider::Claude,
            },
        ];
        for key in keys {
            let (provider, label, file) = key.columns();
            assert_eq!(
                Key::from_columns(key.kind(), provider, label, file).unwrap(),
                key
            );
        }
        assert!(Key::from_columns("credential", "claude", "work", "settings.json").is_err());
        assert!(Key::from_columns("credential", "claude", "../x", ".claude.json").is_err());
        assert!(Key::from_columns("usage", "nope", "x", USAGE_FILE).is_err());
        assert!(Key::from_columns("blob", "", "", "").is_err());
        assert!(
            Key::Credential {
                provider: Provider::Codex,
                label: "x".into(),
                file: "auth.json"
            }
            .is_secret()
        );
        assert!(!Key::State.is_secret());
    }

    #[test]
    fn hostname_is_valid() {
        // Container hostnames are plain names; this only checks it parses.
        let _ = local_hostname();
    }
}
