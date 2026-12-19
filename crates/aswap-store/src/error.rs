//! Store errors: fixed codes only.
//!
//! No error carries a path, a value, a token or provider output: the
//! `Display` of every error is its code.
use crate::Generation;
use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// No such account.
    NotFound,
    /// `put_secret`'s expected generation is not the stored one.
    Conflict { current: Generation },
    /// Another process holds the daemon lease.
    LeaseHeld,
    /// An input broke a rule; the payload is `invalid-<field>`.
    Invalid(&'static str),
    /// A stored secret could not be opened, or a key could not be loaded;
    /// the payload is a fixed code (see [`crate::crypto`]).
    Crypto(&'static str),
    /// The store was written by a newer schema.
    NewerSchema,
    /// The store's contents do not parse.
    Corrupt,
    /// The store directory or a file is readable by others.
    Permissions,
    /// An I/O error, by kind only.
    Io(std::io::ErrorKind),
}

impl Error {
    /// The fixed code of this error.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound => "not-found",
            Self::Conflict { .. } => "generation-conflict",
            Self::LeaseHeld => "lease-held",
            Self::Invalid(field) => field,
            Self::Crypto(code) => code,
            Self::NewerSchema => "newer-schema",
            Self::Corrupt => "store-corrupt",
            Self::Permissions => "store-permissions",
            Self::Io(_) => "store-io",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(kind) => write!(f, "store-io ({kind})"),
            _ => f.write_str(self.code()),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.kind())
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
