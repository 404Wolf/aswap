//! The agent's side of the local socket: accepts supervisors and CLI
//! commands, checks their uid and protocol, pushes to supervisors and
//! routes requests for one run to that run's supervisor.
//!
//! Single-threaded and non-blocking, for the agent's `poll(2)` loop: either
//! call [`Server::poll`], or add [`Server::pollfds`] to your own poll set,
//! pass the results to [`Server::process`] and wake by
//! [`Server::next_deadline`].
use super::conn::{Conn, MAX_QUEUED};
use super::{CloseReason, sys};
use crate::clock::{Clock, SystemClock};
use crate::codec::encode;
use crate::ids::{RequestId, RunId};
use crate::local::{
    AgentReply, AgentRequest, FromAgent, Greeting, Hello, Role, RunReply, ToAgent, Welcome,
};
use crate::protocol::{self, LOCAL_PROTOCOL};
use crate::types::ErrorCode;
use aswap_core::MonoTime;
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixListener;
use std::time::Duration;

/// One accepted connection, for the life of the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConnId(pub u64);

#[derive(Clone, Debug)]
pub struct ServerConfig {
    /// This agent's build revision, sent in `Welcome`.
    pub rev: String,
    /// The uid every peer must run as: this process's (tests may name
    /// another to see a foreign peer refused).
    pub expected_uid: u32,
    /// A connection that has not sent `Hello` by then is closed; so is one
    /// that has not taken its last frame by then after being closed.
    pub handshake_timeout: Duration,
    /// A routed request whose supervisor has not replied by then is
    /// answered `Timeout`.
    pub route_timeout: Duration,
    /// The bound of one connection's output queue; a peer that does not
    /// read past it is dropped.
    pub max_queued: usize,
}
impl ServerConfig {
    pub fn new(rev: impl Into<String>) -> Self {
        Self {
            rev: rev.into(),
            expected_uid: sys::euid(),
            handshake_timeout: Duration::from_secs(5),
            route_timeout: Duration::from_secs(10),
            max_queued: MAX_QUEUED,
        }
    }
}

/// What happened on the socket.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// A peer passed the uid and protocol checks.
    Joined {
        conn: ConnId,
        role: Role,
        rev: String,
    },
    /// A supervisor's report about its run: `RunState`, `RunEnded`,
    /// `Evidence`, `Ack` or `Done` (always for the run it joined as).
    Report {
        conn: ConnId,
        run: RunId,
        msg: ToAgent,
    },
    /// A request for the agent; answer with [`Server::reply`]. (Requests
    /// for one run are routed without an event.)
    Request {
        conn: ConnId,
        id: RequestId,
        body: AgentRequest,
    },
    /// A connection closed; `role` is none if it never joined.
    Left {
        conn: ConnId,
        role: Option<Role>,
        reason: CloseReason,
    },
}

struct Peer {
    conn: Conn,
    role: Option<Role>,
    opened: MonoTime,
    /// Closed: send what is queued, then drop (by `opened + timeout`).
    closing: Option<CloseReason>,
}

struct Route {
    asker: ConnId,
    id: RequestId,
    target: ConnId,
    deadline: MonoTime,
}

pub struct Server<C: Clock = SystemClock> {
    listener: UnixListener,
    cfg: ServerConfig,
    clock: C,
    peers: BTreeMap<ConnId, Peer>,
    runs: HashMap<RunId, ConnId>,
    routes: HashMap<RequestId, Route>,
    next_conn: u64,
    next_route: u64,
    events: Vec<Event>,
}

impl Server<SystemClock> {
    pub fn new(listener: UnixListener, cfg: ServerConfig) -> io::Result<Self> {
        Self::with_clock(listener, cfg, SystemClock)
    }
}

impl<C: Clock> Server<C> {
    /// A server on a bound listener (see [`super::bind`]; a listener kept
    /// across an exec works too).
    pub fn with_clock(listener: UnixListener, cfg: ServerConfig, clock: C) -> io::Result<Self> {
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            cfg,
            clock,
            peers: BTreeMap::new(),
            runs: HashMap::new(),
            routes: HashMap::new(),
            next_conn: 1,
            next_route: 1,
            events: Vec::new(),
        })
    }

    pub fn listener_fd(&self) -> RawFd {
        self.listener.as_raw_fd()
    }

    /// The runs whose supervisors are connected.
    pub fn runs(&self) -> impl Iterator<Item = &RunId> {
        self.runs.keys()
    }

    /// Waits up to `timeout` (less if a deadline is due) and handles what
    /// is ready.
    pub fn poll(&mut self, timeout: Duration) -> io::Result<Vec<Event>> {
        let mut fds = self.pollfds();
        let timeout = match self.next_deadline() {
            Some(d) => timeout.min(self.clock.now().until(d)),
            None => timeout,
        };
        sys::poll(&mut fds, timeout)?;
        Ok(self.process(&fds))
    }

    /// The fds to poll: the listener, then every connection.
    pub fn pollfds(&self) -> Vec<libc::pollfd> {
        let mut fds = vec![libc::pollfd {
            fd: self.listener_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        fds.extend(self.peers.values().map(|p| p.conn.pollfd()));
        fds
    }

    /// The next instant at which [`process`](Self::process) has timer work.
    pub fn next_deadline(&self) -> Option<MonoTime> {
        let handshakes = self
            .peers
            .values()
            .filter(|p| p.role.is_none() || p.closing.is_some())
            .map(|p| p.opened.after(self.cfg.handshake_timeout));
        let routes = self.routes.values().map(|r| r.deadline);
        handshakes.chain(routes).min()
    }

    /// Handles readiness from a poll over [`pollfds`](Self::pollfds) (fds
    /// it does not know are ignored), then timers.
    pub fn process(&mut self, ready: &[libc::pollfd]) -> Vec<Event> {
        let by_fd: HashMap<RawFd, ConnId> = self
            .peers
            .iter()
            .map(|(id, p)| (p.conn.fd(), *id))
            .collect();
        for fd in ready.iter().filter(|f| f.revents != 0) {
            if fd.fd == self.listener_fd() {
                self.accept();
            } else if let Some(&id) = by_fd.get(&fd.fd)
                && fd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0
            {
                self.read(id);
            }
        }
        self.timers();
        self.flush_all();
        std::mem::take(&mut self.events)
    }

    /// Sends `msg` to every joined supervisor; returns how many.
    pub fn push(&mut self, msg: &FromAgent) -> usize {
        let Ok(frame) = encode(msg) else { return 0 };
        let targets: Vec<ConnId> = self.runs.values().copied().collect();
        for &id in &targets {
            self.send_frame(id, &frame);
        }
        self.flush_all();
        targets.len()
    }

    /// Sends `msg` to one run's supervisor; false if it is not connected.
    pub fn send_to_run(&mut self, run: &RunId, msg: &FromAgent) -> bool {
        let Some(&id) = self.runs.get(run) else {
            return false;
        };
        self.send(id, msg);
        self.flush_all();
        true
    }

    /// Answers a [`Event::Request`]; false if the asker has gone.
    pub fn reply(&mut self, conn: ConnId, id: RequestId, body: AgentReply) -> bool {
        if !self.peers.contains_key(&conn) {
            return false;
        }
        self.send(conn, &FromAgent::Reply { id, body });
        self.flush_all();
        true
    }

    fn accept(&mut self) {
        loop {
            let stream = match self.listener.accept() {
                Ok((stream, _)) => stream,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                // WouldBlock, or a transient accept failure: next round.
                Err(_) => return,
            };
            let id = ConnId(self.next_conn);
            self.next_conn += 1;
            let refuse = match sys::peer_uid(stream.as_raw_fd()) {
                Ok(uid) if uid == self.cfg.expected_uid => None,
                Ok(_) => Some(CloseReason::PeerUid),
                Err(e) => Some(CloseReason::Io(e.kind())),
            };
            let conn = match refuse {
                None => {
                    Conn::new(stream, self.cfg.max_queued).map_err(|e| CloseReason::Io(e.kind()))
                }
                Some(reason) => Err(reason),
            };
            match conn {
                Ok(conn) => {
                    let opened = self.clock.now();
                    self.peers.insert(
                        id,
                        Peer {
                            conn,
                            role: None,
                            opened,
                            closing: None,
                        },
                    );
                }
                // Dropped unread and unanswered.
                Err(reason) => self.events.push(Event::Left {
                    conn: id,
                    role: None,
                    reason,
                }),
            }
        }
    }

    fn read(&mut self, id: ConnId) {
        let Some(peer) = self.peers.get_mut(&id) else {
            return;
        };
        if peer.closing.is_some() {
            // Only its last frames matter now; drain and ignore input.
            if peer.conn.read_available().is_err() || peer.conn.eof {
                self.remove(id, None);
            }
            return;
        }
        if let Err(reason) = peer.conn.read_available() {
            self.remove(id, Some(reason));
            return;
        }
        loop {
            let Some(peer) = self.peers.get_mut(&id) else {
                return;
            };
            if peer.closing.is_some() {
                return;
            }
            let joined = peer.role.is_some();
            let step = if joined {
                peer.conn.next::<ToAgent>().map(|m| m.map(Incoming::Msg))
            } else {
                peer.conn.next::<Hello>().map(|m| m.map(Incoming::Hello))
            };
            match step {
                None => return,
                Some(Err(reason)) => {
                    self.remove(id, Some(reason));
                    return;
                }
                Some(Ok(Incoming::Hello(hello))) => self.hello(id, hello),
                Some(Ok(Incoming::Msg(msg))) => self.message(id, msg),
            }
        }
    }

    fn hello(&mut self, id: ConnId, hello: Hello) {
        if let Err(mismatch) = protocol::check(LOCAL_PROTOCOL, hello.protocol) {
            self.send(id, &Greeting::VersionMismatch(mismatch));
            self.close(id, CloseReason::VersionMismatch(hello.protocol));
            return;
        }
        let welcome = Greeting::Welcome(Welcome {
            protocol: LOCAL_PROTOCOL,
            rev: self.cfg.rev.clone(),
        });
        self.send(id, &welcome);
        if let Role::Supervisor { run } = &hello.role
            && let Some(old) = self.runs.insert(run.clone(), id)
        {
            self.close(old, CloseReason::Replaced);
        }
        if let Some(peer) = self.peers.get_mut(&id) {
            peer.role = Some(hello.role.clone());
        }
        self.events.push(Event::Joined {
            conn: id,
            role: hello.role,
            rev: hello.rev,
        });
    }

    fn message(&mut self, id: ConnId, msg: ToAgent) {
        let run = match self.peers.get(&id).and_then(|p| p.role.as_ref()) {
            Some(Role::Supervisor { run }) => Some(run.clone()),
            _ => None,
        };
        let about = match &msg {
            ToAgent::RunState(s) => s.run.clone(),
            ToAgent::RunEnded(m) => m.run.clone(),
            ToAgent::Evidence(m) => m.run.clone(),
            ToAgent::Ack(m) => m.run.clone(),
            ToAgent::Done(m) => m.run.clone(),
            ToAgent::Request { id: rid, body } => {
                return self.request(id, *rid, body.clone());
            }
            ToAgent::Reply { id: route, body } => {
                return match run {
                    Some(_) => self.routed_reply(id, *route, body.clone()),
                    None => self.close(id, CloseReason::Protocol),
                };
            }
        };
        match run {
            Some(run) if about == run => self.events.push(Event::Report { conn: id, run, msg }),
            // A CLI, or a supervisor reporting on another run.
            _ => self.close(id, CloseReason::Protocol),
        }
    }

    fn request(&mut self, asker: ConnId, id: RequestId, body: AgentRequest) {
        let AgentRequest::Run { run, body } = body else {
            self.events.push(Event::Request {
                conn: asker,
                id,
                body,
            });
            return;
        };
        let Some(&target) = self.runs.get(&run) else {
            let body = AgentReply::Error {
                code: ErrorCode::NoSuchRun,
            };
            self.send(asker, &FromAgent::Reply { id, body });
            return;
        };
        let route = RequestId(self.next_route);
        self.next_route += 1;
        let deadline = self.clock.now().after(self.cfg.route_timeout);
        self.routes.insert(
            route,
            Route {
                asker,
                id,
                target,
                deadline,
            },
        );
        self.send(target, &FromAgent::Routed { id: route, body });
    }

    fn routed_reply(&mut self, from: ConnId, route: RequestId, body: RunReply) {
        // Only the supervisor the request went to may answer it; a late
        // reply (timed out, asker gone) is dropped.
        if self.routes.get(&route).is_none_or(|r| r.target != from) {
            return;
        }
        let r = self.routes.remove(&route).expect("checked above");
        let reply = FromAgent::Reply {
            id: r.id,
            body: AgentReply::Run { body },
        };
        self.send(r.asker, &reply);
    }

    fn fail_routes_to(&mut self, target: ConnId) {
        let gone: Vec<RequestId> = self
            .routes
            .iter()
            .filter(|(_, r)| r.target == target)
            .map(|(k, _)| *k)
            .collect();
        for key in gone {
            let r = self.routes.remove(&key).expect("listed above");
            let body = AgentReply::Error {
                code: ErrorCode::RunGone,
            };
            self.send(r.asker, &FromAgent::Reply { id: r.id, body });
        }
    }

    fn timers(&mut self) {
        let now = self.clock.now();
        let late: Vec<(ConnId, Option<CloseReason>)> = self
            .peers
            .iter()
            .filter(|(_, p)| {
                (p.role.is_none() || p.closing.is_some())
                    && now >= p.opened.after(self.cfg.handshake_timeout)
            })
            .map(|(id, p)| {
                (
                    *id,
                    p.closing.is_none().then_some(CloseReason::HandshakeTimeout),
                )
            })
            .collect();
        for (id, reason) in late {
            self.remove(id, reason);
        }
        let expired: Vec<RequestId> = self
            .routes
            .iter()
            .filter(|(_, r)| now >= r.deadline)
            .map(|(k, _)| *k)
            .collect();
        for key in expired {
            let r = self.routes.remove(&key).expect("listed above");
            let body = AgentReply::Error {
                code: ErrorCode::Timeout,
            };
            self.send(r.asker, &FromAgent::Reply { id: r.id, body });
        }
    }

    fn send<T: serde::Serialize>(&mut self, id: ConnId, msg: &T) {
        // A message too big to send could not be taken either: dropped.
        if let Ok(frame) = encode(msg) {
            self.send_frame(id, &frame);
        }
    }

    fn send_frame(&mut self, id: ConnId, frame: &[u8]) {
        let Some(peer) = self.peers.get_mut(&id) else {
            return;
        };
        if let Err(reason) = peer.conn.queue_bytes(frame) {
            self.remove(id, Some(reason));
        }
    }

    /// Stops reading `id`, sends what is queued, then drops it.
    fn close(&mut self, id: ConnId, reason: CloseReason) {
        let Some(peer) = self.peers.get_mut(&id) else {
            return;
        };
        if peer.closing.is_none() {
            peer.closing = Some(reason);
            peer.opened = self.clock.now();
            self.detach(id, reason);
        }
    }

    /// Forgets `id`'s run and routes, and reports it left.
    fn detach(&mut self, id: ConnId, reason: CloseReason) {
        let role = self.peers.get(&id).and_then(|p| p.role.clone());
        if let Some(Role::Supervisor { run }) = &role
            && self.runs.get(run) == Some(&id)
        {
            self.runs.remove(run);
        }
        self.fail_routes_to(id);
        self.routes.retain(|_, r| r.asker != id);
        self.events.push(Event::Left {
            conn: id,
            role,
            reason,
        });
    }

    /// Drops `id` now. `reason` is none when it was already closing (and
    /// so already reported).
    fn remove(&mut self, id: ConnId, reason: Option<CloseReason>) {
        let closing = self.peers.get(&id).and_then(|p| p.closing);
        if closing.is_none()
            && let Some(reason) = reason
        {
            self.detach(id, reason);
        }
        self.peers.remove(&id);
    }

    fn flush_all(&mut self) {
        let ids: Vec<ConnId> = self.peers.keys().copied().collect();
        for id in ids {
            let Some(peer) = self.peers.get_mut(&id) else {
                continue;
            };
            let result = peer.conn.flush();
            let done = !peer.conn.wants_write();
            match (result, peer.closing.is_some()) {
                (Err(reason), _) => self.remove(id, Some(reason)),
                (Ok(()), true) if done => self.remove(id, None),
                _ => {}
            }
        }
    }
}

enum Incoming {
    Hello(Hello),
    Msg(ToAgent),
}
