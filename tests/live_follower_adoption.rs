use aswap::{
    provider::Provider,
    store::{Account, Store},
};

fn account(label: &str) -> Account {
    Account {
        provider: Provider::Claude,
        label: label.into(),
    }
}

fn store_with(dir: &tempfile::TempDir, acct: &Account) -> Store {
    let store = Store::open(dir.path().to_path_buf()).unwrap();
    let _lock = store.lock().unwrap();
    let mut state = store.load().unwrap();
    state.accounts.push(acct.clone());
    store.save(&state).unwrap();
    drop(_lock);
    store
}

/// A store with a running session becomes a follower without stopping it.
/// The poll to the synthetic host fails; the role is written regardless.
#[test]
fn a_running_profile_does_not_block_becoming_a_follower() {
    let dir = tempfile::TempDir::new().unwrap();
    let acct = account("running");
    let store = store_with(&dir, &acct);
    let _lease = store.lease(&acct).unwrap();

    if let Err(err) = aswap::coordination::configure(&store, "synthetic-owner") {
        assert_ne!(
            err.0, "stop running profiles before changing refresh ownership",
            "becoming a follower must not wait for idle profiles"
        );
    }
    let settings = aswap::coordination::settings(&store).unwrap();
    assert_eq!(settings.host.as_deref(), Some("synthetic-owner"));
    assert!(!settings.owner);
    assert!(aswap::coordination::follower(&store).unwrap());
}

/// Leaving follower mode still waits for idle profiles: a running session
/// must never be left holding a view while this store starts refreshing.
#[test]
fn a_running_profile_still_blocks_leaving_follower_mode() {
    let dir = tempfile::TempDir::new().unwrap();
    let acct = account("running");
    let store = store_with(&dir, &acct);
    let _ = aswap::coordination::configure(&store, "synthetic-owner");
    assert!(aswap::coordination::follower(&store).unwrap());

    let lease = store.lease(&acct).unwrap();
    assert_eq!(
        aswap::coordination::owner(&store).err().map(|e| e.0),
        Some("stop running profiles before changing refresh ownership")
    );
    assert_eq!(
        aswap::coordination::off(&store).err().map(|e| e.0),
        Some("stop running profiles before changing refresh ownership")
    );
    assert!(aswap::coordination::follower(&store).unwrap());
    drop(lease);
    aswap::coordination::off(&store).unwrap();
    assert!(!aswap::coordination::follower(&store).unwrap());
}

/// An owner still refuses to become a follower.
#[test]
fn an_owner_cannot_become_a_follower() {
    let dir = tempfile::TempDir::new().unwrap();
    let acct = account("idle");
    let store = store_with(&dir, &acct);
    aswap::coordination::owner(&store).unwrap();
    assert_eq!(
        aswap::coordination::configure(&store, "synthetic-owner")
            .err()
            .map(|e| e.0),
        Some("sync: owner-role-conflict; use sync --off before becoming a follower")
    );
    assert!(aswap::coordination::is_owner(&store).unwrap());
}
