//! Secrets at rest: AES-256-GCM under the hub master key.
//!
//! Ported from #59's `storage/crypto.rs`. Every secret is sealed with a
//! fresh random 96-bit nonce, carries the id of the key it was sealed
//! under, and is bound by its AAD to its record: `account|secret|generation`.
//! A ciphertext copied onto another account, or replayed under another
//! generation, fails to open instead of installing someone else's login, so
//! a dump or backup holds no usable token.
//!
//! The key is a private file (raw 32 bytes, 64 hex digits or base64; a
//! trailing newline is ignored, so sops-nix secrets work as-is). Loading
//! fails closed: missing, unreadable, malformed, or group/world-accessible
//! is an error, never a fallback to plaintext.
//!
//! Error codes: `key-format`, `key-file-path`, `key-file-unreadable`,
//! `key-file-type`, `key-file-mode`, `key-file-owner`, `key-file-size`,
//! `key-mismatch` (sealed under another key), `secret-auth` (tampered, or
//! bound to another record), `rng`, `seal`.
use crate::{Error, Generation, Result, SealedRow};
use aswap_core::{AccountId, Secret};
use base64::Engine;
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    digest,
    rand::{SecureRandom, SystemRandom},
};
use std::{os::unix::fs::MetadataExt, path::Path};

/// Length of the master key in bytes (AES-256).
pub const KEY_LEN: usize = 32;
/// Length of a GCM nonce in bytes.
pub const NONCE_LEN: usize = ring::aead::NONCE_LEN;
/// The AAD envelope version; bump with any change to [`aad`].
const ENVELOPE: &str = "aswap-store-v1";
/// The largest key file accepted.
const MAX_KEY_FILE: u64 = 4096;

const FORMAT: Error = Error::Crypto("key-format");
const UNREADABLE: Error = Error::Crypto("key-file-unreadable");

/// The hub master key. Deliberately neither `Debug`, `Clone` nor
/// `Serialize`: key bytes never reach logs, JSON or errors.
pub struct MasterKey {
    key: LessSafeKey,
    id: String,
}

impl MasterKey {
    /// A key from exactly 32 secret bytes.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != KEY_LEN {
            return Err(FORMAT);
        }
        let unbound = UnboundKey::new(&AES_256_GCM, bytes).map_err(|_| FORMAT)?;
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

    /// Key text: 64 hex digits or base64 of 32 bytes, surrounding
    /// whitespace ignored.
    pub fn from_text(text: &str) -> Result<Self> {
        let text = text.trim();
        if text.len() == 2 * KEY_LEN && text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Self::from_bytes(&unhex(text)?);
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(text)
            .map_err(|_| FORMAT)?;
        Self::from_bytes(&bytes)
    }

    /// Loads the key from a private file: after following a (sops-nix
    /// style) symlink, a regular file owned by this user with no group or
    /// other bits (0600 or stricter).
    pub fn from_file(path: &Path) -> Result<Self> {
        if !path.is_absolute() {
            return Err(Error::Crypto("key-file-path"));
        }
        check_key_metadata(&std::fs::metadata(path).map_err(|_| UNREADABLE)?)?;
        let file = std::fs::File::open(path).map_err(|_| UNREADABLE)?;
        // Re-check through the descriptor: the path may have been swapped.
        check_key_metadata(&file.metadata().map_err(|_| UNREADABLE)?)?;
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(
            &mut std::io::Read::take(&file, MAX_KEY_FILE + 1),
            &mut bytes,
        )
        .map_err(|_| UNREADABLE)?;
        if bytes.len() as u64 > MAX_KEY_FILE {
            return Err(Error::Crypto("key-file-size"));
        }
        if bytes.len() == KEY_LEN {
            // A raw binary key. A 32-byte text key cannot be valid hex (64)
            // or base64 (44), so this is unambiguous.
            return Self::from_bytes(&bytes);
        }
        Self::from_text(std::str::from_utf8(&bytes).map_err(|_| FORMAT)?)
    }

    /// The key's public fingerprint, stored beside every sealed secret.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Seals `secret` as `account`'s secret at `generation`, with a fresh
    /// nonce.
    pub fn seal(
        &self,
        account: &AccountId,
        generation: Generation,
        secret: &Secret,
        harvested_at: u64,
    ) -> Result<SealedRow> {
        let mut nonce = [0u8; NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| Error::Crypto("rng"))?;
        let mut ciphertext = secret.expose().to_vec();
        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(aad(account, generation)),
                &mut ciphertext,
            )
            .map_err(|_| Error::Crypto("seal"))?;
        Ok(SealedRow {
            generation,
            key_id: self.id.clone(),
            nonce,
            ciphertext,
            harvested_at,
        })
    }

    /// Opens `account`'s sealed secret. Any mismatch (other key, other
    /// account, other generation, a flipped bit anywhere) is an error;
    /// nothing partial is ever returned.
    pub fn open(&self, account: &AccountId, sealed: &SealedRow) -> Result<Secret> {
        if sealed.key_id != self.id {
            return Err(Error::Crypto("key-mismatch"));
        }
        let mut buffer = sealed.ciphertext.clone();
        let opened = self.key.open_in_place(
            Nonce::assume_unique_for_key(sealed.nonce),
            Aad::from(aad(account, sealed.generation)),
            &mut buffer,
        );
        let len = match opened {
            Ok(plaintext) => plaintext.len(),
            Err(_) => return Err(Error::Crypto("secret-auth")),
        };
        buffer.truncate(len);
        Ok(Secret::new(buffer))
    }
}

fn check_key_metadata(metadata: &std::fs::Metadata) -> Result<()> {
    if !metadata.is_file() {
        return Err(Error::Crypto("key-file-type"));
    }
    // Only owner read/write may be set: 0600, 0400 and 0200 pass; any
    // execute, group or other bit fails closed.
    if metadata.mode() & 0o177 != 0 {
        return Err(Error::Crypto("key-file-mode"));
    }
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    if metadata.uid() != uid {
        return Err(Error::Crypto("key-file-owner"));
    }
    Ok(())
}

/// The additional authenticated data binding a sealed secret to its
/// record: `account|secret|generation` under the envelope version.
pub fn aad(account: &AccountId, generation: Generation) -> Vec<u8> {
    format!("{ENVELOPE}|{account}|secret|{generation}").into_bytes()
}

/// Random bytes from the system generator.
pub(crate) fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0u8; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| Error::Crypto("rng"))?;
    Ok(bytes)
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Result<Vec<u8>> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).map_err(|_| FORMAT))
        .collect()
}

#[cfg(test)]
mod tests;
