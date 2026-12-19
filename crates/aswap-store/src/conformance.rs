//! The shared conformance suite every [`TokenStore`] must pass.
//!
//! Generic over a [`Subject`]: a fresh, empty store under test plus the
//! raw access the crypto checks need. `FileStore` runs it in
//! `tests/file_store.rs`; `PgStore` (P6b) runs it on `TempPg`. A failed
//! check panics, naming what broke, never a value.
use crate::{
    AccountSpec, AccountState, Block, Code, Error, Event, Generation, HostName, HostPolicy,
    HostRow, MasterKey, SealedRow, Secret, Settings, TokenStore, UsageRow,
};
use aswap_core::usage::WEEK_MINUTES;
use aswap_core::{AccountId, IdentityHash, KindId, ReadError, Usage, Window};
use std::sync::{Arc, Barrier};

/// A store under test.
pub trait Subject {
    type Store: TokenStore + 'static;
    /// A new handle on this subject's data under [`test_key`], as after a
    /// restart. Every call before the first write sees an empty store.
    fn open(&self) -> Self::Store {
        self.open_with_key(test_key())
    }
    /// A new handle on the same data under `key`.
    fn open_with_key(&self, key: MasterKey) -> Self::Store;
    /// How many events the store keeps.
    fn event_cap(&self) -> usize;
    /// The stored sealed row of `id`'s secret, bypassing decryption.
    fn sealed(&self, id: &AccountId) -> Option<SealedRow>;
    /// Overwrites `id`'s sealed row as is (tampering).
    fn put_sealed(&self, id: &AccountId, row: &SealedRow);
}

/// The synthetic master key the suite seals with.
pub fn test_key() -> MasterKey {
    MasterKey::from_bytes(&[0x5a; 32]).expect("test key")
}

/// Another synthetic key: secrets sealed under [`test_key`] must not open.
pub fn other_key() -> MasterKey {
    MasterKey::from_bytes(&[0xa5; 32]).expect("other key")
}

/// Runs every check, each on a fresh subject from `fresh`.
pub fn run_all<S: Subject>(fresh: impl Fn() -> S) {
    accounts_upsert_and_state(&fresh());
    labels_are_checked(&fresh());
    unknown_accounts_are_not_found(&fresh());
    secret_generations_and_cas(&fresh());
    cas_is_atomic_under_contention(&fresh());
    data_survives_reopen(&fresh());
    crypto_binds_account_and_generation(&fresh());
    wrong_key_fails_closed(&fresh());
    usage_versions(&fresh());
    settings_replace(&fresh());
    hosts_upsert(&fresh());
    events_are_capped(&fresh());
    blocks_replace(&fresh());
    lease_is_a_singleton(&fresh());
}

fn kind() -> KindId {
    KindId::new("fake").unwrap()
}

fn spec(label: &str) -> AccountSpec {
    AccountSpec {
        kind: kind(),
        label: label.into(),
        identity: None,
        reserved: false,
    }
}

fn code(text: &str) -> Code {
    Code::new(text).unwrap()
}

fn secret(n: u64) -> Secret {
    Secret::new(format!("synthetic-credential-{n}").into_bytes())
}

fn missing() -> AccountId {
    AccountId::new("00000000-0000-4000-8000-000000000000").unwrap()
}

fn reading(account: &AccountId, used: f64) -> UsageRow {
    UsageRow {
        account: account.clone(),
        version: 0,
        observed_at: Some(1_900_000_000),
        attempted_at: 1_900_000_000,
        body: Some(Usage {
            windows: vec![Window {
                name: "weekly".into(),
                used_percent: used,
                resets_at: Some(1_900_100_000),
                duration_minutes: Some(WEEK_MINUTES),
            }],
            ..Usage::default()
        }),
        error_class: None,
        next_poll: Some(1_900_000_900),
    }
}

fn host(name: &str, key: u8) -> HostRow {
    HostRow {
        name: HostName::new(name).unwrap(),
        noise_pub: [key; 32],
        admin: false,
        policy: HostPolicy::default(),
        enrolled_at: 1_900_000_000,
        last_seen: None,
        rev: None,
    }
}

/// Upsert keys by (kind, label): same id on update, fresh id otherwise;
/// new accounts start `needs_login`; `set_state` sticks.
pub fn accounts_upsert_and_state<S: Subject>(subject: &S) {
    let store = subject.open();
    assert!(
        store.accounts().unwrap().is_empty(),
        "fresh store not empty"
    );
    let a = store.upsert_account(&spec("work")).unwrap();
    let b = store.upsert_account(&spec("home")).unwrap();
    assert_ne!(a, b, "two labels share an id");
    let mut updated = spec("work");
    updated.identity = Some(IdentityHash::new("sha256:synthetic").unwrap());
    updated.reserved = true;
    assert_eq!(
        store.upsert_account(&updated).unwrap(),
        a,
        "upsert moved id"
    );
    let other_kind = AccountSpec {
        kind: KindId::new("fake-2").unwrap(),
        ..spec("work")
    };
    let c = store.upsert_account(&other_kind).unwrap();
    assert_ne!(c, a, "same label of another kind shares an id");

    let rows = store.accounts().unwrap();
    assert_eq!(rows.len(), 3);
    let row = rows.iter().find(|r| r.id == a).unwrap();
    assert_eq!(row.label, "work");
    assert_eq!(row.identity, updated.identity);
    assert!(row.reserved);
    assert_eq!(row.state, AccountState::NeedsLogin, "new account state");
    assert_eq!(row.account().id, a);

    for state in AccountState::ALL {
        store.set_state(a.clone(), state).unwrap();
        let rows = store.accounts().unwrap();
        assert_eq!(rows.iter().find(|r| r.id == a).unwrap().state, state);
        assert_eq!(AccountState::parse(state.as_str()).unwrap(), state);
    }
    // An update keeps the state.
    store.upsert_account(&spec("work")).unwrap();
    let rows = store.accounts().unwrap();
    let row = rows.iter().find(|r| r.id == a).unwrap();
    assert_eq!(row.state, AccountState::Disabled, "upsert reset state");
    assert!(!row.reserved);
}

/// Labels are user text, but never empty, huge or control characters.
pub fn labels_are_checked<S: Subject>(subject: &S) {
    let store = subject.open();
    for bad in [String::new(), "a\nb".into(), "x".repeat(129)] {
        assert_eq!(
            store.upsert_account(&spec(&bad)),
            Err(Error::Invalid("invalid-label"))
        );
    }
    assert!(store.accounts().unwrap().is_empty());
    assert!(store.upsert_account(&spec("Work Laptop é")).is_ok());
}

/// Every per-account call on an unknown id is `NotFound`.
pub fn unknown_accounts_are_not_found<S: Subject>(subject: &S) {
    let store = subject.open();
    let id = missing();
    assert_eq!(
        store.set_state(id.clone(), AccountState::Active),
        Err(Error::NotFound)
    );
    assert_eq!(store.secret(id.clone()).err(), Some(Error::NotFound));
    assert_eq!(
        store.put_secret(id.clone(), Generation::NONE, &secret(1)),
        Err(Error::NotFound)
    );
    assert_eq!(
        store.put_usage(id.clone(), &reading(&id, 1.0)),
        Err(Error::NotFound)
    );
    let block = Block {
        account: id,
        reason: code("limit"),
        until: None,
        since: 1,
    };
    assert_eq!(store.put_blocks(&[block]), Err(Error::NotFound));
}

/// Generations start at NONE, each put stores expect + 1, and a stale
/// expectation is a conflict that stores nothing.
pub fn secret_generations_and_cas<S: Subject>(subject: &S) {
    let store = subject.open();
    let a = store.upsert_account(&spec("a")).unwrap();
    assert_eq!(store.secret(a.clone()).unwrap(), None);
    assert_eq!(
        store.put_secret(a.clone(), Generation(1), &secret(0)),
        Err(Error::Conflict {
            current: Generation::NONE
        })
    );
    let g1 = store
        .put_secret(a.clone(), Generation::NONE, &secret(1))
        .unwrap();
    assert_eq!(g1, Generation(1));
    assert_eq!(store.secret(a.clone()).unwrap(), Some((g1, secret(1))));
    assert_eq!(
        store.put_secret(a.clone(), Generation::NONE, &secret(9)),
        Err(Error::Conflict { current: g1 })
    );
    let g2 = store.put_secret(a.clone(), g1, &secret(2)).unwrap();
    assert_eq!(g2, Generation(2));
    assert_eq!(
        store.put_secret(a.clone(), g1, &secret(9)),
        Err(Error::Conflict { current: g2 })
    );
    assert_eq!(store.secret(a.clone()).unwrap(), Some((g2, secret(2))));
    // Generations are per account.
    let b = store.upsert_account(&spec("b")).unwrap();
    assert_eq!(store.secret(b.clone()).unwrap(), None);
    assert_eq!(
        store.put_secret(b.clone(), Generation::NONE, &secret(3)),
        Ok(Generation(1))
    );
    // The stored row holds ciphertext only.
    let row = subject.sealed(&a).expect("sealed row");
    assert_eq!(row.generation, g2);
    assert_eq!(row.key_id, test_key().id());
    let plain = secret(2);
    assert!(
        !row.ciphertext
            .windows(plain.len())
            .any(|w| w == plain.expose()),
        "plaintext stored"
    );
}

/// Many writers racing on one generation, each through its own handle:
/// exactly one wins; the rest see the winner's generation.
pub fn cas_is_atomic_under_contention<S: Subject>(subject: &S) {
    const WRITERS: usize = 8;
    let setup = subject.open();
    let a = setup.upsert_account(&spec("raced")).unwrap();
    let g1 = setup
        .put_secret(a.clone(), Generation::NONE, &secret(0))
        .unwrap();
    let barrier = Arc::new(Barrier::new(WRITERS));
    let handles: Vec<_> = (0..WRITERS)
        .map(|n| {
            let store = subject.open();
            let (a, barrier) = (a.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                (n, store.put_secret(a, g1, &secret(100 + n as u64)))
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let winners: Vec<_> = results.iter().filter(|(_, r)| r.is_ok()).collect();
    assert_eq!(winners.len(), 1, "CAS let {} writers win", winners.len());
    let g2 = Generation(2);
    for (_, r) in &results {
        assert!(matches!(r, Ok(g) if *g == g2) || *r == Err(Error::Conflict { current: g2 }));
    }
    let winner = winners[0].0 as u64;
    assert_eq!(
        setup.secret(a).unwrap(),
        Some((g2, secret(100 + winner))),
        "stored secret is not the winner's"
    );
}

/// Accounts, secrets, usage, settings, hosts, events and blocks survive a
/// new handle (a restart).
pub fn data_survives_reopen<S: Subject>(subject: &S) {
    let a;
    {
        let store = subject.open();
        a = store.upsert_account(&spec("kept")).unwrap();
        store.set_state(a.clone(), AccountState::Active).unwrap();
        store
            .put_secret(a.clone(), Generation::NONE, &secret(7))
            .unwrap();
        store.put_usage(a.clone(), &reading(&a, 12.5)).unwrap();
        let mut settings = Settings::default();
        settings.set("interval_s", serde_json::json!(900)).unwrap();
        store.put_settings(&settings).unwrap();
        store.put_host(&host("dev-1", 1)).unwrap();
        store.record(&event(1, Some(&a))).unwrap();
        store
            .put_blocks(&[Block {
                account: a.clone(),
                reason: code("limit"),
                until: Some(1_900_100_000),
                since: 1_900_000_000,
            }])
            .unwrap();
    }
    let store = subject.open();
    let rows = store.accounts().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, AccountState::Active);
    assert_eq!(
        store.secret(a.clone()).unwrap(),
        Some((Generation(1), secret(7)))
    );
    let usage = store.usage().unwrap();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].body, reading(&a, 12.5).body);
    assert_eq!(
        store.settings().unwrap().get("interval_s"),
        Some(&serde_json::json!(900))
    );
    assert_eq!(store.hosts().unwrap(), vec![host("dev-1", 1)]);
    assert_eq!(store.events(10).unwrap(), vec![event(1, Some(&a))]);
    assert_eq!(store.blocks().unwrap().len(), 1);
}

/// A sealed secret is bound to its account and generation: moved to
/// another account, relabelled with another generation, or flipped, it
/// fails to open (`secret-auth`) instead of yielding a login.
pub fn crypto_binds_account_and_generation<S: Subject>(subject: &S) {
    let store = subject.open();
    let a = store.upsert_account(&spec("a")).unwrap();
    let b = store.upsert_account(&spec("b")).unwrap();
    store
        .put_secret(a.clone(), Generation::NONE, &secret(1))
        .unwrap();
    store
        .put_secret(b.clone(), Generation::NONE, &secret(2))
        .unwrap();
    let row_a1 = subject.sealed(&a).unwrap();
    let row_b1 = subject.sealed(&b).unwrap();
    let auth = Some(Error::Crypto("secret-auth"));

    // Swap ciphertexts between accounts (same generation).
    subject.put_sealed(&a, &row_b1);
    subject.put_sealed(&b, &row_a1);
    assert_eq!(store.secret(a.clone()).err(), auth, "swapped onto a");
    assert_eq!(store.secret(b.clone()).err(), auth, "swapped onto b");
    subject.put_sealed(&a, &row_a1);
    subject.put_sealed(&b, &row_b1);
    assert_eq!(store.secret(a.clone()).unwrap().unwrap().1, secret(1));

    // An old generation's ciphertext relabelled as the current one.
    store
        .put_secret(a.clone(), Generation(1), &secret(3))
        .unwrap();
    let relabelled = SealedRow {
        generation: Generation(2),
        ..row_a1.clone()
    };
    subject.put_sealed(&a, &relabelled);
    assert_eq!(store.secret(a.clone()).err(), auth, "generation relabel");
    // ... and the current ciphertext relabelled as another generation.
    let row_a2 = {
        subject.put_sealed(&a, &row_a1);
        store
            .put_secret(a.clone(), Generation(1), &secret(3))
            .unwrap();
        subject.sealed(&a).unwrap()
    };
    subject.put_sealed(
        &a,
        &SealedRow {
            generation: Generation(3),
            ..row_a2.clone()
        },
    );
    assert_eq!(store.secret(a.clone()).err(), auth, "generation bump");

    // Flipped bits anywhere in the ciphertext or nonce.
    for at in [0, row_a2.ciphertext.len() / 2, row_a2.ciphertext.len() - 1] {
        let mut bad = row_a2.clone();
        bad.ciphertext[at] ^= 1;
        subject.put_sealed(&a, &bad);
        assert_eq!(store.secret(a.clone()).err(), auth, "flip at {at}");
    }
    let mut bad = row_a2.clone();
    bad.nonce[0] ^= 1;
    subject.put_sealed(&a, &bad);
    assert_eq!(store.secret(a.clone()).err(), auth, "nonce flip");

    subject.put_sealed(&a, &row_a2);
    assert_eq!(
        store.secret(a).unwrap(),
        Some((Generation(2), secret(3))),
        "restored row no longer opens"
    );
}

/// Secrets sealed under one key do not open under another.
pub fn wrong_key_fails_closed<S: Subject>(subject: &S) {
    let store = subject.open();
    let a = store.upsert_account(&spec("a")).unwrap();
    store
        .put_secret(a.clone(), Generation::NONE, &secret(1))
        .unwrap();
    let other = subject.open_with_key(other_key());
    assert_eq!(
        other.secret(a.clone()).err(),
        Some(Error::Crypto("key-mismatch"))
    );
    // Its generation is still visible to CAS, and a write under the new
    // key replaces the row.
    assert_eq!(
        other.put_secret(a.clone(), Generation(1), &secret(2)),
        Ok(Generation(2))
    );
    assert_eq!(
        other.secret(a.clone()).unwrap(),
        Some((Generation(2), secret(2)))
    );
    assert_eq!(store.secret(a).err(), Some(Error::Crypto("key-mismatch")));
}

/// One usage row per account; the store numbers versions 1, 2, ...;
/// readings must match their account and pass the parser contract.
pub fn usage_versions<S: Subject>(subject: &S) {
    let store = subject.open();
    let a = store.upsert_account(&spec("a")).unwrap();
    let b = store.upsert_account(&spec("b")).unwrap();
    assert!(store.usage().unwrap().is_empty());
    let mut first = reading(&a, 10.0);
    first.version = 77;
    store.put_usage(a.clone(), &first).unwrap();
    store.put_usage(a.clone(), &reading(&a, 20.0)).unwrap();
    let failed = UsageRow {
        observed_at: None,
        body: None,
        error_class: Some(ReadError::Timeout),
        ..reading(&b, 0.0)
    };
    store.put_usage(b.clone(), &failed).unwrap();
    let rows = store.usage().unwrap();
    assert_eq!(rows.len(), 2);
    let row_a = rows.iter().find(|r| r.account == a).unwrap();
    assert_eq!(row_a.version, 2, "versions are store-assigned");
    assert_eq!(row_a.body, reading(&a, 20.0).body);
    let row_b = rows.iter().find(|r| r.account == b).unwrap();
    assert_eq!(row_b.version, 1);
    assert_eq!(row_b.error_class, Some(ReadError::Timeout));
    assert_eq!(row_b.body, None);

    assert_eq!(
        store.put_usage(a.clone(), &reading(&b, 1.0)),
        Err(Error::Invalid("invalid-usage-account"))
    );
    assert_eq!(
        store.put_usage(a.clone(), &reading(&a, 101.0)),
        Err(Error::Invalid("invalid-usage"))
    );
    let rows = store.usage().unwrap();
    assert_eq!(rows.iter().find(|r| r.account == a).unwrap().version, 2);
}

/// `put_settings` replaces the whole map.
pub fn settings_replace<S: Subject>(subject: &S) {
    let store = subject.open();
    assert_eq!(store.settings().unwrap(), Settings::default());
    let mut s = Settings::default();
    s.set("interval_s", serde_json::json!(900)).unwrap();
    s.set("auto.fake.threshold", serde_json::json!({"percent": 90}))
        .unwrap();
    store.put_settings(&s).unwrap();
    assert_eq!(store.settings().unwrap(), s);
    let mut t = Settings::default();
    t.set("interval_s", serde_json::json!(600)).unwrap();
    store.put_settings(&t).unwrap();
    assert_eq!(store.settings().unwrap(), t, "settings were merged");
    assert_eq!(
        Settings::default().set("Free text", serde_json::json!(1)),
        Err(Error::Invalid("invalid-code"))
    );
}

/// Hosts are keyed by name; `put_host` inserts or replaces.
pub fn hosts_upsert<S: Subject>(subject: &S) {
    let store = subject.open();
    assert!(store.hosts().unwrap().is_empty());
    store.put_host(&host("dev-1", 1)).unwrap();
    store.put_host(&host("dev-2", 2)).unwrap();
    let mut changed = host("dev-1", 3);
    changed.admin = true;
    changed.policy = HostPolicy {
        allow: vec!["fake:*".into()],
        deny: vec!["fake:held".into()],
    };
    changed.last_seen = Some(1_900_000_500);
    changed.rev = Some(code("0.2.2"));
    store.put_host(&changed).unwrap();
    let mut hosts = store.hosts().unwrap();
    hosts.sort_by(|x, y| x.name.cmp(&y.name));
    assert_eq!(hosts, vec![changed, host("dev-2", 2)]);
    let mut bad = host("dev-3", 4);
    bad.policy.allow.push("a\u{7}".into());
    assert_eq!(store.put_host(&bad), Err(Error::Invalid("invalid-policy")));
}

fn event(n: u64, account: Option<&AccountId>) -> Event {
    Event {
        at: 1_900_000_000 + n,
        account: account.cloned(),
        host: Some(HostName::new("dev-1").unwrap()),
        kind: code("harvest"),
        code: Some(code("rotated")),
    }
}

/// The audit log keeps the newest `event_cap` events, oldest first.
pub fn events_are_capped<S: Subject>(subject: &S) {
    let store = subject.open();
    let cap = subject.event_cap();
    assert!(cap >= 2, "use a small cap for the suite");
    assert!(store.events(10).unwrap().is_empty());
    let total = cap as u64 + 5;
    for n in 0..total {
        store.record(&event(n, None)).unwrap();
    }
    let all = store.events(usize::MAX).unwrap();
    assert_eq!(all.len(), cap, "log not capped");
    assert_eq!(
        all[0],
        event(total - cap as u64, None),
        "oldest not dropped"
    );
    assert_eq!(all[cap - 1], event(total - 1, None));
    let last2 = store.events(2).unwrap();
    assert_eq!(last2, vec![event(total - 2, None), event(total - 1, None)]);
    assert!(Code::new("Rate limited: 5h").is_err(), "free text accepted");
}

/// `put_blocks` replaces the whole set; one block per account.
pub fn blocks_replace<S: Subject>(subject: &S) {
    let store = subject.open();
    let a = store.upsert_account(&spec("a")).unwrap();
    let b = store.upsert_account(&spec("b")).unwrap();
    assert!(store.blocks().unwrap().is_empty());
    let block = |id: &AccountId, until| Block {
        account: id.clone(),
        reason: code("limit"),
        until,
        since: 1_900_000_000,
    };
    store
        .put_blocks(&[block(&a, Some(1_900_100_000)), block(&b, None)])
        .unwrap();
    let mut got = store.blocks().unwrap();
    got.sort_by(|x, y| x.account.cmp(&y.account));
    let mut want = vec![block(&a, Some(1_900_100_000)), block(&b, None)];
    want.sort_by(|x, y| x.account.cmp(&y.account));
    assert_eq!(got, want);
    store.put_blocks(&[block(&b, None)]).unwrap();
    assert_eq!(
        store.blocks().unwrap(),
        vec![block(&b, None)],
        "not replaced"
    );
    assert_eq!(
        store.put_blocks(&[block(&a, None), block(&a, Some(1))]),
        Err(Error::Invalid("invalid-blocks-duplicate"))
    );
    assert_eq!(store.blocks().unwrap(), vec![block(&b, None)]);
    store.put_blocks(&[]).unwrap();
    assert!(store.blocks().unwrap().is_empty());
}

/// One daemon lease at a time, across handles; released on drop.
pub fn lease_is_a_singleton<S: Subject>(subject: &S) {
    let first = subject.open();
    let second = subject.open();
    let mut lease = first.lease_daemon("hub-1").unwrap();
    assert_eq!(lease.host().as_str(), "hub-1");
    assert_eq!(lease.pid(), std::process::id());
    lease.heartbeat().unwrap();
    assert_eq!(second.lease_daemon("hub-2").err(), Some(Error::LeaseHeld));
    assert_eq!(first.lease_daemon("hub-1").err(), Some(Error::LeaseHeld));
    drop(lease);
    let again = second.lease_daemon("hub-2").unwrap();
    assert_eq!(again.host().as_str(), "hub-2");
    assert_eq!(first.lease_daemon("hub-1").err(), Some(Error::LeaseHeld));
    drop(again);
    assert_eq!(
        first.lease_daemon("bad host").err(),
        Some(Error::Invalid("invalid-host"))
    );
}
