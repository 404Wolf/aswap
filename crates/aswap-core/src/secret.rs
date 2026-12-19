//! Credential bytes that never print.
//!
//! A [`Secret`] holds a credential file's bytes (a login, or the
//! access-only form a host receives). It has no `Display` and no `Serialize`,
//! its `Debug` shows only the length, and its bytes are zeroed when dropped.
//! Reading the bytes takes an explicit [`Secret::expose`].
use std::fmt;
use zeroize::Zeroize;

/// Opaque credential bytes. See the module docs.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret(Vec<u8>);

impl Secret {
    pub fn new(bytes: impl Into<Vec<u8>>) -> Self {
        Self(bytes.into())
    }
    /// The bytes. Callers must not log, print or send them anywhere but
    /// where the credential belongs.
    pub fn expose(&self) -> &[u8] {
        &self.0
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<Vec<u8>> for Secret {
    fn from(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Secret(<{} bytes redacted>)", self.0.len())
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_shows_the_bytes() {
        let secret = Secret::new(b"synthetic-token-123".to_vec());
        let shown = format!("{secret:?} {secret:#?}");
        assert!(!shown.contains("synthetic"), "{shown}");
        assert!(shown.contains("19 bytes"), "{shown}");
        assert_eq!(secret.expose(), b"synthetic-token-123");
        assert_eq!(secret.len(), 19);
        assert!(Secret::default().is_empty());
    }
}
