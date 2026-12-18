//! Postgres persistence with encryption at rest for credentials.
//!
//! Synchronous `postgres` (rust-postgres) keeps this in step with the rest
//! of aswap: no async runtime is exposed, every call is bounded by connect,
//! statement and lock timeouts, and connections are pooled per process.
//!
//! Transport: aswap does not speak TLS to Postgres, so a connection is only
//! accepted over a unix socket, to loopback, or to a Tailscale address
//! (100.64.0.0/10, fd7a:115c:a1e0::/48 or a `*.ts.net` name), where the
//! tailnet's WireGuard tunnel provides confidentiality. Anything else is
//! refused before connecting.
//!
//! Locks are session-level `pg_advisory_lock`s on a dedicated pooled
//! connection: a crashed holder's connection closes and Postgres releases
//! its locks, exactly like `flock` on process exit.
use super::{
    BackendKind, BackendLock, Change, Key, OWNER_CONFLICT, OwnerRecord, StorageBackend,
    UPDATE_BUSY, Updater,
    crypto::{self, Sealed, StorageKey},
    migrations,
};
use crate::{Error, Result};
use postgres::{Client, GenericClient, NoTls, config::Host, error::SqlState};
use std::{
    net::IpAddr,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Bound on any single statement; a hung server fails the operation (which
/// the store's retry treats as transient) instead of hanging a supervisor.
const STATEMENT_TIMEOUT_MS: u64 = 15_000;
/// Idle connections kept per backend.
const POOL_SIZE: usize = 4;

const UNREACHABLE: &str = "cannot reach postgres storage";
const INTEGRITY: &str = "postgres storage record failed its integrity check; refusing it";

type Pool = Arc<Mutex<Vec<Client>>>;

pub struct PostgresBackend {
    config: postgres::Config,
    namespace: String,
    key: StorageKey,
    pool: Pool,
    schema: OnceLock<i32>,
    describe: String,
}

impl PostgresBackend {
    /// A new backend with its own pool. Validates the connection string and
    /// its transport, but does not connect yet.
    pub fn new(url: &str, namespace: &str, key: StorageKey) -> Result<Self> {
        let mut config: postgres::Config = url
            .parse()
            .map_err(|_| Error("invalid postgres storage connection string"))?;
        check_transport(&config)?;
        if config.get_connect_timeout().is_none() {
            config.connect_timeout(CONNECT_TIMEOUT);
        }
        config.keepalives(true);
        config.keepalives_idle(Duration::from_secs(30));
        if config.get_application_name().is_none() {
            config.application_name("aswap");
        }
        let describe = describe(&config, namespace);
        Ok(Self {
            config,
            namespace: namespace.to_owned(),
            key,
            pool: Arc::new(Mutex::new(Vec::new())),
            schema: OnceLock::new(),
            describe,
        })
    }

    /// The process-wide backend for this database, namespace and key, so
    /// every store handle shares one pool.
    pub fn shared(url: &str, namespace: &str, key: StorageKey) -> Result<Arc<Self>> {
        type Cache = Mutex<Vec<((String, String, String), Arc<PostgresBackend>)>>;
        static CACHE: OnceLock<Cache> = OnceLock::new();
        let id = (url.to_owned(), namespace.to_owned(), key.id().to_owned());
        let cache = CACHE.get_or_init(Default::default);
        let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, backend)) = cache.iter().find(|(k, _)| *k == id) {
            return Ok(backend.clone());
        }
        let backend = Arc::new(Self::new(url, namespace, key)?);
        cache.push((id, backend.clone()));
        Ok(backend)
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    fn connect(&self) -> Result<Client> {
        let mut client = self.config.connect(NoTls).map_err(|_| Error(UNREACHABLE))?;
        client
            .batch_execute(&format!(
                "SET statement_timeout = {STATEMENT_TIMEOUT_MS}; \
                 SET idle_in_transaction_session_timeout = 60000"
            ))
            .map_err(|_| Error(UNREACHABLE))?;
        if self.schema.get().is_none() {
            let version = migrations::migrate(&mut client)?;
            let _ = self.schema.set(version);
        }
        Ok(client)
    }

    fn take(&self) -> Result<Client> {
        loop {
            let idle = self.pool.lock().unwrap_or_else(|e| e.into_inner()).pop();
            match idle {
                Some(client) if client.is_closed() => continue,
                Some(client) => return Ok(client),
                None => return self.connect(),
            }
        }
    }

    /// Run `f` on a pooled connection, returning it to the pool afterwards
    /// unless the session broke.
    fn with<T>(&self, f: impl FnOnce(&mut Client) -> Result<T>) -> Result<T> {
        let mut client = self.take()?;
        let result = f(&mut client);
        give_back(&self.pool, client);
        result
    }

    fn lock_key(&self, name: &str) -> i64 {
        lock_key(&self.namespace, name)
    }

    fn read_in(&self, client: &mut impl GenericClient, key: &Key) -> Result<Option<Vec<u8>>> {
        let (provider, label, file) = key.columns();
        if key.is_secret() {
            let row = client
                .query_opt(
                    "SELECT key_id, nonce, ciphertext FROM aswap_credentials \
                     WHERE namespace = $1 AND kind = $2 AND provider = $3 AND label = $4 AND file = $5",
                    &[&self.namespace, &key.kind(), &provider, &label, &file],
                )
                .map_err(|_| Error(UNREACHABLE))?;
            let Some(row) = row else { return Ok(None) };
            let key_id: String = row.try_get(0).map_err(|_| Error(INTEGRITY))?;
            let nonce: Vec<u8> = row.try_get(1).map_err(|_| Error(INTEGRITY))?;
            let ciphertext: Vec<u8> = row.try_get(2).map_err(|_| Error(INTEGRITY))?;
            let sealed = Sealed {
                key_id,
                nonce: nonce.try_into().map_err(|_| Error(INTEGRITY))?,
                ciphertext,
            };
            let aad = crypto::aad(&self.namespace, provider, label, file);
            return self.key.open(&aad, &sealed).map(Some);
        }
        let row = client
            .query_opt(
                "SELECT body, sha256 FROM aswap_documents \
                 WHERE namespace = $1 AND kind = $2 AND provider = $3 AND label = $4",
                &[&self.namespace, &key.kind(), &provider, &label],
            )
            .map_err(|_| Error(UNREACHABLE))?;
        let Some(row) = row else { return Ok(None) };
        let body: Vec<u8> = row.try_get(0).map_err(|_| Error(INTEGRITY))?;
        let digest: Vec<u8> = row.try_get(1).map_err(|_| Error(INTEGRITY))?;
        if digest != crypto::sha256(&body) {
            return Err(Error(INTEGRITY));
        }
        Ok(Some(body))
    }

    fn put_in(&self, client: &mut impl GenericClient, key: &Key, bytes: &[u8]) -> Result<()> {
        let (provider, label, file) = key.columns();
        if key.is_secret() {
            let aad = crypto::aad(&self.namespace, provider, label, file);
            let sealed = self.key.seal(&aad, bytes)?;
            client
                .execute(
                    "INSERT INTO aswap_credentials \
                       (namespace, kind, provider, label, file, key_id, nonce, ciphertext) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
                     ON CONFLICT (namespace, kind, provider, label, file) DO UPDATE SET \
                       key_id = EXCLUDED.key_id, nonce = EXCLUDED.nonce, \
                       ciphertext = EXCLUDED.ciphertext, updated_at = now()",
                    &[
                        &self.namespace,
                        &key.kind(),
                        &provider,
                        &label,
                        &file,
                        &sealed.key_id,
                        &sealed.nonce.as_slice(),
                        &sealed.ciphertext,
                    ],
                )
                .map_err(|_| Error(UNREACHABLE))?;
            return Ok(());
        }
        let digest = crypto::sha256(bytes);
        client
            .execute(
                "INSERT INTO aswap_documents (namespace, kind, provider, label, body, sha256) \
                 VALUES ($1, $2, $3, $4, $5, $6) \
                 ON CONFLICT (namespace, kind, provider, label) DO UPDATE SET \
                   body = EXCLUDED.body, sha256 = EXCLUDED.sha256, updated_at = now()",
                &[
                    &self.namespace,
                    &key.kind(),
                    &provider,
                    &label,
                    &bytes,
                    &digest.as_slice(),
                ],
            )
            .map_err(|_| Error(UNREACHABLE))?;
        Ok(())
    }

    fn remove_in(&self, client: &mut impl GenericClient, key: &Key) -> Result<()> {
        let (provider, label, file) = key.columns();
        let result = if key.is_secret() {
            client.execute(
                "DELETE FROM aswap_credentials \
                 WHERE namespace = $1 AND kind = $2 AND provider = $3 AND label = $4 AND file = $5",
                &[&self.namespace, &key.kind(), &provider, &label, &file],
            )
        } else {
            client.execute(
                "DELETE FROM aswap_documents \
                 WHERE namespace = $1 AND kind = $2 AND provider = $3 AND label = $4",
                &[&self.namespace, &key.kind(), &provider, &label],
            )
        };
        result.map(drop).map_err(|_| Error(UNREACHABLE))
    }

    /// Forget the recorded refresh owner if it is `host` (an explicit,
    /// operator-initiated handover; never done automatically).
    pub fn release_refresh_owner(&self, host: &str) -> Result<bool> {
        self.with(|client| {
            client
                .execute(
                    "DELETE FROM aswap_refresh_owner WHERE namespace = $1 AND host = $2",
                    &[&self.namespace, &host],
                )
                .map(|n| n > 0)
                .map_err(|_| Error(UNREACHABLE))
        })
    }
}

fn give_back(pool: &Pool, client: Client) {
    if client.is_closed() {
        return;
    }
    let mut pool = pool.lock().unwrap_or_else(|e| e.into_inner());
    if pool.len() < POOL_SIZE {
        pool.push(client);
    }
}

/// A 64-bit advisory lock key for `name` within `namespace`.
pub fn lock_key(namespace: &str, name: &str) -> i64 {
    let digest = crypto::sha256(format!("aswap-lock-v1\0{namespace}\0{name}").as_bytes());
    i64::from_be_bytes(digest[..8].try_into().expect("8 bytes"))
}

/// Refuse any TCP destination outside loopback and the tailnet: the
/// connection is unencrypted at the Postgres layer.
fn check_transport(config: &postgres::Config) -> Result<()> {
    const REFUSED: &str =
        "postgres storage connects only over a unix socket, loopback or Tailscale (no TLS is used)";
    for host in config.get_hosts() {
        match host {
            Host::Unix(_) => {}
            Host::Tcp(name) => {
                let name = name.trim_end_matches('.').to_ascii_lowercase();
                let allowed = name == "localhost"
                    || name.ends_with(".ts.net")
                    || name.parse::<IpAddr>().is_ok_and(private_transport);
                if !allowed {
                    return Err(Error(REFUSED));
                }
            }
        }
    }
    if !config
        .get_hostaddrs()
        .iter()
        .copied()
        .all(private_transport)
    {
        return Err(Error(REFUSED));
    }
    Ok(())
}

/// Loopback or a Tailscale address.
pub fn private_transport(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback() || (a == 100 && (64..128).contains(&b))
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            v6.is_loopback() || (s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0)
        }
    }
}

fn describe(config: &postgres::Config, namespace: &str) -> String {
    let hosts: Vec<String> = config
        .get_hosts()
        .iter()
        .map(|host| match host {
            Host::Tcp(name) => name.clone(),
            Host::Unix(path) => path.display().to_string(),
        })
        .collect();
    format!(
        "postgres user={} host={} dbname={} namespace={namespace}",
        config.get_user().unwrap_or("(default user)"),
        if hosts.is_empty() {
            "(default host)".to_owned()
        } else {
            hosts.join(",")
        },
        config.get_dbname().unwrap_or("(default db)"),
    )
}

/// A held session-level advisory lock; released when dropped.
struct PgLock {
    client: Option<Client>,
    key: i64,
    pool: Pool,
}
impl Drop for PgLock {
    fn drop(&mut self) {
        let Some(mut client) = self.client.take() else {
            return;
        };
        let released = client
            .query_one("SELECT pg_advisory_unlock($1)", &[&self.key])
            .ok()
            .and_then(|row| row.try_get::<_, bool>(0).ok())
            .unwrap_or(false);
        // A session whose unlock failed is closed instead of reused:
        // closing it releases every lock it might still hold.
        if released {
            give_back(&self.pool, client);
        }
    }
}

impl StorageBackend for PostgresBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Postgres
    }

    fn describe(&self) -> String {
        self.describe.clone()
    }

    fn read(&self, key: &Key) -> Result<Option<Vec<u8>>> {
        self.with(|client| self.read_in(client, key))
    }

    fn apply(&self, changes: &[Change<'_>]) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        self.with(|client| {
            let mut tx = client.transaction().map_err(|_| Error(UNREACHABLE))?;
            for change in changes {
                match change {
                    Change::Put(key, bytes) => self.put_in(&mut tx, key, bytes)?,
                    Change::Remove(key) => self.remove_in(&mut tx, key)?,
                }
            }
            tx.commit().map_err(|_| Error(UNREACHABLE))
        })
    }

    fn keys(&self) -> Result<Vec<Key>> {
        self.with(|client| {
            let rows = client
                .query(
                    "SELECT kind, provider, label, '' AS file FROM aswap_documents WHERE namespace = $1 \
                     UNION ALL \
                     SELECT kind, provider, label, file FROM aswap_credentials WHERE namespace = $1",
                    &[&self.namespace],
                )
                .map_err(|_| Error(UNREACHABLE))?;
            let mut keys = rows
                .iter()
                .map(|row| {
                    let get = |i| row.try_get::<_, String>(i).map_err(|_| Error(INTEGRITY));
                    Key::from_columns(&get(0)?, &get(1)?, &get(2)?, &get(3)?)
                })
                .collect::<Result<Vec<_>>>()?;
            keys.sort();
            Ok(keys)
        })
    }

    fn update(&self, key: &Key, wait: Duration, change: &mut Updater<'_>) -> Result<()> {
        let lock = self.lock_key(&format!("update:{}", key.display()));
        self.with(|client| {
            let mut tx = client.transaction().map_err(|_| Error(UNREACHABLE))?;
            tx.batch_execute(&format!(
                "SET LOCAL lock_timeout = {}",
                wait.as_millis().clamp(1, i32::MAX as u128)
            ))
            .map_err(|_| Error(UNREACHABLE))?;
            if let Err(err) = tx.execute("SELECT pg_advisory_xact_lock($1)", &[&lock]) {
                return Err(Error(
                    if err.code() == Some(&SqlState::LOCK_NOT_AVAILABLE) {
                        UPDATE_BUSY
                    } else {
                        UNREACHABLE
                    },
                ));
            }
            let current = self.read_in(&mut tx, key)?;
            if let Some(next) = change(current)? {
                self.put_in(&mut tx, key, &next)?;
            }
            tx.commit().map_err(|_| Error(UNREACHABLE))
        })
    }

    fn lock(&self, name: &str, wait: Duration) -> Result<Option<BackendLock>> {
        let key = self.lock_key(name);
        let mut client = self.take()?;
        let deadline = Instant::now() + wait;
        let mut pause = Duration::from_millis(5);
        loop {
            let got: bool = match client
                .query_one("SELECT pg_try_advisory_lock($1)", &[&key])
                .and_then(|row| row.try_get(0))
            {
                Ok(got) => got,
                Err(_) => return Err(Error(UNREACHABLE)),
            };
            if got {
                return Ok(Some(BackendLock::new(PgLock {
                    client: Some(client),
                    key,
                    pool: self.pool.clone(),
                })));
            }
            let now = Instant::now();
            if now >= deadline {
                give_back(&self.pool, client);
                return Ok(None);
            }
            std::thread::sleep(pause.min(deadline - now));
            pause = (pause * 2).min(Duration::from_millis(100));
        }
    }

    fn claim_refresh_owner(&self, host: &str) -> Result<()> {
        let lock = self.lock_key("refresh-owner");
        self.with(|client| {
            let mut tx = client.transaction().map_err(|_| Error(UNREACHABLE))?;
            tx.execute("SELECT pg_advisory_xact_lock($1)", &[&lock])
                .map_err(|_| Error(UNREACHABLE))?;
            let current: Option<String> = tx
                .query_opt(
                    "SELECT host FROM aswap_refresh_owner WHERE namespace = $1 FOR UPDATE",
                    &[&self.namespace],
                )
                .map_err(|_| Error(UNREACHABLE))?
                .map(|row| row.try_get(0))
                .transpose()
                .map_err(|_| Error(UNREACHABLE))?;
            match current {
                None => tx.execute(
                    "INSERT INTO aswap_refresh_owner (namespace, host) VALUES ($1, $2)",
                    &[&self.namespace, &host],
                ),
                Some(owner) if owner == host => tx.execute(
                    "UPDATE aswap_refresh_owner SET heartbeat_at = now() WHERE namespace = $1",
                    &[&self.namespace],
                ),
                Some(_) => return Err(Error(OWNER_CONFLICT)),
            }
            .map_err(|_| Error(UNREACHABLE))?;
            tx.commit().map_err(|_| Error(UNREACHABLE))
        })
    }

    fn refresh_owner(&self) -> Result<Option<OwnerRecord>> {
        self.with(|client| {
            let row = client
                .query_opt(
                    "SELECT host, extract(epoch FROM claimed_at)::bigint, \
                            extract(epoch FROM heartbeat_at)::bigint \
                     FROM aswap_refresh_owner WHERE namespace = $1",
                    &[&self.namespace],
                )
                .map_err(|_| Error(UNREACHABLE))?;
            row.map(|row| {
                Ok(OwnerRecord {
                    host: row.try_get(0).map_err(|_| Error(UNREACHABLE))?,
                    claimed_at: row
                        .try_get::<_, i64>(1)
                        .map_err(|_| Error(UNREACHABLE))?
                        .max(0) as u64,
                    heartbeat_at: row
                        .try_get::<_, i64>(2)
                        .map_err(|_| Error(UNREACHABLE))?
                        .max(0) as u64,
                })
            })
            .transpose()
        })
    }

    fn schema_version(&self) -> Result<Option<i32>> {
        self.with(|client| {
            client
                .query_one("SELECT COALESCE(MAX(version), 0) FROM aswap_schema", &[])
                .and_then(|row| row.try_get(0))
                .map(Some)
                .map_err(|_| Error(UNREACHABLE))
        })
    }

    fn key_id(&self) -> Option<String> {
        Some(self.key.id().to_owned())
    }

    fn counts(&self) -> Result<Vec<(String, i64)>> {
        self.with(|client| {
            let rows = client
                .query(
                    "SELECT kind, count(*) FROM aswap_documents WHERE namespace = $1 GROUP BY kind \
                     UNION ALL \
                     SELECT kind, count(*) FROM aswap_credentials WHERE namespace = $1 GROUP BY kind \
                     ORDER BY 1",
                    &[&self.namespace],
                )
                .map_err(|_| Error(UNREACHABLE))?;
            rows.iter()
                .map(|row| Ok((row.try_get(0).map_err(|_| Error(UNREACHABLE))?, row.try_get(1).map_err(|_| Error(UNREACHABLE))?)))
                .collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> StorageKey {
        StorageKey::from_bytes(&[9u8; 32]).unwrap()
    }

    #[test]
    fn transport_policy() {
        for ok in [
            "host=/run/postgresql dbname=aswap",
            "postgresql://localhost/aswap",
            "postgresql://127.0.0.1:5432/aswap",
            "postgresql://[::1]/aswap",
            "postgresql://100.101.102.103/aswap",
            "postgresql://instantfill-vm.tail1234.ts.net/aswap",
            "host=100.64.0.1 dbname=aswap",
            "postgresql://[fd7a:115c:a1e0::1]/aswap",
        ] {
            assert!(PostgresBackend::new(ok, "main", key()).is_ok(), "{ok}");
        }
        for refused in [
            "postgresql://db.example.com/aswap",
            "postgresql://10.0.0.5/aswap",
            "postgresql://100.128.0.1/aswap",
            "postgresql://8.8.8.8/aswap",
            "host=localhost hostaddr=192.168.1.10 dbname=aswap",
        ] {
            assert!(
                PostgresBackend::new(refused, "main", key()).is_err(),
                "{refused}"
            );
        }
        assert!(PostgresBackend::new("not a :: url ::", "main", key()).is_err());
    }

    #[test]
    fn description_never_contains_the_password() {
        let backend = PostgresBackend::new(
            "postgresql://aswap:synthetic-secret-password@localhost/aswapdb",
            "main",
            key(),
        )
        .unwrap();
        let text = backend.describe();
        assert!(!text.contains("synthetic-secret-password"), "{text}");
        assert!(
            text.contains("user=aswap host=localhost dbname=aswapdb"),
            "{text}"
        );
    }

    #[test]
    fn lock_keys_are_namespaced_and_stable() {
        assert_eq!(lock_key("main", "store"), lock_key("main", "store"));
        assert_ne!(lock_key("main", "store"), lock_key("agy", "store"));
        assert_ne!(lock_key("main", "store"), lock_key("main", "refresh"));
    }

    #[test]
    fn unreachable_server_fails_closed_and_transiently() {
        // Port 1 on loopback refuses immediately.
        let backend =
            PostgresBackend::new("postgresql://127.0.0.1:1/aswap", "main", key()).unwrap();
        let err = backend.read(&Key::State).unwrap_err();
        assert!(crate::store::transient(&err), "{err}");
        assert!(backend.lock("store", Duration::ZERO).is_err());
    }
}
