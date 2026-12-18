//! Storage backends: CLI behavior on the default file layout, fail-closed
//! configuration, and (when `ASWAP_TEST_POSTGRES_URL` names a disposable
//! database) live Postgres round trips, encryption at rest, tamper and
//! wrong-key rejection, advisory locks, the single refresh owner, and a
//! full migrate/verify/run cycle. Every live test uses its own namespace,
//! so tests run in parallel against one database without interfering.
//! All data is synthetic.
use aswap::provider::Provider;
use aswap::storage::{
    self, BackendKind, Key, OWNER_CONFLICT, Selection, StorageBackend, crypto::StorageKey,
    postgres::PostgresBackend,
};
use aswap::store::Store;
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::Arc,
    time::Duration,
};

const KEY_HEX: &str = "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a";
const OTHER_KEY_HEX: &str = "a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5";
const SECRET: &str = "synthetic-private-refresh-token";

struct Sandbox {
    temp: tempfile::TempDir,
}
impl Sandbox {
    fn new() -> Self {
        Self {
            temp: tempfile::tempdir().unwrap(),
        }
    }
    fn root(&self) -> &Path {
        self.temp.path()
    }
    fn data(&self) -> PathBuf {
        self.root().join("data/aswap")
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_aswap"));
        command
            .args(args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", self.root())
            .env("XDG_DATA_HOME", self.root().join("data"))
            .env("XDG_CONFIG_HOME", self.root().join("config"))
            .env("CLAUDE_CONFIG_DIR", self.root().join("claude"))
            .env("CODEX_HOME", self.root().join("codex"))
            .env("ASWAP_STORAGE_HOST", "instantfill-vm");
        command
    }
    fn invoke(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }
    fn ok(&self, args: &[&str]) -> Value {
        let out = self.invoke(args);
        assert!(
            out.status.success(),
            "{args:?}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
    fn fails(&self, args: &[&str]) -> String {
        let out = self.invoke(args);
        assert!(!out.status.success(), "{args:?} unexpectedly succeeded");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!text.contains(SECRET), "output leaked a secret: {text}");
        text
    }
    fn login(&self, provider: Provider, token: &str) {
        match provider {
            Provider::Claude => {
                fs::create_dir_all(self.root().join("claude")).unwrap();
                fs::write(
                    self.root().join("claude/.credentials.json"),
                    json!({"claudeAiOauth":{"accessToken":token,"refreshToken":SECRET,"expiresAt":9999999999999u64}}).to_string(),
                )
                .unwrap();
            }
            Provider::Codex => {
                fs::create_dir_all(self.root().join("codex")).unwrap();
                fs::write(
                    self.root().join("codex/auth.json"),
                    json!({"tokens":{"access_token":token,"refresh_token":SECRET}}).to_string(),
                )
                .unwrap();
            }
            Provider::Agy => unreachable!(),
        }
    }
    fn key_file(&self, hex: &str, mode: u32) -> PathBuf {
        let path = self.root().join(format!("storage-{mode:o}.key"));
        fs::write(&path, format!("{hex}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        path
    }
    fn config(&self, text: &str) {
        let dir = self.root().join("config/aswap");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.toml"), text).unwrap();
    }
}

// ---------------------------------------------------------------------
// The default file backend and fail-closed configuration (no database).
// ---------------------------------------------------------------------

#[test]
fn status_reports_the_file_backend_by_default() {
    let t = Sandbox::new();
    t.login(Provider::Claude, "synthetic-access-a");
    t.ok(&["add", "claude", "work", "--json"]);
    let status = t.ok(&["storage", "status", "--json"]);
    assert_eq!(status["backend"], "fs");
    assert_eq!(status["ok"], true);
    let store = &status["stores"][0];
    assert_eq!(store["namespace"], "main");
    assert_eq!(store["reachable"], true);
    // No ~/.claude.json in the sandbox: only the credentials file.
    assert_eq!(store["records"]["credential"], 1);
    assert_eq!(store["records"]["state"], 1);
    assert!(!status.to_string().contains(SECRET));
    // The original layout is untouched by the new code path.
    assert!(t.data().join("state.json").is_file());
    assert!(
        t.data()
            .join("profiles/claude/work/.credentials.json")
            .is_file()
    );
    let text = t.invoke(&["storage", "status"]);
    assert!(text.status.success());
    assert!(String::from_utf8_lossy(&text.stdout).contains("backend: fs"));
}

#[test]
fn migrate_needs_a_url_and_a_private_key() {
    let t = Sandbox::new();
    t.login(Provider::Claude, "synthetic-access-a");
    t.ok(&["add", "claude", "work", "--json"]);
    let err = t.fails(&["storage", "migrate", "--to", "postgres", "--dry-run"]);
    assert!(err.contains("url"), "{err}");
    let url = "host=/nonexistent-aswap-socket dbname=aswap";
    let err = t.fails(&[
        "storage",
        "migrate",
        "--to",
        "postgres",
        "--url",
        url,
        "--dry-run",
    ]);
    assert!(err.contains("encryption key"), "{err}");
    let loose = t.key_file(KEY_HEX, 0o644);
    let err = t.fails(&[
        "storage",
        "migrate",
        "--to",
        "postgres",
        "--url",
        url,
        "--key-file",
        loose.to_str().unwrap(),
        "--dry-run",
    ]);
    assert!(err.contains("too open"), "{err}");
    let key = t.key_file(KEY_HEX, 0o600);
    let err = t.fails(&[
        "storage",
        "migrate",
        "--to",
        "postgres",
        "--url",
        "postgresql://db.example.com/aswap",
        "--key-file",
        key.to_str().unwrap(),
        "--dry-run",
    ]);
    assert!(err.contains("Tailscale"), "{err}");
    let err = t.fails(&[
        "storage",
        "verify",
        "--url",
        url,
        "--key-file",
        "relative.key",
    ]);
    assert!(err.contains("absolute"), "{err}");
    // Nothing above changed the file store.
    assert!(
        t.data()
            .join("profiles/claude/work/.credentials.json")
            .is_file()
    );
}

#[test]
fn a_follower_never_migrates() {
    let t = Sandbox::new();
    t.login(Provider::Claude, "synthetic-access-a");
    t.ok(&["add", "claude", "work", "--json"]);
    fs::write(
        t.data().join("coordination.json"),
        json!({"owner":false,"host":"instantfill-vm"}).to_string(),
    )
    .unwrap();
    let key = t.key_file(KEY_HEX, 0o600);
    let err = t.fails(&[
        "storage",
        "migrate",
        "--to",
        "postgres",
        "--url",
        "host=/nonexistent-aswap-socket dbname=aswap",
        "--key-file",
        key.to_str().unwrap(),
    ]);
    assert!(err.contains("follower"), "{err}");
}

#[test]
fn a_configured_postgres_backend_fails_closed_without_a_key() {
    let t = Sandbox::new();
    t.login(Provider::Claude, "synthetic-access-a");
    t.ok(&["add", "claude", "work", "--json"]);
    t.config("[storage]\nbackend = \"postgres\"\nurl = \"host=/nonexistent-aswap-socket dbname=aswap\"\n");
    // Never a silent fallback to the file store.
    let err = t.fails(&["list", "--json"]);
    assert!(err.contains("encryption key"), "{err}");
    let loose = t.key_file(KEY_HEX, 0o640);
    t.config(&format!(
        "[storage]\nbackend = \"postgres\"\nurl = \"host=/nonexistent-aswap-socket dbname=aswap\"\nkey_file = \"{}\"\n",
        loose.display()
    ));
    let err = t.fails(&["list", "--json"]);
    assert!(err.contains("too open"), "{err}");
    t.config("[storage]\nbackend = \"postgres\"\n");
    let err = t.fails(&["list", "--json"]);
    assert!(err.contains("url"), "{err}");
    // With a private key but no server: unreachable, still no fallback.
    let key = t.key_file(KEY_HEX, 0o600);
    t.config(&format!(
        "[storage]\nbackend = \"postgres\"\nurl = \"host=/nonexistent-aswap-socket dbname=aswap\"\nkey_file = \"{}\"\n",
        key.display()
    ));
    let err = t.fails(&["list", "--json"]);
    assert!(err.contains("cannot reach postgres storage"), "{err}");
}

// ---------------------------------------------------------------------
// Live Postgres (ASWAP_TEST_POSTGRES_URL).
// ---------------------------------------------------------------------

fn live_url() -> Option<String> {
    match std::env::var("ASWAP_TEST_POSTGRES_URL") {
        Ok(url) if !url.is_empty() => Some(url),
        _ => {
            eprintln!("skipping: set ASWAP_TEST_POSTGRES_URL to a disposable database");
            None
        }
    }
}

fn namespace(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("t-{tag}-{}-{nanos}", std::process::id())
}

fn key(hex: &str) -> StorageKey {
    StorageKey::from_text(hex).unwrap()
}

fn backend(url: &str, ns: &str) -> PostgresBackend {
    PostgresBackend::new(url, ns, key(KEY_HEX)).unwrap()
}

fn raw(url: &str) -> postgres::Client {
    url.parse::<postgres::Config>()
        .unwrap()
        .connect(postgres::NoTls)
        .unwrap()
}

fn credential(label: &str) -> Key {
    Key::Credential {
        provider: Provider::Claude,
        label: label.into(),
        file: ".credentials.json",
    }
}

#[test]
fn live_round_trip_and_encryption_at_rest() {
    let Some(url) = live_url() else { return };
    let ns = namespace("roundtrip");
    let pg = backend(&url, &ns);
    assert_eq!(
        pg.schema_version().unwrap(),
        Some(storage::migrations::latest())
    );
    let plaintext = json!({"claudeAiOauth":{"refreshToken":SECRET}}).to_string();
    pg.write(&credential("work"), plaintext.as_bytes()).unwrap();
    pg.write(&Key::State, b"{\"accounts\":[]}").unwrap();
    pg.write(
        &Key::Usage {
            provider: Provider::Claude,
            label: "work".into(),
        },
        b"{}",
    )
    .unwrap();
    assert_eq!(
        pg.read(&credential("work")).unwrap().unwrap(),
        plaintext.as_bytes()
    );
    assert_eq!(pg.read(&credential("other")).unwrap(), None);
    assert_eq!(pg.keys().unwrap().len(), 3);
    // At rest: only ciphertext, a 12-byte nonce and the key id.
    let mut client = raw(&url);
    let row = client
        .query_one(
            "SELECT key_id, nonce, ciphertext FROM aswap_credentials WHERE namespace = $1",
            &[&ns],
        )
        .unwrap();
    let key_id: String = row.get(0);
    let nonce: Vec<u8> = row.get(1);
    let ciphertext: Vec<u8> = row.get(2);
    assert_eq!(key_id, key(KEY_HEX).id());
    assert_eq!(nonce.len(), 12);
    assert_eq!(ciphertext.len(), plaintext.len() + 16);
    assert!(
        !ciphertext
            .windows(SECRET.len())
            .any(|w| w == SECRET.as_bytes())
    );
    // A database dump holds no plaintext secret anywhere in this namespace.
    let dump: Vec<Vec<u8>> = client
        .query(
            "SELECT body FROM aswap_documents WHERE namespace = $1",
            &[&ns],
        )
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    for body in dump {
        assert!(!body.windows(SECRET.len()).any(|w| w == SECRET.as_bytes()));
    }
    // Rewriting draws a fresh nonce.
    pg.write(&credential("work"), plaintext.as_bytes()).unwrap();
    let again: Vec<u8> = client
        .query_one(
            "SELECT nonce FROM aswap_credentials WHERE namespace = $1",
            &[&ns],
        )
        .unwrap()
        .get(0);
    assert_ne!(again, nonce);
    pg.remove(&credential("work")).unwrap();
    assert_eq!(pg.read(&credential("work")).unwrap(), None);
}

#[test]
fn live_tampered_moved_and_foreign_key_rows_are_refused() {
    let Some(url) = live_url() else { return };
    let ns = namespace("tamper");
    let pg = backend(&url, &ns);
    pg.write(&credential("work"), b"synthetic-work").unwrap();
    pg.write(&credential("home"), b"synthetic-home").unwrap();
    pg.write(&Key::Coordination, b"{\"owner\":true}").unwrap();
    let mut client = raw(&url);
    // Flip one ciphertext bit.
    client
        .execute(
            "UPDATE aswap_credentials SET ciphertext = overlay(ciphertext placing \
             decode(lpad(to_hex(get_byte(ciphertext, 0) # 1), 2, '0'), 'hex') from 1 for 1) \
             WHERE namespace = $1 AND label = 'work'",
            &[&ns],
        )
        .unwrap();
    let err = pg.read(&credential("work")).unwrap_err();
    assert!(err.0.contains("authentication"), "{err}");
    // Moving a sealed blob onto another account fails its AAD.
    client
        .execute(
            "UPDATE aswap_credentials SET label = 'moved' WHERE namespace = $1 AND label = 'home'",
            &[&ns],
        )
        .unwrap();
    assert!(pg.read(&credential("moved")).is_err());
    // A tampered document fails its digest.
    client
        .execute(
            "UPDATE aswap_documents SET body = 'x' WHERE namespace = $1",
            &[&ns],
        )
        .unwrap();
    assert!(pg.read(&Key::Coordination).is_err());
    // A different key cannot read what this one wrote.
    pg.write(&credential("fresh"), b"synthetic-fresh").unwrap();
    let other = PostgresBackend::new(&url, &ns, key(OTHER_KEY_HEX)).unwrap();
    let err = other.read(&credential("fresh")).unwrap_err();
    assert!(err.0.contains("different storage key"), "{err}");
    // Forging the key id does not help either.
    client
        .execute(
            "UPDATE aswap_credentials SET key_id = $2 WHERE namespace = $1 AND label = 'fresh'",
            &[&ns, &key(OTHER_KEY_HEX).id()],
        )
        .unwrap();
    assert!(other.read(&credential("fresh")).is_err());
}

#[test]
fn live_advisory_locks_exclude_across_sessions() {
    let Some(url) = live_url() else { return };
    let ns = namespace("locks");
    let a = backend(&url, &ns);
    let b = backend(&url, &ns);
    let held = a.lock("store", Duration::ZERO).unwrap().unwrap();
    assert!(
        b.lock("store", Duration::from_millis(50))
            .unwrap()
            .is_none()
    );
    // Other names and other namespaces are independent.
    assert!(
        b.lock("refresh:claude:x", Duration::ZERO)
            .unwrap()
            .is_some()
    );
    let elsewhere = backend(&url, &namespace("locks-other"));
    assert!(elsewhere.lock("store", Duration::ZERO).unwrap().is_some());
    // A waiter gets the lock once the holder lets go.
    let waiter =
        std::thread::spawn(move || b.lock("store", Duration::from_secs(10)).unwrap().is_some());
    std::thread::sleep(Duration::from_millis(100));
    drop(held);
    assert!(waiter.join().unwrap());
}

#[test]
fn live_concurrent_updates_never_lose_a_write() {
    let Some(url) = live_url() else { return };
    let ns = namespace("update");
    let pg = Arc::new(backend(&url, &ns));
    let threads: Vec<_> = (0..6)
        .map(|_| {
            let pg = pg.clone();
            std::thread::spawn(move || {
                for _ in 0..10 {
                    pg.update(&Key::SwitchGate, Duration::from_secs(10), &mut |old| {
                        let n: u64 = old
                            .map(|b| String::from_utf8(b).unwrap().parse().unwrap())
                            .unwrap_or(0);
                        Ok(Some((n + 1).to_string().into_bytes()))
                    })
                    .unwrap();
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(pg.read(&Key::SwitchGate).unwrap().unwrap(), b"60");
}

#[test]
fn live_single_refresh_owner() {
    let Some(url) = live_url() else { return };
    let ns = namespace("owner");
    let vm = backend(&url, &ns);
    let dev = backend(&url, &ns);
    assert_eq!(vm.refresh_owner().unwrap(), None);
    vm.claim_refresh_owner("instantfill-vm").unwrap();
    vm.claim_refresh_owner("instantfill-vm").unwrap();
    let err = dev.claim_refresh_owner("dev-wolf").unwrap_err();
    assert_eq!(err.0, OWNER_CONFLICT);
    assert_eq!(vm.refresh_owner().unwrap().unwrap().host, "instantfill-vm");
    // Concurrent first claims: exactly one host wins.
    let ns2 = namespace("owner-race");
    let winners: Vec<bool> = (0..8)
        .map(|i| {
            let url = url.clone();
            let ns2 = ns2.clone();
            std::thread::spawn(move || {
                backend(&url, &ns2)
                    .claim_refresh_owner(&format!("host-{i}"))
                    .is_ok()
            })
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|t| t.join().unwrap())
        .collect();
    assert_eq!(winners.iter().filter(|w| **w).count(), 1);
    // Only an explicit release by the owner hands it over.
    assert!(!vm.release_refresh_owner("dev-wolf").unwrap());
    assert!(vm.release_refresh_owner("instantfill-vm").unwrap());
    dev.claim_refresh_owner("dev-wolf").unwrap();
}

fn selection(url: &str, ns: &str, key_file: &Path, host: &str) -> Selection {
    Selection {
        kind: BackendKind::Postgres,
        url: Some(url.into()),
        key_file: Some(key_file.into()),
        host: Some(host.into()),
        namespace: Some(ns.into()),
    }
}

#[test]
fn live_store_commits_under_its_lock_and_recovers_a_lost_disk() {
    let Some(url) = live_url() else { return };
    let t = Sandbox::new();
    let key_file = t.key_file(KEY_HEX, 0o600);
    let ns = namespace("store");
    let pg_selection = selection(&url, &ns, &key_file, "instantfill-vm");
    let store = Store::open_with_storage(t.root().join("vm/aswap"), &pg_selection).unwrap();
    assert_eq!(store.storage_backend().kind(), BackendKind::Postgres);
    let account = aswap::store::Account {
        provider: Provider::Codex,
        label: "home".into(),
    };
    {
        let _lock = store.lock().unwrap();
        let mut state = store.load().unwrap();
        state.accounts.push(account.clone());
        store.save(&state).unwrap();
        aswap::store::json_write(
            &store
                .profile(Provider::Codex, "home")
                .unwrap()
                .join("auth.json"),
            &json!({"tokens":{"refresh_token":SECRET}}),
        )
        .unwrap();
    }
    // Released: committed, encrypted.
    let remote = store.storage_backend();
    let auth = Key::Credential {
        provider: Provider::Codex,
        label: "home".into(),
        file: "auth.json",
    };
    assert!(remote.read(&auth).unwrap().unwrap().ends_with(b"}"));
    assert_eq!(store.load().unwrap().accounts.len(), 1);
    // Single owner: this host claims, another host is refused.
    store.require_refresh_owner().unwrap();
    let other = Store::open_with_storage(
        t.root().join("dev/aswap"),
        &selection(&url, &ns, &key_file, "dev-wolf"),
    )
    .unwrap();
    assert_eq!(other.require_refresh_owner().unwrap_err().0, OWNER_CONFLICT);
    // Even locally configured as an owner, the other host never reaches the
    // token endpoint: refresh stops before reading or requesting anything.
    aswap::store::json_write(
        &other.root.join("coordination.json"),
        &json!({"owner":true}),
    )
    .unwrap();
    let refused = aswap::refresh::refresh_with(&other, &account, aswap::now(), true, |_, _| {
        panic!("a non-owner host must never request a token")
    })
    .err()
    .unwrap();
    assert_eq!(refused.kind, "refresh-owner-required");
    // And a postgres-backed store never becomes an SSH follower.
    let err = aswap::coordination::configure(&store, "instantfill-vm").unwrap_err();
    assert!(err.0.contains("postgres"), "{err}");
    // A rebuilt disk on the owner restores state and credentials.
    let rebuilt = Store::open_with_storage(t.root().join("rebuilt/aswap"), &pg_selection).unwrap();
    drop(rebuilt.lock().unwrap());
    let accounts = rebuilt.load().unwrap().accounts;
    assert_eq!(accounts.len(), 1);
    assert_eq!(
        (accounts[0].provider, accounts[0].label.as_str()),
        (account.provider, "home")
    );
    let restored: Value = aswap::store::json_read(
        &rebuilt
            .profile(Provider::Codex, "home")
            .unwrap()
            .join("auth.json"),
    )
    .unwrap();
    assert_eq!(restored["tokens"]["refresh_token"], SECRET);
    let mode = fs::metadata(
        rebuilt
            .profile(Provider::Codex, "home")
            .unwrap()
            .join("auth.json"),
    )
    .unwrap()
    .permissions()
    .mode();
    assert_eq!(mode & 0o777, 0o600);
    // Removing the account removes its remote credential on release.
    {
        let _lock = store.lock().unwrap();
        let mut state = store.load().unwrap();
        state.accounts.clear();
        store.save(&state).unwrap();
    }
    assert_eq!(remote.read(&auth).unwrap(), None);
}

#[test]
fn live_unmigrated_postgres_store_refuses_to_start_empty() {
    let Some(url) = live_url() else { return };
    let t = Sandbox::new();
    let key_file = t.key_file(KEY_HEX, 0o600);
    let ns = namespace("unmigrated");
    let root = t.root().join("aswap");
    let fs_store = Store::open(root.clone()).unwrap();
    let mut state = fs_store.load().unwrap();
    state.accounts.push(aswap::store::Account {
        provider: Provider::Claude,
        label: "work".into(),
    });
    fs_store.save(&state).unwrap();
    let pg = Store::open_with_storage(root, &selection(&url, &ns, &key_file, "vm")).unwrap();
    assert!(pg.load().err().unwrap().0.contains("migrate"));
    assert!(pg.lock().is_err());
    assert_eq!(pg.storage_backend().keys().unwrap(), Vec::<Key>::new());
}

#[test]
fn live_cli_migrate_verify_and_run_on_postgres() {
    let Some(url) = live_url() else { return };
    let t = Sandbox::new();
    let ns = namespace("cli");
    let key_file = t.key_file(KEY_HEX, 0o600);
    let key_arg = key_file.to_str().unwrap();
    t.config(&format!("[storage]\nnamespace = \"{ns}\"\n"));
    for (label, provider) in [("work", Provider::Claude), ("home", Provider::Codex)] {
        t.login(provider, &format!("synthetic-access-{label}"));
        t.ok(&["add", provider.as_str(), label, "--json"]);
    }
    t.ok(&["sync", "--owner", "--json"]);
    fs::write(
        t.data().join("profiles/claude/work/usage-cache.json"),
        b"{\"fetched_at\":1}",
    )
    .unwrap();
    let snapshot = |root: &Path| -> Vec<(PathBuf, Vec<u8>)> {
        let mut files = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if !path.extension().is_some_and(|e| e == "lock") {
                    files.push((path.clone(), fs::read(path).unwrap()));
                }
            }
        }
        files.sort();
        files
    };
    let before = snapshot(&t.data());
    let mut client = raw(&url);
    let count = |client: &mut postgres::Client| -> i64 {
        client
            .query_one(
                "SELECT (SELECT count(*) FROM aswap_documents WHERE namespace = $1) + \
                        (SELECT count(*) FROM aswap_credentials WHERE namespace = $1)",
                &[&ns],
            )
            .unwrap()
            .get(0)
    };

    let dry = t.ok(&[
        "storage",
        "migrate",
        "--to",
        "postgres",
        "--url",
        &url,
        "--key-file",
        key_arg,
        "--dry-run",
        "--json",
    ]);
    assert_eq!(dry["ok"], true);
    assert_eq!(dry["dry_run"], true);
    // state, coordination, a claude and a codex credential, a usage cache.
    assert_eq!(dry["stores"][0]["copied"], 5, "{dry}");
    assert_eq!(count(&mut client), 0, "a dry run writes nothing");
    assert!(!dry.to_string().contains(SECRET));

    let migrated = t.ok(&[
        "storage",
        "migrate",
        "--to",
        "postgres",
        "--url",
        &url,
        "--key-file",
        key_arg,
        "--json",
    ]);
    assert_eq!(migrated["ok"], true, "{migrated}");
    assert_eq!(migrated["stores"][0]["verified"], true);
    assert_eq!(count(&mut client), 5);
    assert_eq!(before, snapshot(&t.data()), "the file store is unchanged");
    let verified = t.ok(&[
        "storage",
        "verify",
        "--url",
        &url,
        "--key-file",
        key_arg,
        "--json",
    ]);
    assert_eq!(verified["ok"], true, "{verified}");
    // Migrating again is a verified no-op.
    let again = t.ok(&[
        "storage",
        "migrate",
        "--to",
        "postgres",
        "--url",
        &url,
        "--key-file",
        key_arg,
        "--json",
    ]);
    assert_eq!(again["stores"][0]["copied"], 0);
    assert_eq!(again["stores"][0]["identical"], 5);

    // Switch the store to Postgres and keep using it.
    t.config(&format!(
        "[storage]\nbackend = \"postgres\"\nurl = \"{url}\"\nkey_file = \"{}\"\nnamespace = \"{ns}\"\n",
        key_file.display()
    ));
    let status = t.ok(&["storage", "status", "--json"]);
    assert_eq!(status["backend"], "postgres");
    assert_eq!(
        status["stores"][0]["refresh_owner"]["host"],
        "instantfill-vm"
    );
    assert_eq!(status["stores"][0]["owner_conflict"], false);
    assert!(!status.to_string().contains(SECRET));
    let listed = t.ok(&["list", "--json"]);
    assert_eq!(listed["accounts"].as_array().unwrap().len(), 2, "{listed}");
    t.login(Provider::Claude, "synthetic-access-third");
    t.ok(&["add", "claude", "third", "--json"]);
    t.ok(&["switch", "claude", "third", "--json"]);
    let verified = t.ok(&["storage", "verify", "--json"]);
    assert_eq!(verified["ok"], true, "{verified}");
    assert_eq!(count(&mut client), 6);

    // Tampering in the database is caught by verify (exit 1).
    client
        .execute(
            "UPDATE aswap_credentials SET nonce = '\\x000000000000000000000000' \
             WHERE namespace = $1 AND label = 'home'",
            &[&ns],
        )
        .unwrap();
    let out = t.invoke(&["storage", "verify", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["ok"], false);
    assert!(
        report["stores"][0]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(
                |i| i["record"] == "credential/codex/home/auth.json" && i["status"] == "unreadable"
            )
    );
    // A second host pointed at the same database cannot become owner.
    let err = String::from_utf8_lossy(
        &t.command(&["sync", "--owner"])
            .env("ASWAP_STORAGE_HOST", "dev-wolf")
            .output()
            .unwrap()
            .stderr,
    )
    .into_owned();
    assert!(err.contains("refresh owner"), "{err}");
}
