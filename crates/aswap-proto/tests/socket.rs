//! The agent-owned local socket, end to end over real Unix sockets in a
//! temporary directory: peer-uid checks, frame limits, the exact-protocol
//! handshake, pushes, routed requests and the supervisor's reconnect.
use aswap_core::{AccountId, KindId, MonoTime};
use aswap_proto::clock::ManualClock;
use aswap_proto::codec::{MAX_FRAME, encode, read_frame, write_frame};
use aswap_proto::local::{
    AgentReply, AgentRequest, FromAgent, Greeting, Hello, Role, RunReply, RunRequest, ToAgent,
};
use aswap_proto::socket::{
    CliRequest, Client, ClientConfig, ClientEvent, CloseReason, ConnId, Event, Platform, Server,
    ServerConfig, SocketError, bind, euid, socket_path_for,
};
use aswap_proto::types::{
    Block, BlockReason, ErrorCode, LaunchConstraints, RunMode, RunPhase, RunState,
};
use aswap_proto::{Generation, LOCAL_PROTOCOL, Protocol, RequestId, RunId};
use aswap_testkit::TempHome;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

const TICK: Duration = Duration::from_millis(10);
/// Rounds of polling before a test gives up waiting for a condition.
const ROUNDS: usize = 500;

fn run_id(s: &str) -> RunId {
    RunId::new(s).unwrap()
}

fn state(run: &str) -> RunState {
    RunState {
        run: run_id(run),
        kind: KindId::new("fake").unwrap(),
        account: AccountId::new("acct-a").unwrap(),
        generation: Generation(1),
        session: None,
        phase: RunPhase::Busy,
        mode: RunMode::Auto,
        rejected: Vec::new(),
        constraints: LaunchConstraints::default(),
        restarts_last_hour: 0,
        last_switch_at: None,
        rev: "test".into(),
    }
}

fn block() -> FromAgent {
    FromAgent::Block(Block {
        account: AccountId::new("acct-a").unwrap(),
        reason: BlockReason::Limit,
        until: Some(1_900_000_000),
    })
}

struct Rig {
    home: TempHome,
    path: PathBuf,
    clock: ManualClock,
}
impl Rig {
    fn new() -> Self {
        let home = TempHome::new().unwrap();
        // Where the agent puts it: under the (temporary) XDG_RUNTIME_DIR.
        let runtime = home.runtime().into_os_string();
        let path = socket_path_for(
            Platform::Linux,
            |var| (var == "XDG_RUNTIME_DIR").then(|| runtime.clone()),
            euid(),
        )
        .unwrap();
        assert_eq!(path, home.runtime().join("aswap/agent.sock"));
        Self {
            home,
            path,
            clock: ManualClock::new(MonoTime::from_millis(1_000_000)),
        }
    }
    fn server_with(&self, cfg: ServerConfig) -> Server<ManualClock> {
        Server::with_clock(bind(&self.path).unwrap(), cfg, self.clock.clone()).unwrap()
    }
    fn server(&self) -> Server<ManualClock> {
        self.server_with(ServerConfig::new("agent-rev"))
    }
    fn client(&self, role: Role) -> Client<ManualClock> {
        Client::with_clock(
            &self.path,
            ClientConfig::new("sup-rev", role),
            self.clock.clone(),
        )
    }
    fn supervisor(&self, run: &str) -> Client<ManualClock> {
        self.client(Role::Supervisor { run: run_id(run) })
    }
}

/// Polls the server and every client until `done` holds for what has
/// been seen so far.
fn pump(
    server: &mut Server<ManualClock>,
    clients: &mut [&mut Client<ManualClock>],
    seen: &mut Seen,
    done: impl Fn(&Seen) -> bool,
) {
    for _ in 0..ROUNDS {
        if done(seen) {
            return;
        }
        seen.server.extend(server.poll(TICK).unwrap());
        for (i, c) in clients.iter_mut().enumerate() {
            let events = c.poll(Duration::ZERO).unwrap();
            seen.clients
                .resize_with(seen.clients.len().max(i + 1), Vec::new);
            seen.clients[i].extend(events);
        }
    }
    panic!("condition not reached; seen: {seen:#?}");
}

#[derive(Debug, Default)]
struct Seen {
    server: Vec<Event>,
    clients: Vec<Vec<ClientEvent>>,
}
impl Seen {
    fn client(&self, i: usize) -> &[ClientEvent] {
        self.clients.get(i).map(Vec::as_slice).unwrap_or(&[])
    }
    fn connected(&self, i: usize) -> bool {
        self.client(i)
            .iter()
            .any(|e| matches!(e, ClientEvent::Connected { .. }))
    }
    fn messages(&self, i: usize) -> Vec<&FromAgent> {
        self.client(i)
            .iter()
            .filter_map(|e| match e {
                ClientEvent::Message(m) => Some(m),
                _ => None,
            })
            .collect()
    }
    fn left(&self) -> Vec<CloseReason> {
        self.server
            .iter()
            .filter_map(|e| match e {
                Event::Left { reason, .. } => Some(*reason),
                _ => None,
            })
            .collect()
    }
}

/// A raw connection that has passed the handshake (or not, if refused).
fn raw_hello(path: &Path, hello: &Hello) -> UnixStream {
    let mut s = UnixStream::connect(path).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    write_frame(&mut s, hello).unwrap();
    s
}

fn hello(protocol: Protocol, role: Role) -> Hello {
    Hello {
        protocol,
        rev: "raw".into(),
        role,
    }
}

/// Polls only the server until `done` holds.
fn pump_server(
    server: &mut Server<ManualClock>,
    seen: &mut Vec<Event>,
    done: impl Fn(&[Event]) -> bool,
) {
    for _ in 0..ROUNDS {
        if done(seen) {
            return;
        }
        seen.extend(server.poll(TICK).unwrap());
    }
    panic!("condition not reached; seen: {seen:#?}");
}

#[test]
fn the_socket_is_0600_in_a_0700_dir_and_one_agent_owns_it() {
    let rig = Rig::new();
    let server = rig.server();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&rig.path), 0o600);
    assert_eq!(mode(rig.path.parent().unwrap()), 0o700);
    // A second agent is refused while the first listens...
    assert_eq!(bind(&rig.path).err(), Some(SocketError::InUse));
    // ...and takes over a stale socket once it has gone.
    drop(server);
    let _again = rig.server();

    // A loose directory is tightened; a file in the socket's place is left.
    let loose = rig.home.root().join("loose");
    std::fs::create_dir(&loose).unwrap();
    std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o755)).unwrap();
    let sock = loose.join("agent.sock");
    std::fs::write(&sock, b"").unwrap();
    assert_eq!(bind(&sock).err(), Some(SocketError::NotASocket));
    assert_eq!(mode(&loose), 0o700);
    // A symlink as the directory is refused.
    let link = rig.home.root().join("link");
    std::os::unix::fs::symlink(&loose, &link).unwrap();
    assert_eq!(
        bind(&link.join("agent.sock")).err(),
        Some(SocketError::UnsafeDir)
    );
}

#[test]
fn a_peer_of_another_uid_is_refused_by_both_ends() {
    // Tests run as one uid, so the hook is the uid each end expects.
    let rig = Rig::new();
    let mut cfg = ServerConfig::new("agent-rev");
    cfg.expected_uid = euid().wrapping_add(1);
    let mut server = rig.server_with(cfg);
    let mut raw = raw_hello(&rig.path, &hello(LOCAL_PROTOCOL, Role::Cli));
    let mut seen = Vec::new();
    pump_server(&mut server, &mut seen, |s| !s.is_empty());
    assert_eq!(
        seen,
        [Event::Left {
            conn: ConnId(1),
            role: None,
            reason: CloseReason::PeerUid
        }]
    );
    // Dropped unanswered: no greeting, just the end of the stream.
    // (Closing with our Hello unread resets the stream.)
    let mut rest = Vec::new();
    match raw.read_to_end(&mut rest) {
        Ok(_) => assert!(rest.is_empty()),
        Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::ConnectionReset),
    }
    drop(server);

    // The client side checks the agent's uid too.
    let rig = Rig::new();
    let mut server = rig.server();
    let mut cfg = ClientConfig::new("sup-rev", Role::Cli);
    cfg.expected_uid = euid().wrapping_add(1);
    let mut client = Client::with_clock(&rig.path, cfg, rig.clock.clone());
    assert!(client.poll(Duration::ZERO).unwrap().is_empty());
    assert!(!client.is_connected());
    assert_eq!(
        client.retry_at(),
        Some(MonoTime::from_millis(1_001_000)),
        "the attempt failed and a retry is scheduled"
    );
    let mut cli = CliRequest::new("cli-rev");
    cli.expected_uid = euid().wrapping_add(1);
    assert_eq!(
        cli.send(&rig.path, AgentRequest::Status),
        Err(CloseReason::PeerUid)
    );
    // The server saw only connections that closed before saying hello.
    let mut seen = Vec::new();
    pump_server(&mut server, &mut seen, |s| s.len() >= 2);
    assert!(
        seen.iter()
            .all(|e| matches!(e, Event::Left { role: None, .. }))
    );
}

#[test]
fn oversize_frames_close_the_connection_before_and_after_the_handshake() {
    let rig = Rig::new();
    let mut server = rig.server();
    // Before Hello: a header announcing MAX + 1.
    let mut early = UnixStream::connect(&rig.path).unwrap();
    early
        .write_all(&((MAX_FRAME + 1) as u32).to_be_bytes())
        .unwrap();
    let mut seen = Vec::new();
    pump_server(&mut server, &mut seen, |s| !s.is_empty());
    assert_eq!(
        seen,
        [Event::Left {
            conn: ConnId(1),
            role: None,
            reason: CloseReason::Oversize
        }]
    );

    // After Hello, as a supervisor.
    let mut raw = raw_hello(
        &rig.path,
        &hello(LOCAL_PROTOCOL, Role::Supervisor { run: run_id("r1") }),
    );
    let mut seen = Vec::new();
    pump_server(&mut server, &mut seen, |s| !s.is_empty());
    assert!(matches!(seen[0], Event::Joined { .. }));
    raw.write_all(&u32::MAX.to_be_bytes()).unwrap();
    pump_server(&mut server, &mut seen, |s| s.len() >= 2);
    assert_eq!(
        seen[1],
        Event::Left {
            conn: ConnId(2),
            role: Some(Role::Supervisor { run: run_id("r1") }),
            reason: CloseReason::Oversize
        }
    );
    assert_eq!(server.runs().count(), 0);

    // Garbage that fits is Malformed.
    let mut bad = UnixStream::connect(&rig.path).unwrap();
    bad.write_all(&3u32.to_be_bytes()).unwrap();
    bad.write_all(b"{{{").unwrap();
    pump_server(&mut server, &mut seen, |s| s.len() >= 3);
    assert_eq!(
        seen[2].clone(),
        Event::Left {
            conn: ConnId(3),
            role: None,
            reason: CloseReason::Malformed
        }
    );
}

#[test]
fn another_protocol_is_told_ours_and_closed() {
    let rig = Rig::new();
    let mut server = rig.server();
    let other = Protocol(LOCAL_PROTOCOL.0 + 1);
    let mut raw = raw_hello(&rig.path, &hello(other, Role::Cli));
    let mut seen = Vec::new();
    pump_server(&mut server, &mut seen, |s| !s.is_empty());
    assert_eq!(
        seen,
        [Event::Left {
            conn: ConnId(1),
            role: None,
            reason: CloseReason::VersionMismatch(other)
        }]
    );
    match read_frame::<Greeting>(&mut raw).unwrap() {
        Greeting::VersionMismatch(m) => assert_eq!(m.protocol, LOCAL_PROTOCOL),
        g => panic!("expected a mismatch, got {g:?}"),
    }
    let mut rest = Vec::new();
    raw.read_to_end(&mut rest).unwrap();
    assert!(rest.is_empty(), "closed after the mismatch");

    // A client told of a mismatch reports it and retries later.
    let path = rig.home.dir("fake-agent").unwrap().join("agent.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let mut client = Client::with_clock(
        &path,
        ClientConfig::new("sup-rev", Role::Cli),
        rig.clock.clone(),
    );
    assert!(client.poll(Duration::ZERO).unwrap().is_empty());
    let (mut agent, _) = listener.accept().unwrap();
    let got: Hello = read_frame(&mut agent).unwrap();
    assert_eq!(got.protocol, LOCAL_PROTOCOL);
    write_frame(
        &mut agent,
        &Greeting::VersionMismatch(aswap_proto::VersionMismatch { protocol: other }),
    )
    .unwrap();
    let mut events = Vec::new();
    for _ in 0..ROUNDS {
        events.extend(client.poll(TICK).unwrap());
        if !events.is_empty() {
            break;
        }
    }
    assert_eq!(
        events,
        [ClientEvent::Disconnected {
            reason: CloseReason::VersionMismatch(other)
        }]
    );
    assert!(!client.is_connected());
    assert!(client.retry_at().is_some());
}

#[test]
fn a_silent_peer_is_dropped_at_the_handshake_timeout() {
    let rig = Rig::new();
    let mut server = rig.server();
    let _silent = UnixStream::connect(&rig.path).unwrap();
    let mut seen = Vec::new();
    // Accepted, then nothing until the clock passes the timeout.
    for _ in 0..5 {
        seen.extend(server.poll(TICK).unwrap());
    }
    assert!(seen.is_empty());
    rig.clock.advance(Duration::from_secs(5));
    pump_server(&mut server, &mut seen, |s| !s.is_empty());
    assert_eq!(seen.len(), 1);
    assert!(matches!(
        seen[0],
        Event::Left {
            reason: CloseReason::HandshakeTimeout,
            ..
        }
    ));
}

#[test]
fn pushes_reach_every_supervisor_and_no_cli() {
    let rig = Rig::new();
    let mut server = rig.server();
    let mut a = rig.supervisor("run-a");
    let mut b = rig.supervisor("run-b");
    let mut cli = rig.client(Role::Cli);
    let mut seen = Seen::default();
    pump(
        &mut server,
        &mut [&mut a, &mut b, &mut cli],
        &mut seen,
        |s| (0..3).all(|i| s.connected(i)),
    );
    let joined: Vec<&Role> = seen
        .server
        .iter()
        .filter_map(|e| match e {
            Event::Joined { role, rev, .. } => {
                assert_eq!(rev, "sup-rev");
                Some(role)
            }
            _ => None,
        })
        .collect();
    assert_eq!(joined.len(), 3);
    assert!(matches!(&seen.client(0)[0], ClientEvent::Connected { rev } if rev == "agent-rev"));

    assert_eq!(server.push(&block()), 2);
    pump(
        &mut server,
        &mut [&mut a, &mut b, &mut cli],
        &mut seen,
        |s| s.messages(0).len() == 1 && s.messages(1).len() == 1,
    );
    assert_eq!(seen.messages(0), [&block()]);
    assert_eq!(seen.messages(1), [&block()]);
    // One run only.
    assert!(server.send_to_run(&run_id("run-b"), &block()));
    assert!(!server.send_to_run(&run_id("run-x"), &block()));
    pump(
        &mut server,
        &mut [&mut a, &mut b, &mut cli],
        &mut seen,
        |s| s.messages(1).len() == 2,
    );
    assert_eq!(seen.messages(0).len(), 1);
    assert!(seen.messages(2).is_empty(), "CLI connections get no pushes");
}

#[test]
fn supervisor_reports_surface_for_their_own_run_only() {
    let rig = Rig::new();
    let mut server = rig.server();
    let mut a = rig.supervisor("run-a");
    let mut cli = rig.client(Role::Cli);
    let mut seen = Seen::default();
    pump(&mut server, &mut [&mut a, &mut cli], &mut seen, |s| {
        s.connected(0) && s.connected(1)
    });
    a.send(&ToAgent::RunState(state("run-a"))).unwrap();
    pump(&mut server, &mut [&mut a, &mut cli], &mut seen, |s| {
        s.server.iter().any(|e| matches!(e, Event::Report { .. }))
    });
    assert!(seen.server.iter().any(|e| matches!(e,
        Event::Report { run, msg: ToAgent::RunState(s), .. } if *run == run_id("run-a") && *s == state("run-a"))));

    // A report about another run, or from a CLI, closes the connection.
    a.send(&ToAgent::RunState(state("run-b"))).unwrap();
    cli.send(&ToAgent::RunState(state("run-a"))).unwrap();
    pump(&mut server, &mut [&mut a, &mut cli], &mut seen, |s| {
        s.left().len() == 2
    });
    assert_eq!(seen.left(), [CloseReason::Protocol, CloseReason::Protocol]);
    assert_eq!(server.runs().count(), 0);
}

#[test]
fn requests_for_one_run_are_routed_to_its_supervisor() {
    let rig = Rig::new();
    let mut server = rig.server();
    let mut a = rig.supervisor("run-a");
    let mut b = rig.supervisor("run-b");
    let mut seen = Seen::default();
    pump(&mut server, &mut [&mut a, &mut b], &mut seen, |s| {
        s.connected(0) && s.connected(1)
    });

    // The CLI blocks, so it runs on its own thread while this one pumps.
    let path = rig.path.clone();
    let asker = std::thread::spawn(move || {
        CliRequest::new("cli-rev").send(
            &path,
            AgentRequest::Run {
                run: run_id("run-b"),
                body: RunRequest::State,
            },
        )
    });
    pump(&mut server, &mut [&mut a, &mut b], &mut seen, |s| {
        !s.messages(1).is_empty()
    });
    assert!(
        seen.messages(0).is_empty(),
        "only run-b's supervisor is asked"
    );
    let FromAgent::Routed { id, body } = seen.messages(1)[0].clone() else {
        panic!("expected a routed request: {seen:#?}");
    };
    assert_eq!(body, RunRequest::State);
    b.send(&ToAgent::Reply {
        id,
        body: RunReply::State(state("run-b")),
    })
    .unwrap();
    for _ in 0..ROUNDS {
        if asker.is_finished() {
            break;
        }
        server.poll(TICK).unwrap();
        b.poll(Duration::ZERO).unwrap();
    }
    assert_eq!(
        asker.join().unwrap(),
        Ok(AgentReply::Run {
            body: RunReply::State(state("run-b"))
        })
    );
    assert!(
        !seen
            .server
            .iter()
            .any(|e| matches!(e, Event::Request { .. })),
        "routed requests never reach the agent's own handler"
    );
}

/// Talks to the server as a CLI over a raw stream (so one thread can drive
/// both ends), sending `Request { id, body }` after the handshake.
fn raw_cli(rig: &Rig, server: &mut Server<ManualClock>, id: u64, body: AgentRequest) -> UnixStream {
    let mut s = raw_hello(&rig.path, &hello(LOCAL_PROTOCOL, Role::Cli));
    let mut seen = Vec::new();
    pump_server(server, &mut seen, |s| {
        s.iter().any(|e| matches!(e, Event::Joined { .. }))
    });
    let g: Greeting = read_frame(&mut s).unwrap();
    assert!(matches!(g, Greeting::Welcome(_)));
    s.write_all(
        &encode(&ToAgent::Request {
            id: RequestId(id),
            body,
        })
        .unwrap(),
    )
    .unwrap();
    s
}

fn reply_of(server: &mut Server<ManualClock>, s: &mut UnixStream) -> (RequestId, AgentReply) {
    for _ in 0..ROUNDS {
        server.poll(TICK).unwrap();
        if readable(s) {
            break;
        }
    }
    match read_frame::<FromAgent>(s).unwrap() {
        FromAgent::Reply { id, body } => (id, body),
        m => panic!("expected a reply, got {m:?}"),
    }
}

#[test]
fn routed_requests_fail_with_fixed_codes() {
    let rig = Rig::new();
    let mut server = rig.server();
    let state_of = |run: &str| AgentRequest::Run {
        run: run_id(run),
        body: RunRequest::State,
    };

    // No such run.
    let mut s = raw_cli(&rig, &mut server, 7, state_of("run-x"));
    assert_eq!(
        reply_of(&mut server, &mut s),
        (
            RequestId(7),
            AgentReply::Error {
                code: ErrorCode::NoSuchRun
            }
        )
    );

    // The supervisor leaves before replying.
    let mut a = rig.supervisor("run-a");
    let mut seen = Seen::default();
    pump(&mut server, &mut [&mut a], &mut seen, |s| s.connected(0));
    let mut s = raw_cli(&rig, &mut server, 8, state_of("run-a"));
    pump(&mut server, &mut [&mut a], &mut seen, |s| {
        !s.messages(0).is_empty()
    });
    drop(a);
    assert_eq!(
        reply_of(&mut server, &mut s),
        (
            RequestId(8),
            AgentReply::Error {
                code: ErrorCode::RunGone
            }
        )
    );

    // The supervisor never replies: Timeout, and a late reply is dropped.
    let mut b = rig.supervisor("run-b");
    let mut seen = Seen::default();
    pump(&mut server, &mut [&mut b], &mut seen, |s| s.connected(0));
    let mut s = raw_cli(&rig, &mut server, 9, state_of("run-b"));
    pump(&mut server, &mut [&mut b], &mut seen, |s| {
        !s.messages(0).is_empty()
    });
    rig.clock.advance(Duration::from_secs(10));
    assert_eq!(
        reply_of(&mut server, &mut s),
        (
            RequestId(9),
            AgentReply::Error {
                code: ErrorCode::Timeout
            }
        )
    );
    let FromAgent::Routed { id, .. } = seen.messages(0)[0].clone() else {
        panic!("expected a routed request");
    };
    b.send(&ToAgent::Reply {
        id,
        body: RunReply::State(state("run-b")),
    })
    .unwrap();
    for _ in 0..20 {
        server.poll(TICK).unwrap();
    }
    assert!(!readable(&s), "nothing more for the asker");

    // Requests for the agent itself surface as events and are answered.
    let mut s = raw_cli(&rig, &mut server, 10, AgentRequest::Status);
    let mut seen = Vec::new();
    pump_server(&mut server, &mut seen, |s| {
        s.iter().any(|e| matches!(e, Event::Request { .. }))
    });
    let Some(Event::Request { conn, id, body }) = seen
        .iter()
        .find(|e| matches!(e, Event::Request { .. }))
        .cloned()
    else {
        unreachable!()
    };
    assert_eq!((id, body), (RequestId(10), AgentRequest::Status));
    assert!(server.reply(conn, id, AgentReply::Ok));
    assert_eq!(
        reply_of(&mut server, &mut s),
        (RequestId(10), AgentReply::Ok)
    );
}

#[test]
fn a_reconnecting_supervisor_replaces_its_old_connection() {
    let rig = Rig::new();
    let mut server = rig.server();
    let mut old = rig.supervisor("run-a");
    let mut seen = Seen::default();
    pump(&mut server, &mut [&mut old], &mut seen, |s| s.connected(0));
    // After a re-exec the new image connects before the old fd is noticed.
    let mut new = rig.supervisor("run-a");
    let mut seen = Seen::default();
    pump(&mut server, &mut [&mut old, &mut new], &mut seen, |s| {
        s.connected(1) && !s.left().is_empty()
    });
    assert_eq!(seen.left(), [CloseReason::Replaced]);
    assert_eq!(server.runs().collect::<Vec<_>>(), [&run_id("run-a")]);
    assert_eq!(server.push(&block()), 1);
    pump(&mut server, &mut [&mut old, &mut new], &mut seen, |s| {
        s.messages(1).len() == 1
    });
    assert!(seen.messages(0).is_empty());
}

#[test]
fn the_client_reconnects_with_backoff_from_1_to_30_seconds() {
    let rig = Rig::new();
    let mut client = rig.supervisor("run-a");
    let start = rig.clock.now_ms();
    // No agent: each attempt fails and the wait doubles up to 30 s.
    let mut waits = Vec::new();
    for _ in 0..8 {
        assert!(client.poll(Duration::ZERO).unwrap().is_empty());
        let at = client.retry_at().unwrap().as_millis();
        waits.push((at - rig.clock.now_ms()) / 1000);
        // Not due yet: nothing happens.
        rig.clock
            .advance(Duration::from_millis(at - rig.clock.now_ms() - 1));
        client.poll(Duration::ZERO).unwrap();
        assert_eq!(client.retry_at().unwrap().as_millis(), at);
        rig.clock.advance(Duration::from_millis(1));
    }
    assert_eq!(waits, [1, 2, 4, 8, 16, 30, 30, 30]);
    assert!(rig.clock.now_ms() > start);

    // The agent comes up: the next due attempt connects, and the backoff
    // resets.
    let mut server = rig.server();
    let mut seen = Seen::default();
    pump(&mut server, &mut [&mut client], &mut seen, |s| {
        s.connected(0)
    });
    client.send(&ToAgent::RunState(state("run-a"))).unwrap();
    pump(&mut server, &mut [&mut client], &mut seen, |s| {
        s.server.iter().any(|e| matches!(e, Event::Report { .. }))
    });

    // The agent goes away (a restart): the client notices, retries 1 s
    // later and is back once a new agent listens.
    drop(server);
    let mut events = Vec::new();
    for _ in 0..ROUNDS {
        events.extend(client.poll(TICK).unwrap());
        if !events.is_empty() {
            break;
        }
    }
    assert_eq!(
        events,
        [ClientEvent::Disconnected {
            reason: CloseReason::Closed
        }]
    );
    assert!(client.send(&ToAgent::RunState(state("run-a"))).is_err());
    let due = client.retry_at().unwrap();
    assert_eq!(due.as_millis() - rig.clock.now_ms(), 1000);
    let mut server = rig.server();
    // Not before it is due.
    for _ in 0..5 {
        assert!(client.poll(TICK).unwrap().is_empty());
    }
    assert!(!client.is_connected());
    rig.clock.advance(Duration::from_secs(1));
    let mut seen = Seen::default();
    pump(&mut server, &mut [&mut client], &mut seen, |s| {
        s.connected(0)
    });
    assert!(client.is_connected());
}

#[test]
fn a_cli_request_to_no_agent_is_unreachable() {
    let rig = Rig::new();
    assert_eq!(
        CliRequest::new("cli-rev").send(&rig.path, AgentRequest::Status),
        Err(CloseReason::Unreachable)
    );
}

fn readable(s: &UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    let mut fd = libc::pollfd {
        fd: s.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd.
    unsafe { libc::poll(&mut fd, 1, 0) == 1 }
}

trait NowMs {
    fn now_ms(&self) -> u64;
}
impl NowMs for ManualClock {
    fn now_ms(&self) -> u64 {
        use aswap_proto::clock::Clock;
        self.now().as_millis()
    }
}
