//! FileStore: the shared conformance suite, plus what only files have
//! (permissions, atomic writes, the schema version on disk).
use aswap_core::AccountId;
use aswap_store::conformance::{self, Subject, test_key};
use aswap_store::{
    AccountSpec, Error, FileStore, Generation, MasterKey, SealedRow, Secret, TokenStore,
};
use aswap_testkit::{TempStore, creds};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const CAP: usize = 16;

struct Files {
    temp: TempStore,
    dir: PathBuf,
}

impl Files {
    fn new() -> Self {
        let temp = TempStore::new().unwrap();
        let dir = temp.path().to_path_buf();
        Self { temp, dir }
    }
}

impl Subject for Files {
    type Store = FileStore;
    fn open_with_key(&self, key: MasterKey) -> FileStore {
        FileStore::open(&self.dir, key).unwrap().with_event_cap(CAP)
    }
    fn event_cap(&self) -> usize {
        CAP
    }
    fn sealed(&self, id: &AccountId) -> Option<SealedRow> {
        self.open().sealed(id).unwrap()
    }
    fn put_sealed(&self, id: &AccountId, row: &SealedRow) {
        self.open().put_sealed(id, row).unwrap()
    }
}

#[test]
fn file_store_conforms() {
    conformance::run_all(Files::new);
}

fn spec(label: &str) -> AccountSpec {
    AccountSpec {
        kind: aswap_core::KindId::new("fake").unwrap(),
        label: label.into(),
        identity: None,
        reserved: false,
    }
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn files_are_private_and_writes_leave_no_temp_files() {
    let files = Files::new();
    let store = files.open();
    let a = store.upsert_account(&spec("a")).unwrap();
    store
        .put_secret(
            a.clone(),
            Generation::NONE,
            &Secret::new(creds::token("fake", 1).into_bytes()),
        )
        .unwrap();
    let _lease = store.lease_daemon("hub").unwrap();
    assert_eq!(mode(&files.dir), 0o700);
    assert!(files.temp.too_open().unwrap().is_empty());
    let mut names = Vec::new();
    for entry in std::fs::read_dir(&files.dir).unwrap() {
        let path = entry.unwrap().path();
        assert_eq!(mode(&path), 0o600, "{}", path.display());
        names.push(path.file_name().unwrap().to_string_lossy().into_owned());
    }
    names.sort();
    assert_eq!(names, ["daemon.lock", "store.json", "store.lock"]);
    let raw = std::fs::read(files.dir.join("store.json")).unwrap();
    assert!(
        !raw.windows(9).any(|w| w == b"synthetic"),
        "plaintext secret on disk"
    );
    let daemon = store.daemon().unwrap().unwrap();
    assert_eq!(daemon.host.as_str(), "hub");
    assert_eq!(daemon.rev, aswap_store::REV);
    assert!(!aswap_store::REV.is_empty());
}

#[test]
fn open_refuses_shared_directories_and_files() {
    let files = Files::new();
    files.open().upsert_account(&spec("a")).unwrap();
    std::fs::set_permissions(&files.dir, std::fs::Permissions::from_mode(0o750)).unwrap();
    assert_eq!(
        FileStore::open(&files.dir, test_key()).err(),
        Some(Error::Permissions)
    );
    std::fs::set_permissions(&files.dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let store_file = files.dir.join("store.json");
    std::fs::set_permissions(&store_file, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        FileStore::open(&files.dir, test_key()).err(),
        Some(Error::Permissions)
    );
}

#[test]
fn newer_schema_is_refused_and_garbage_is_corrupt() {
    let files = Files::new();
    let store = files.open();
    store.upsert_account(&spec("a")).unwrap();
    let path = files.dir.join("store.json");
    let mut doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    doc["schema"] = serde_json::json!(2);
    std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
    assert_eq!(
        FileStore::open(&files.dir, test_key()).err(),
        Some(Error::NewerSchema)
    );
    assert_eq!(store.accounts().err(), Some(Error::NewerSchema));
    assert_eq!(
        store.upsert_account(&spec("b")).err(),
        Some(Error::NewerSchema),
        "a newer store was written"
    );
    std::fs::write(&path, b"{not json").unwrap();
    assert_eq!(store.accounts().err(), Some(Error::Corrupt));
}

#[test]
fn errors_print_codes_only() {
    for (error, text) in [
        (Error::NotFound, "not-found"),
        (
            Error::Conflict {
                current: Generation(4),
            },
            "generation-conflict",
        ),
        (Error::LeaseHeld, "lease-held"),
        (Error::Invalid("invalid-label"), "invalid-label"),
        (Error::Crypto("secret-auth"), "secret-auth"),
        (Error::NewerSchema, "newer-schema"),
        (Error::Corrupt, "store-corrupt"),
        (Error::Permissions, "store-permissions"),
    ] {
        assert_eq!(error.to_string(), text);
        assert_eq!(error.code(), text);
    }
    let sealed = conformance::test_key()
        .seal(
            &AccountId::new("a").unwrap(),
            Generation(1),
            &Secret::new(b"synthetic".to_vec()),
            0,
        )
        .unwrap();
    let shown = format!("{sealed:?}");
    assert!(shown.contains("ciphertext_len"), "{shown}");
    assert!(!shown.contains("nonce"), "{shown}");
}

#[test]
fn a_lease_is_held_across_processes_until_the_holder_exits() {
    // The child holds the lease (flock) while it sleeps; the parent cannot
    // take it, then can once the child is gone.
    if std::env::var_os("ASWAP_STORE_LEASE_CHILD").is_some() {
        let dir = PathBuf::from(std::env::var_os("ASWAP_STORE_DIR").unwrap());
        let store = FileStore::open(&dir, test_key()).unwrap();
        let _lease = store.lease_daemon("child").unwrap();
        // Straight to stdout: libtest captures `println!`.
        let mut out = std::io::stdout().lock();
        std::io::Write::write_all(&mut out, b"\nlease-held-by-child\n").unwrap();
        std::io::Write::flush(&mut out).unwrap();
        drop(out);
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).unwrap();
        return;
    }
    use std::io::{BufRead, BufReader, Write};
    let files = Files::new();
    let store = files.open();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_lease_is_held_across_processes_until_the_holder_exits",
            "--test-threads=1",
        ])
        .env("ASWAP_STORE_LEASE_CHILD", "1")
        .env("ASWAP_STORE_DIR", &files.dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut held = false;
    let mut line = String::new();
    while out.read_line(&mut line).unwrap() > 0 {
        if line.trim() == "lease-held-by-child" {
            held = true;
            break;
        }
        line.clear();
    }
    assert!(held, "child never took the lease");
    assert_eq!(store.lease_daemon("parent").err(), Some(Error::LeaseHeld));
    assert_eq!(store.daemon().unwrap().unwrap().host.as_str(), "child");
    child.stdin.take().unwrap().write_all(b"\n").unwrap();
    assert!(child.wait().unwrap().success());
    assert!(store.lease_daemon("parent").is_ok());
}
