//! Encryption at rest for credential blobs kept outside the local store.
//!
//! Every credential blob written to a remote backend (Postgres) is sealed
//! with AES-256-GCM under a 256-bit storage key that never enters the
//! database. Each blob carries a fresh random 96-bit nonce, the key id it was
//! sealed under, and is bound by its AAD to the exact record it belongs to
//! (`namespace`, `provider:label`, file name), so a row copied onto another
//! account, file or namespace fails to open instead of installing someone
//! else's login. Database backups therefore hold only ciphertext.
//!
//! The key comes from a private file (raw 32 bytes, 64 hex digits, or
//! base64; a trailing newline is ignored, so sops-nix secrets work as-is)
//! or, for tests and one-off use, from `ASWAP_STORAGE_KEY`. Loading fails
//! closed: a missing, unreadable, malformed or group/world-accessible key
//! is an error, never a silent fallback to plaintext.
use crate::{Error, Result};
use base64::Engine;
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey},
    digest,
    rand::{SecureRandom, SystemRandom},
};
use std::{os::unix::fs::MetadataExt, path::Path};

/// Length of the storage key in bytes (AES-256).
pub const KEY_LEN: usize = 32;
/// Current AAD/envelope version; bump with any change to [`aad`].
const ENVELOPE: &str = "aswap-storage-v1";
/// The largest key file accepted (base64 of 32 bytes plus whitespace fits
/// comfortably; anything bigger is not a key).
const MAX_KEY_FILE: u64 = 4096;

/// Environment variable naming the key file.
pub const KEY_FILE_ENV: &str = "ASWAP_STORAGE_KEY_FILE";
/// Environment variable holding the key itself (hex or base64).
pub const KEY_ENV: &str = "ASWAP_STORAGE_KEY";

/// A loaded storage key. Deliberately neither `Debug`, `Clone` nor
/// `Serialize`: key bytes never reach logs, JSON or error messages.
pub struct StorageKey {
    key: LessSafeKey,
    id: String,
}

/// One sealed credential blob as stored remotely.
pub struct Sealed {
    pub key_id: String,
    pub nonce: [u8; NONCE_LEN],
    /// Ciphertext followed by the 16-byte GCM tag.
    pub ciphertext: Vec<u8>,
}

impl StorageKey {
    /// Build a key from exactly 32 secret bytes.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != KEY_LEN {
            return Err(Error("storage key must be exactly 256 bits"));
        }
        let unbound = UnboundKey::new(&AES_256_GCM, bytes)
            .map_err(|_| Error("storage key must be exactly 256 bits"))?;
        // A short public fingerprint, so a row sealed under another key is
        // reported as such instead of as tampering.
        let mut context = digest::Context::new(&digest::SHA256);
        context.update(b"aswap-storage-key-id-v1\0");
        context.update(bytes);
        let id = hex(&context.finish().as_ref()[..8]);
        Ok(Self {
            key: LessSafeKey::new(unbound),
            id,
        })
    }

    /// Parse key text: 64 hex digits or base64 of 32 bytes, surrounding
    /// whitespace ignored.
    pub fn from_text(text: &str) -> Result<Self> {
        let text = text.trim();
        if text.len() == 2 * KEY_LEN && text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Self::from_bytes(&unhex(text)?);
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(text)
            .map_err(|_| Error("storage key must be 64 hex digits or base64 of 32 bytes"))?;
        Self::from_bytes(&bytes)
    }

    /// Load the key from a private file. The file (after following a
    /// sops-nix style symlink) must be a regular file owned by this user
    /// with no group or other permission bits (0600 or stricter).
    pub fn from_file(path: &Path) -> Result<Self> {
        if !path.is_absolute() {
            return Err(Error("storage key file must be an absolute path"));
        }
        let metadata = std::fs::metadata(path)
            .map_err(|_| Error("storage key file is missing or unreadable"))?;
        check_key_metadata(&metadata)?;
        let file = std::fs::File::open(path)
            .map_err(|_| Error("storage key file is missing or unreadable"))?;
        // Re-check through the descriptor: the path may have been swapped.
        check_key_metadata(
            &file
                .metadata()
                .map_err(|_| Error("storage key file is missing or unreadable"))?,
        )?;
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(
            &mut std::io::Read::take(&file, MAX_KEY_FILE + 1),
            &mut bytes,
        )
        .map_err(|_| Error("storage key file is missing or unreadable"))?;
        if bytes.len() as u64 > MAX_KEY_FILE {
            return Err(Error("storage key file is too large"));
        }
        if bytes.len() == KEY_LEN {
            // Raw binary key (e.g. `head -c32 /dev/urandom`). A 32-byte
            // text key cannot be valid hex (64) or base64 (44), so this is
            // unambiguous.
            return Self::from_bytes(&bytes);
        }
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| Error("storage key must be 64 hex digits or base64 of 32 bytes"))?;
        Self::from_text(text)
    }

    /// The key's public fingerprint, stored beside every sealed blob.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Seal `plaintext` for the record named by `aad` with a fresh nonce.
    pub fn seal(&self, aad: &[u8], plaintext: &[u8]) -> Result<Sealed> {
        let mut nonce = [0u8; NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| Error("cannot generate an encryption nonce"))?;
        let mut ciphertext = plaintext.to_vec();
        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(aad),
                &mut ciphertext,
            )
            .map_err(|_| Error("cannot encrypt credential"))?;
        Ok(Sealed {
            key_id: self.id.clone(),
            nonce,
            ciphertext,
        })
    }

    /// Open a sealed blob. Any mismatch (other key, other record, a flipped
    /// bit anywhere) is an error; nothing partial is ever returned.
    pub fn open(&self, aad: &[u8], sealed: &Sealed) -> Result<Vec<u8>> {
        if sealed.key_id != self.id {
            return Err(Error(
                "stored credential was encrypted with a different storage key",
            ));
        }
        let mut buffer = sealed.ciphertext.clone();
        let plaintext = self
            .key
            .open_in_place(
                Nonce::assume_unique_for_key(sealed.nonce),
                Aad::from(aad),
                &mut buffer,
            )
            .map_err(|_| Error("stored credential failed authentication; refusing it"))?;
        Ok(plaintext.to_vec())
    }
}

/// Where the storage key comes from, in precedence order.
pub enum KeySource<'a> {
    File(&'a Path),
    Text(String),
}

/// Resolve the key: an explicit path (CLI), then `ASWAP_STORAGE_KEY_FILE`,
/// then `ASWAP_STORAGE_KEY`, then the configured `key_file`.
pub fn resolve_key(explicit: Option<&Path>, configured: Option<&Path>) -> Result<StorageKey> {
    if let Some(path) = explicit {
        return StorageKey::from_file(path);
    }
    if let Some(path) = std::env::var_os(KEY_FILE_ENV).filter(|v| !v.is_empty()) {
        return StorageKey::from_file(Path::new(&path));
    }
    if let Some(text) = std::env::var_os(KEY_ENV).filter(|v| !v.is_empty()) {
        let text = text
            .into_string()
            .map_err(|_| Error("storage key must be 64 hex digits or base64 of 32 bytes"))?;
        return StorageKey::from_text(&text);
    }
    match configured {
        Some(path) => StorageKey::from_file(path),
        None => Err(Error(
            "postgres storage requires an encryption key: set [storage] key_file, ASWAP_STORAGE_KEY_FILE or ASWAP_STORAGE_KEY",
        )),
    }
}

fn check_key_metadata(metadata: &std::fs::Metadata) -> Result<()> {
    if !metadata.is_file() {
        return Err(Error("storage key file must be a regular file"));
    }
    // Only owner read/write may be set: 0600, 0400 and 0200 pass; any
    // execute, group or other bit (0700, 0640, 0604, ...) fails closed.
    if metadata.mode() & 0o177 != 0 {
        return Err(Error(
            "storage key file permissions are too open; require 0600 or stricter",
        ));
    }
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    if metadata.uid() != uid {
        return Err(Error("storage key file must be owned by the current user"));
    }
    Ok(())
}

/// The additional authenticated data binding a blob to its record.
pub fn aad(namespace: &str, provider: &str, label: &str, file: &str) -> Vec<u8> {
    format!("{ENVELOPE}\0{namespace}\0{provider}:{label}\0{file}").into_bytes()
}

/// Lowercase hex SHA-256 of `bytes`, for integrity verification.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(digest::digest(&digest::SHA256, bytes).as_ref())
}

/// Raw SHA-256 of `bytes`.
pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out.copy_from_slice(digest::digest(&digest::SHA256, bytes).as_ref());
    out
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Result<Vec<u8>> {
    (0..text.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&text[i..i + 2], 16)
                .map_err(|_| Error("storage key must be 64 hex digits or base64 of 32 bytes"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const HEX_KEY: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

    fn key() -> StorageKey {
        StorageKey::from_text(HEX_KEY).unwrap()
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
        let aad = aad("main", "claude", "work", ".credentials.json");
        let plaintext = br#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#;
        let a = key.seal(&aad, plaintext).unwrap();
        let b = key.seal(&aad, plaintext).unwrap();
        assert_ne!(a.nonce, b.nonce, "every seal draws a fresh nonce");
        assert_ne!(a.ciphertext, b.ciphertext);
        assert!(
            !a.ciphertext
                .windows(b"synthetic".len())
                .any(|w| w == b"synthetic"),
            "ciphertext must not contain the plaintext"
        );
        assert_eq!(a.key_id, key.id());
        assert_eq!(key.open(&aad, &a).unwrap(), plaintext);
        assert_eq!(key.open(&aad, &b).unwrap(), plaintext);
    }

    #[test]
    fn tampering_is_rejected() {
        let key = key();
        let aad = aad("main", "codex", "home", "auth.json");
        let sealed = key.seal(&aad, b"synthetic-auth").unwrap();
        for index in 0..sealed.ciphertext.len() {
            let mut bad = Sealed {
                key_id: sealed.key_id.clone(),
                nonce: sealed.nonce,
                ciphertext: sealed.ciphertext.clone(),
            };
            bad.ciphertext[index] ^= 0x01;
            assert!(key.open(&aad, &bad).is_err(), "flip at {index} accepted");
        }
        let mut bad_nonce = Sealed {
            key_id: sealed.key_id.clone(),
            nonce: sealed.nonce,
            ciphertext: sealed.ciphertext.clone(),
        };
        bad_nonce.nonce[0] ^= 0x80;
        assert!(key.open(&aad, &bad_nonce).is_err());
        let truncated = Sealed {
            key_id: sealed.key_id.clone(),
            nonce: sealed.nonce,
            ciphertext: sealed.ciphertext[..sealed.ciphertext.len() - 1].to_vec(),
        };
        assert!(key.open(&aad, &truncated).is_err());
    }

    #[test]
    fn a_blob_cannot_move_to_another_record() {
        let key = key();
        let sealed = key
            .seal(&aad("main", "claude", "work", ".credentials.json"), b"x")
            .unwrap();
        for other in [
            aad("main", "claude", "home", ".credentials.json"),
            aad("main", "codex", "work", ".credentials.json"),
            aad("main", "claude", "work", ".claude.json"),
            aad("agy", "claude", "work", ".credentials.json"),
        ] {
            assert!(key.open(&other, &sealed).is_err());
        }
    }

    #[test]
    fn wrong_key_is_rejected() {
        let aad = aad("main", "claude", "work", ".credentials.json");
        let sealed = key().seal(&aad, b"synthetic").unwrap();
        let other = StorageKey::from_bytes(&[7u8; KEY_LEN]).unwrap();
        assert_ne!(other.id(), key().id());
        let err = other.open(&aad, &sealed).unwrap_err();
        assert!(err.0.contains("different storage key"), "{err}");
        // Even a forged key id does not let the wrong key open it.
        let forged = Sealed {
            key_id: other.id().into(),
            nonce: sealed.nonce,
            ciphertext: sealed.ciphertext.clone(),
        };
        assert!(other.open(&aad, &forged).is_err());
    }

    #[test]
    fn key_text_formats() {
        let raw: Vec<u8> = (0u8..32).collect();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
        assert_eq!(
            StorageKey::from_text(&format!("{b64}\n")).unwrap().id(),
            key().id()
        );
        assert_eq!(
            StorageKey::from_text(&HEX_KEY.to_uppercase()).unwrap().id(),
            key().id()
        );
        for bad in ["", "abc", &HEX_KEY[..62], "zz", &format!("{HEX_KEY}00")] {
            assert!(StorageKey::from_text(bad).is_err(), "{bad:?} accepted");
        }
        assert!(StorageKey::from_bytes(&[0u8; 16]).is_err());
    }

    #[test]
    fn key_files_must_be_private() {
        let dir = tempfile::tempdir().unwrap();
        let ok = write_key(dir.path(), "ok", format!("{HEX_KEY}\n").as_bytes(), 0o600);
        assert_eq!(StorageKey::from_file(&ok).unwrap().id(), key().id());
        let ro = write_key(dir.path(), "ro", HEX_KEY.as_bytes(), 0o400);
        assert!(StorageKey::from_file(&ro).is_ok());
        let raw = write_key(dir.path(), "raw", &(0u8..32).collect::<Vec<_>>(), 0o600);
        assert_eq!(StorageKey::from_file(&raw).unwrap().id(), key().id());
        for (name, mode) in [("g", 0o640), ("w", 0o644), ("x", 0o700), ("o", 0o604)] {
            let loose = write_key(dir.path(), name, HEX_KEY.as_bytes(), mode);
            let err = StorageKey::from_file(&loose).err().unwrap();
            assert!(err.0.contains("too open"), "{mode:o}: {err}");
        }
        assert!(StorageKey::from_file(&dir.path().join("missing")).is_err());
        assert!(StorageKey::from_file(Path::new("relative/key")).is_err());
        assert!(StorageKey::from_file(dir.path()).is_err());
        let garbage = write_key(dir.path(), "garbage", b"not a key at all", 0o600);
        assert!(StorageKey::from_file(&garbage).is_err());
        // A sops-nix style symlink to a private file is followed and checked.
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&ok, &link).unwrap();
        assert!(StorageKey::from_file(&link).is_ok());
        let loose_target = write_key(dir.path(), "loose", HEX_KEY.as_bytes(), 0o644);
        let loose_link = dir.path().join("loose-link");
        std::os::unix::fs::symlink(&loose_target, &loose_link).unwrap();
        assert!(StorageKey::from_file(&loose_link).is_err());
    }

    #[test]
    fn explicit_key_file_wins() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_key(dir.path(), "k", HEX_KEY.as_bytes(), 0o600);
        assert_eq!(resolve_key(Some(&path), None).unwrap().id(), key().id());
        assert!(resolve_key(Some(&dir.path().join("nope")), Some(&path)).is_err());
    }

    #[test]
    fn digests() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(hex(&sha256(b"")), sha256_hex(b""));
    }
}
