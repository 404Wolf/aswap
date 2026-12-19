//! The agent-owned local socket (spec section 7, "Local control plane").
//!
//! One socket per user, `$XDG_RUNTIME_DIR/aswap/agent.sock` (macOS:
//! `$TMPDIR/aswap-<uid>/agent.sock`), 0600 in a 0700 directory. Both ends
//! check that the peer runs as the expected uid (`SO_PEERCRED` /
//! `getpeereid`). The agent runs the [`Server`]; supervisors hold a
//! reconnecting [`Client`]; CLI commands use [`CliRequest`].
mod client;
mod conn;
mod server;
mod sys;

pub use client::{CliRequest, Client, ClientConfig, ClientEvent};
pub use server::{ConnId, Event, Server, ServerConfig};
pub use sys::euid;

use crate::codec::FrameError;
use crate::protocol::Protocol;
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

/// The socket's file name.
pub const SOCKET_NAME: &str = "agent.sock";

/// Why the socket could not be set up. Fixed codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SocketError {
    /// `XDG_RUNTIME_DIR` (macOS: `TMPDIR`) is unset or not absolute.
    NoRuntimeDir,
    /// The socket directory is not a directory owned by this uid.
    UnsafeDir,
    /// Another agent is listening on the socket.
    InUse,
    /// Something other than a socket is at the socket's path.
    NotASocket,
    Io(io::ErrorKind),
}
impl fmt::Display for SocketError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoRuntimeDir => f.write_str("no runtime directory"),
            Self::UnsafeDir => f.write_str("socket directory is not private to this user"),
            Self::InUse => f.write_str("another agent is listening"),
            Self::NotASocket => f.write_str("socket path holds another file"),
            Self::Io(kind) => write!(f, "i/o error: {kind}"),
        }
    }
}
impl std::error::Error for SocketError {}
impl From<io::Error> for SocketError {
    fn from(e: io::Error) -> Self {
        Self::Io(e.kind())
    }
}

/// Why a connection closed (or never opened). Fixed codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseReason {
    /// The peer runs as another uid.
    PeerUid,
    /// The peer runs this other protocol number.
    VersionMismatch(Protocol),
    /// No `Hello` (or greeting) in time.
    HandshakeTimeout,
    /// No reply in time (a CLI request).
    Timeout,
    /// The peer sent a frame over 1 MiB.
    Oversize,
    /// The peer sent something that is not a valid message.
    Malformed,
    /// The peer sent a valid message it may not send (wrong role or run).
    Protocol,
    /// The peer does not read: its output queue overflowed.
    Overflow,
    /// A newer connection took over this connection's run.
    Replaced,
    /// Nothing is listening (the agent is down).
    Unreachable,
    /// The peer closed the connection.
    Closed,
    /// The peer closed the connection inside a frame.
    Truncated,
    Io(io::ErrorKind),
}
impl From<FrameError> for CloseReason {
    fn from(e: FrameError) -> Self {
        match e {
            FrameError::Oversize => Self::Oversize,
            FrameError::Malformed => Self::Malformed,
            FrameError::Closed => Self::Closed,
            FrameError::Truncated => Self::Truncated,
            FrameError::Io(io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => Self::Timeout,
            FrameError::Io(kind) => Self::Io(kind),
        }
    }
}
impl fmt::Display for CloseReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PeerUid => f.write_str("peer runs as another user"),
            Self::VersionMismatch(p) => write!(f, "peer runs protocol {p}"),
            Self::HandshakeTimeout => f.write_str("handshake timed out"),
            Self::Timeout => f.write_str("timed out"),
            Self::Oversize => f.write_str("frame over 1 MiB"),
            Self::Malformed => f.write_str("malformed message"),
            Self::Protocol => f.write_str("message not allowed"),
            Self::Overflow => f.write_str("peer not reading"),
            Self::Replaced => f.write_str("replaced by a newer connection"),
            Self::Unreachable => f.write_str("agent not running"),
            Self::Closed => f.write_str("connection closed"),
            Self::Truncated => f.write_str("connection closed inside a frame"),
            Self::Io(kind) => write!(f, "i/o error: {kind}"),
        }
    }
}

/// The platforms with a socket location.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Linux,
    MacOs,
}
impl Platform {
    pub const CURRENT: Self = if cfg!(target_os = "macos") {
        Self::MacOs
    } else {
        Self::Linux
    };
}

/// The socket path for `uid` on `platform`, from the environment `env`.
pub fn socket_path_for(
    platform: Platform,
    env: impl Fn(&str) -> Option<OsString>,
    uid: u32,
) -> Result<PathBuf, SocketError> {
    let (var, dir) = match platform {
        Platform::Linux => ("XDG_RUNTIME_DIR", PathBuf::from("aswap")),
        Platform::MacOs => ("TMPDIR", PathBuf::from(format!("aswap-{uid}"))),
    };
    let base = env(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or(SocketError::NoRuntimeDir)?;
    Ok(base.join(dir).join(SOCKET_NAME))
}

/// This user's socket path, from the process environment.
pub fn socket_path() -> Result<PathBuf, SocketError> {
    socket_path_for(Platform::CURRENT, |v| std::env::var_os(v), euid())
}

/// Binds the listening socket at `path`: its directory made private
/// (0700), the socket 0600, non-blocking. A stale socket (nothing
/// listening) is replaced; a live one is [`SocketError::InUse`].
pub fn bind(path: &Path) -> Result<UnixListener, SocketError> {
    let dir = path.parent().ok_or(SocketError::UnsafeDir)?;
    sys::private_dir(dir).map_err(|e| match e.kind() {
        io::ErrorKind::PermissionDenied => SocketError::UnsafeDir,
        kind => SocketError::Io(kind),
    })?;
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => match UnixStream::connect(path) {
            Ok(_) => return Err(SocketError::InUse),
            Err(_) => std::fs::remove_file(path)?,
        },
        Ok(_) => return Err(SocketError::NotASocket),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let listener = UnixListener::bind(path)?;
    // The directory is 0700, so the socket's mode before this chmod is
    // never reachable by another user.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |var| {
            pairs
                .iter()
                .find(|(k, _)| k == var)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    fn socket_paths_per_platform() {
        let e = env(&[("XDG_RUNTIME_DIR", "/run/user/1000"), ("TMPDIR", "/var/t/")]);
        assert_eq!(
            socket_path_for(Platform::Linux, &e, 1000).unwrap(),
            Path::new("/run/user/1000/aswap/agent.sock")
        );
        assert_eq!(
            socket_path_for(Platform::MacOs, &e, 501).unwrap(),
            Path::new("/var/t/aswap-501/agent.sock")
        );
        let none = env(&[]);
        assert_eq!(
            socket_path_for(Platform::Linux, &none, 1),
            Err(SocketError::NoRuntimeDir)
        );
        let relative = env(&[("XDG_RUNTIME_DIR", "run")]);
        assert_eq!(
            socket_path_for(Platform::Linux, &relative, 1),
            Err(SocketError::NoRuntimeDir)
        );
    }
}
