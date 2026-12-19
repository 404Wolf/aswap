use super::*;
use std::os::unix::fs::PermissionsExt;

/// Bytes 0..32 in hex: a synthetic key.
fn hex_key() -> String {
    hex(&(0u8..32).collect::<Vec<_>>())
}

fn key() -> MasterKey {
    MasterKey::from_text(&hex_key()).unwrap()
}

fn id(text: &str) -> AccountId {
    AccountId::new(text).unwrap()
}

fn write_key(dir: &Path, name: &str, contents: &[u8], mode: u32) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, contents).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    path
}

#[test]
fn round_trip_with_fresh_nonces() {
    let key = key();
    let account = id("a1");
    let secret = Secret::new(b"synthetic-access-token".to_vec());
    let a = key.seal(&account, Generation(1), &secret, 5).unwrap();
    let b = key.seal(&account, Generation(1), &secret, 5).unwrap();
    assert_ne!(a.nonce, b.nonce, "every seal draws a fresh nonce");
    assert_ne!(a.ciphertext, b.ciphertext);
    assert!(
        !a.ciphertext.windows(9).any(|w| w == b"synthetic"),
        "ciphertext must not contain the plaintext"
    );
    assert_eq!(a.key_id, key.id());
    assert_eq!(a.harvested_at, 5);
    assert_eq!(key.open(&account, &a).unwrap(), secret);
    assert_eq!(key.open(&account, &b).unwrap(), secret);
}

#[test]
fn tampering_is_rejected() {
    let key = key();
    let account = id("a1");
    let sealed = key
        .seal(
            &account,
            Generation(3),
            &Secret::new(b"synthetic".to_vec()),
            0,
        )
        .unwrap();
    for index in 0..sealed.ciphertext.len() {
        let mut bad = sealed.clone();
        bad.ciphertext[index] ^= 0x01;
        assert_eq!(
            key.open(&account, &bad).unwrap_err(),
            Error::Crypto("secret-auth"),
            "flip at {index} accepted"
        );
    }
    let mut bad_nonce = sealed.clone();
    bad_nonce.nonce[0] ^= 0x80;
    assert!(key.open(&account, &bad_nonce).is_err());
    let mut truncated = sealed.clone();
    truncated.ciphertext.pop();
    assert!(key.open(&account, &truncated).is_err());
}

#[test]
fn a_secret_cannot_move_to_another_account_or_generation() {
    let key = key();
    let sealed = key
        .seal(&id("a1"), Generation(2), &Secret::new(b"x".to_vec()), 0)
        .unwrap();
    assert!(key.open(&id("a2"), &sealed).is_err());
    for generation in [Generation(1), Generation(3), Generation::NONE] {
        let moved = SealedRow {
            generation,
            ..sealed.clone()
        };
        assert!(key.open(&id("a1"), &moved).is_err(), "{generation}");
    }
    assert_eq!(aad(&id("a1"), Generation(2)), b"aswap-store-v1|a1|secret|2");
}

#[test]
fn wrong_key_is_rejected() {
    let account = id("a1");
    let sealed = key()
        .seal(&account, Generation(1), &Secret::new(b"s".to_vec()), 0)
        .unwrap();
    let other = MasterKey::from_bytes(&[7u8; KEY_LEN]).unwrap();
    assert_ne!(other.id(), key().id());
    assert_eq!(
        other.open(&account, &sealed).unwrap_err(),
        Error::Crypto("key-mismatch")
    );
    // A forged key id does not let the wrong key open it.
    let forged = SealedRow {
        key_id: other.id().into(),
        ..sealed
    };
    assert_eq!(
        other.open(&account, &forged).unwrap_err(),
        Error::Crypto("secret-auth")
    );
}

#[test]
fn key_text_formats() {
    let raw: Vec<u8> = (0u8..32).collect();
    let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
    assert_eq!(
        MasterKey::from_text(&format!("{b64}\n")).unwrap().id(),
        key().id()
    );
    assert_eq!(
        MasterKey::from_text(&hex_key().to_uppercase())
            .unwrap()
            .id(),
        key().id()
    );
    let hex_key = hex_key();
    for bad in ["", "abc", &hex_key[..62], "zz", &format!("{hex_key}00")] {
        assert_eq!(MasterKey::from_text(bad).err(), Some(FORMAT), "{bad:?}");
    }
    assert!(MasterKey::from_bytes(&[0u8; 16]).is_err());
}

#[test]
fn key_files_must_be_private() {
    let dir = tempfile::tempdir().unwrap();
    let text = hex_key();
    let ok = write_key(dir.path(), "ok", format!("{text}\n").as_bytes(), 0o600);
    assert_eq!(MasterKey::from_file(&ok).unwrap().id(), key().id());
    let ro = write_key(dir.path(), "ro", text.as_bytes(), 0o400);
    assert!(MasterKey::from_file(&ro).is_ok());
    let raw = write_key(dir.path(), "raw", &(0u8..32).collect::<Vec<_>>(), 0o600);
    assert_eq!(MasterKey::from_file(&raw).unwrap().id(), key().id());
    for (name, mode) in [("g", 0o640), ("w", 0o644), ("x", 0o700), ("o", 0o604)] {
        let loose = write_key(dir.path(), name, text.as_bytes(), mode);
        assert_eq!(
            MasterKey::from_file(&loose).err(),
            Some(Error::Crypto("key-file-mode")),
            "{mode:o}"
        );
    }
    assert_eq!(
        MasterKey::from_file(&dir.path().join("missing")).err(),
        Some(UNREADABLE)
    );
    assert_eq!(
        MasterKey::from_file(Path::new("relative/key")).err(),
        Some(Error::Crypto("key-file-path"))
    );
    assert_eq!(
        MasterKey::from_file(dir.path()).err(),
        Some(Error::Crypto("key-file-type"))
    );
    let garbage = write_key(dir.path(), "garbage", b"not a key at all", 0o600);
    assert_eq!(MasterKey::from_file(&garbage).err(), Some(FORMAT));
    let big = write_key(dir.path(), "big", &[b'a'; 5000], 0o600);
    assert_eq!(
        MasterKey::from_file(&big).err(),
        Some(Error::Crypto("key-file-size"))
    );
    // A sops-nix style symlink to a private file is followed and checked.
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&ok, &link).unwrap();
    assert!(MasterKey::from_file(&link).is_ok());
    let loose_target = write_key(dir.path(), "loose", text.as_bytes(), 0o644);
    let loose_link = dir.path().join("loose-link");
    std::os::unix::fs::symlink(&loose_target, &loose_link).unwrap();
    assert!(MasterKey::from_file(&loose_link).is_err());
}
