//! The client side of the local socket.
//!
//! [`Client`] is a supervisor's persistent connection: it reconnects on its
//! own, 1 s after a drop and then backing off to 30 s, with an injectable
//! clock for tests. Like the server it is single-threaded and non-blocking:
//! call [`Client::poll`], or poll [`Client::pollfd`] yourself, pass the
//! result to [`Client::process`] and wake by [`Client::next_deadline`].
//!
//! [`CliRequest`] is a CLI command's single blocking request.
use super::conn::{Conn, MAX_QUEUED};
use super::{CloseReason, sys};
use crate::clock::{Clock, SystemClock};
use crate::codec::{FrameError, read_frame, write_frame};
use crate::ids::RequestId;
use crate::local::{AgentReply, AgentRequest, FromAgent, Greeting, Hello, Role, ToAgent};
use crate::protocol::LOCAL_PROTOCOL;
use aswap_core::MonoTime;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct ClientConfig {
    /// This build's revision, sent in `Hello`.
    pub rev: String,
    pub role: Role,
    /// The uid the agent must run as: this process's.
    pub expected_uid: u32,
    /// The wait before the first retry after a drop or failure.
    pub min_backoff: Duration,
    /// The longest wait between retries.
    pub max_backoff: Duration,
    /// No greeting by then and the attempt counts as failed.
    pub handshake_timeout: Duration,
    pub max_queued: usize,
}
impl ClientConfig {
    pub fn new(rev: impl Into<String>, role: Role) -> Self {
        Self {
            rev: rev.into(),
            role,
            expected_uid: sys::euid(),
            min_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
            handshake_timeout: Duration::from_secs(5),
            max_queued: MAX_QUEUED,
        }
    }
}

/// What happened on the connection.
#[derive(Clone, Debug, PartialEq)]
pub enum ClientEvent {
    /// The agent welcomed us (the first time, or again after a drop).
    Connected {
        rev: String,
    },
    Message(FromAgent),
    /// The connection is gone (or an attempt failed after connecting);
    /// a retry is scheduled.
    Disconnected {
        reason: CloseReason,
    },
}

enum State {
    Down,
    Handshake { conn: Conn, deadline: MonoTime },
    Up { conn: Conn },
}

/// Why a message could not be sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendError {
    /// Not connected: the caller keeps it (the outbox) for later.
    NotConnected,
    /// The message is over 1 MiB.
    Oversize,
}

pub struct Client<C: Clock = SystemClock> {
    path: PathBuf,
    cfg: ClientConfig,
    clock: C,
    state: State,
    backoff: Duration,
    retry_at: MonoTime,
    events: Vec<ClientEvent>,
}

impl Client<SystemClock> {
    pub fn new(path: impl Into<PathBuf>, cfg: ClientConfig) -> Self {
        Self::with_clock(path, cfg, SystemClock)
    }
}

impl<C: Clock> Client<C> {
    /// A client that connects on its first [`process`](Self::process).
    pub fn with_clock(path: impl Into<PathBuf>, cfg: ClientConfig, clock: C) -> Self {
        let retry_at = clock.now();
        Self {
            path: path.into(),
            backoff: cfg.min_backoff,
            cfg,
            clock,
            state: State::Down,
            retry_at,
            events: Vec::new(),
        }
    }

    pub fn is_connected(&self) -> bool {
        matches!(self.state, State::Up { .. })
    }

    /// When the next connection attempt is due, while down.
    pub fn retry_at(&self) -> Option<MonoTime> {
        matches!(self.state, State::Down).then_some(self.retry_at)
    }

    /// Queues `msg` for the agent.
    pub fn send(&mut self, msg: &ToAgent) -> Result<(), SendError> {
        let State::Up { conn } = &mut self.state else {
            return Err(SendError::NotConnected);
        };
        match conn.queue(msg).and_then(|()| conn.flush()) {
            Ok(()) => Ok(()),
            Err(CloseReason::Oversize) => Err(SendError::Oversize),
            Err(reason) => {
                self.drop_conn(reason);
                Err(SendError::NotConnected)
            }
        }
    }

    /// The fd to poll, while connected or connecting.
    pub fn pollfd(&self) -> Option<libc::pollfd> {
        match &self.state {
            State::Down => None,
            State::Handshake { conn, .. } | State::Up { conn } => Some(conn.pollfd()),
        }
    }

    /// The next instant at which [`process`](Self::process) has timer work.
    pub fn next_deadline(&self) -> Option<MonoTime> {
        match &self.state {
            State::Down => Some(self.retry_at),
            State::Handshake { deadline, .. } => Some(*deadline),
            State::Up { .. } => None,
        }
    }

    /// Waits up to `timeout` (less if a deadline is due) and handles what
    /// is ready.
    pub fn poll(&mut self, timeout: Duration) -> io::Result<Vec<ClientEvent>> {
        let timeout = match self.next_deadline() {
            Some(d) => timeout.min(self.clock.now().until(d)),
            None => timeout,
        };
        let revents = match self.pollfd() {
            Some(fd) => {
                let mut fds = [fd];
                sys::poll(&mut fds, timeout)?;
                fds[0].revents
            }
            None => {
                sys::poll(&mut [], timeout)?;
                0
            }
        };
        Ok(self.process(revents))
    }

    /// Handles the `revents` of a poll over [`pollfd`](Self::pollfd) (0
    /// for timers only).
    pub fn process(&mut self, revents: i16) -> Vec<ClientEvent> {
        let now = self.clock.now();
        if matches!(self.state, State::Down) && now >= self.retry_at {
            self.attempt(now);
        }
        if revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            self.read();
        }
        if let State::Handshake { deadline, .. } = &self.state
            && now >= *deadline
        {
            self.drop_conn(CloseReason::HandshakeTimeout);
        }
        match &mut self.state {
            State::Handshake { conn, .. } | State::Up { conn } => {
                if let Err(reason) = conn.flush() {
                    self.drop_conn(reason);
                }
            }
            State::Down => {}
        }
        std::mem::take(&mut self.events)
    }

    fn attempt(&mut self, now: MonoTime) {
        let conn = sys::connect(&self.path)
            .map_err(|e| match e.kind() {
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
                    CloseReason::Unreachable
                }
                kind => CloseReason::Io(kind),
            })
            .and_then(|stream| {
                match sys::peer_uid(stream.as_raw_fd()) {
                    Ok(uid) if uid == self.cfg.expected_uid => {}
                    Ok(_) => return Err(CloseReason::PeerUid),
                    Err(e) => return Err(CloseReason::Io(e.kind())),
                }
                let mut conn = Conn::new(stream, self.cfg.max_queued)
                    .map_err(|e| CloseReason::Io(e.kind()))?;
                conn.queue(&Hello {
                    protocol: LOCAL_PROTOCOL,
                    rev: self.cfg.rev.clone(),
                    role: self.cfg.role.clone(),
                })?;
                Ok(conn)
            });
        match conn {
            Ok(conn) => {
                let deadline = now.after(self.cfg.handshake_timeout);
                self.state = State::Handshake { conn, deadline };
            }
            // Attempts that never connected are not news: retry later.
            Err(_) => self.schedule_retry(now),
        }
    }

    fn read(&mut self) {
        let conn = match &mut self.state {
            State::Handshake { conn, .. } | State::Up { conn } => conn,
            State::Down => return,
        };
        if let Err(reason) = conn.read_available() {
            self.drop_conn(reason);
            return;
        }
        loop {
            match &mut self.state {
                State::Down => return,
                State::Handshake { conn, .. } => match conn.next::<Greeting>() {
                    None => return,
                    Some(Err(reason)) => return self.drop_conn(reason),
                    Some(Ok(Greeting::VersionMismatch(m))) => {
                        return self.drop_conn(CloseReason::VersionMismatch(m.protocol));
                    }
                    Some(Ok(Greeting::Welcome(w))) if w.protocol != LOCAL_PROTOCOL => {
                        return self.drop_conn(CloseReason::VersionMismatch(w.protocol));
                    }
                    Some(Ok(Greeting::Welcome(w))) => {
                        let State::Handshake { conn, .. } =
                            std::mem::replace(&mut self.state, State::Down)
                        else {
                            unreachable!("matched above")
                        };
                        self.state = State::Up { conn };
                        self.backoff = self.cfg.min_backoff;
                        self.events.push(ClientEvent::Connected { rev: w.rev });
                    }
                },
                State::Up { conn } => match conn.next::<FromAgent>() {
                    None => return,
                    Some(Err(reason)) => return self.drop_conn(reason),
                    Some(Ok(msg)) => self.events.push(ClientEvent::Message(msg)),
                },
            }
        }
    }

    /// Drops the connection and schedules the next attempt: `min_backoff`
    /// after a working connection, growing while attempts keep failing.
    fn drop_conn(&mut self, reason: CloseReason) {
        let was_up = matches!(self.state, State::Up { .. });
        if matches!(self.state, State::Down) {
            return;
        }
        self.state = State::Down;
        self.events.push(ClientEvent::Disconnected { reason });
        if was_up {
            self.backoff = self.cfg.min_backoff;
        }
        self.schedule_retry(self.clock.now());
    }

    fn schedule_retry(&mut self, now: MonoTime) {
        self.retry_at = now.after(self.backoff);
        self.backoff = (self.backoff * 2).min(self.cfg.max_backoff);
    }
}

/// One blocking request from a short-lived CLI command.
#[derive(Clone, Debug)]
pub struct CliRequest {
    pub rev: String,
    /// The uid the agent must run as: this process's.
    pub expected_uid: u32,
    /// The longest wait for each step (connect, greeting, reply).
    pub timeout: Duration,
}
impl CliRequest {
    pub fn new(rev: impl Into<String>) -> Self {
        Self {
            rev: rev.into(),
            expected_uid: sys::euid(),
            timeout: Duration::from_secs(5),
        }
    }

    /// Connects to the agent at `path`, sends `body` and waits for its
    /// reply.
    pub fn send(&self, path: &Path, body: AgentRequest) -> Result<AgentReply, CloseReason> {
        let mut stream = sys::connect(path).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => CloseReason::Unreachable,
            kind => CloseReason::Io(kind),
        })?;
        self.converse(&mut stream, body)
    }

    fn converse(
        &self,
        stream: &mut UnixStream,
        body: AgentRequest,
    ) -> Result<AgentReply, CloseReason> {
        let io = |e: io::Error| CloseReason::Io(e.kind());
        match sys::peer_uid(stream.as_raw_fd()) {
            Ok(uid) if uid == self.expected_uid => {}
            Ok(_) => return Err(CloseReason::PeerUid),
            Err(e) => return Err(io(e)),
        }
        sys::no_sigpipe(stream.as_raw_fd()).map_err(io)?;
        stream.set_nonblocking(false).map_err(io)?;
        stream.set_read_timeout(Some(self.timeout)).map_err(io)?;
        stream.set_write_timeout(Some(self.timeout)).map_err(io)?;
        let hello = Hello {
            protocol: LOCAL_PROTOCOL,
            rev: self.rev.clone(),
            role: Role::Cli,
        };
        let frame = |e: FrameError| CloseReason::from(e);
        write_frame(stream, &hello).map_err(frame)?;
        match read_frame::<Greeting>(stream).map_err(frame)? {
            Greeting::Welcome(w) if w.protocol == LOCAL_PROTOCOL => {}
            Greeting::Welcome(w) => return Err(CloseReason::VersionMismatch(w.protocol)),
            Greeting::VersionMismatch(m) => return Err(CloseReason::VersionMismatch(m.protocol)),
        }
        let id = RequestId(1);
        write_frame(stream, &ToAgent::Request { id, body }).map_err(frame)?;
        loop {
            match read_frame::<FromAgent>(stream).map_err(frame)? {
                FromAgent::Reply { id: got, body } if got == id => return Ok(body),
                // Anything else is not for a CLI connection: ignore it.
                _ => {}
            }
        }
    }
}
