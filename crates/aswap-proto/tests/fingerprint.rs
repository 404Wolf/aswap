//! Schema fingerprints: a change to any message's shape forces a protocol
//! bump.
//!
//! Every message type of a surface is serialized from fixed samples, one
//! per variant (a compile-time exhaustive match makes each new variant need
//! one), with every optional field set. The result is compared with the
//! golden `tests/schema/<surface>-v<N>.json` of the surface's current
//! protocol number N. A golden, once written, is never rewritten: if the
//! shape changed, bump the number (`LOCAL_PROTOCOL` / `HUB_PROTOCOL` in
//! src/protocol.rs) and write the new golden with
//! `ASWAP_BLESS_PROTOCOL=1 cargo test -p aswap-proto --test fingerprint`.
//! The handshake (`handshake.json`) is frozen for good: it must decode
//! across every protocol number.
//!
//! The goldens also round-trip: each decodes back to the same values.
use aswap_core::usage::{CreditStatus, Credits, ReadError, ResetCredit, UnverifiedLimit};
use aswap_core::{Account, AccountId, AccountState, Cached, IdentityHash, KindId, Usage, Window};
use aswap_proto::hub::{
    self, Access, AccessCreds, FromHub, HeldAccess, HeldUsage, HubReply, HubRequest, Resync, ToHub,
};
use aswap_proto::local::{
    self, AgentReply, AgentRequest, AgentStatus, FromAgent, HubLink, Role, RunReply, RunRequest,
    ToAgent,
};
use aswap_proto::types::*;
use aswap_proto::{
    Generation, HUB_PROTOCOL, HostName, LOCAL_PROTOCOL, Protocol, RequestId, RunId, SessionId,
    VersionMismatch,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// One type's samples, as JSON, and a check that they decode back.
struct Samples {
    name: &'static str,
    json: Value,
    round_trips: fn(&Value) -> Result<(), String>,
}

/// `cover!(Type; Pattern => sample, ...)`: one sample per variant. The
/// patterns must be exhaustive (a new variant fails to compile here) and
/// each sample must match its own pattern.
macro_rules! cover {
    ($ty:ty; $($pat:pat => $sample:expr),+ $(,)?) => {{
        let samples: Vec<$ty> = vec![$($sample),+];
        for s in &samples {
            match s { $($pat => ()),+ }
        }
        let mut _i = 0;
        $(
            assert!(matches!(&samples[_i], $pat), "{} sample {} is not {}", stringify!($ty), _i, stringify!($pat));
            _i += 1;
        )+
        samples_of::<$ty>(stringify!($ty), &samples)
    }};
}

/// Every variant of a fieldless enum.
macro_rules! units {
    ($ty:ident; $($v:ident),+ $(,)?) => {
        cover!($ty; $($ty::$v => $ty::$v),+)
    };
}

fn samples_of<T: serde::Serialize + serde::de::DeserializeOwned>(
    name: &'static str,
    samples: &[T],
) -> Samples {
    fn round_trips<T: serde::Serialize + serde::de::DeserializeOwned>(
        v: &Value,
    ) -> Result<(), String> {
        let back = serde_json::from_value::<Vec<T>>(v.clone()).map_err(|e| e.to_string())?;
        let again = serde_json::to_value(&back).unwrap();
        if again == *v {
            Ok(())
        } else {
            Err(format!("decoded and encoded again as {again}"))
        }
    }
    Samples {
        name,
        json: serde_json::to_value(samples).unwrap(),
        round_trips: round_trips::<T>,
    }
}

/// A struct's single sample.
fn one<T: serde::Serialize + serde::de::DeserializeOwned>(name: &'static str, s: T) -> Samples {
    samples_of(name, &[s])
}

fn account(s: &str) -> AccountId {
    AccountId::new(s).unwrap()
}
fn run() -> RunId {
    RunId::new("run-1").unwrap()
}
fn kind() -> KindId {
    KindId::new("fake").unwrap()
}

fn run_state() -> RunState {
    RunState {
        run: run(),
        kind: kind(),
        account: account("acct-a"),
        generation: Generation(4),
        session: Some(SessionId::new("session-1").unwrap()),
        phase: RunPhase::Idle,
        mode: RunMode::PinnedAuto {
            pinned: account("acct-a"),
        },
        rejected: vec![account("acct-c")],
        constraints: LaunchConstraints {
            model: Some("model-x".into()),
            family: Some("family-y".into()),
        },
        restarts_last_hour: 2,
        last_switch_at: Some(1_900_000_000),
        rev: "rev-1".into(),
    }
}

fn cached() -> Cached {
    let window = Window {
        name: "weekly".into(),
        used_percent: 42.5,
        resets_at: Some(1_900_100_000),
        duration_minutes: Some(10_080),
    };
    Cached {
        usage: Usage {
            windows: vec![window.clone()],
            credits: Some(Credits {
                balance: Some("12".into()),
                unlimited: Some(false),
            }),
            available_resets: Some(1),
            reset_credits: Some(vec![ResetCredit {
                id: "credit-1".into(),
                status: CreditStatus::Available,
                expires_at: Some(1_900_200_000),
                title: Some("title".into()),
                description: Some("description".into()),
            }]),
        },
        fetched_at: 1_900_000_000,
        fresh_until: Some(1_900_000_900),
        error: Some(ReadError::Timeout),
        unverified_limits: vec![UnverifiedLimit {
            window,
            observed_at: 1_899_999_000,
        }],
    }
}

fn usage_update() -> UsageUpdate {
    UsageUpdate {
        account: account("acct-a"),
        version: 9,
        cached: cached(),
    }
}

fn settings() -> Settings {
    Settings {
        version: 3,
        values: BTreeMap::from([("threshold".to_string(), serde_json::json!(90))]),
    }
}

fn accounts() -> Accounts {
    Accounts {
        version: 5,
        accounts: vec![AccountEntry {
            account: Account {
                id: account("acct-a"),
                kind: kind(),
                label: "label".into(),
                identity: Some(IdentityHash::new("sha256:0123abcd").unwrap()),
                reserved: true,
            },
            state: AccountState::NeedsLogin,
        }],
    }
}

fn evidence() -> Evidence {
    Evidence {
        run: run(),
        account: account("acct-a"),
        kind: kind(),
        class: EvidenceClass::Limit,
        source: EvidenceSource::Transcript,
        blocked_until: Some(1_900_000_500),
    }
}

fn order() -> SwitchOrder {
    SwitchOrder {
        run: run(),
        to_account: account("acct-b"),
        generation: Generation(2),
        when: When::AtIdle,
        deadline: 1_900_000_600,
    }
}

fn assign_request() -> AssignRequest {
    AssignRequest {
        run: run(),
        kind: kind(),
        mode: RunMode::Pinned {
            pinned: account("acct-a"),
        },
        rejected: vec![account("acct-c")],
        constraints: LaunchConstraints {
            model: Some("model-x".into()),
            family: Some("family-y".into()),
        },
    }
}

fn session_row() -> SessionRow {
    SessionRow {
        host: HostName::new("dev-host").unwrap(),
        state: run_state(),
        unreachable: true,
    }
}

fn values() -> BTreeMap<String, Value> {
    BTreeMap::from([("switch-interval".to_string(), serde_json::json!(5))])
}

/// Types both message sets carry.
fn shared() -> Vec<Samples> {
    vec![
        units!(RunPhase; Launching, Busy, Idle, Blocked, Switching, Degraded),
        units!(EvidenceClass; Limit, AuthRejected, ModelRejected),
        units!(EvidenceSource; Transcript, Screen),
        units!(When; Now, AtIdle),
        units!(Refusal; RestartCap, Rejected, ProviderExited),
        units!(AccountState; Active, Login, NeedsLogin, Disabled),
        units!(BlockReason; Limit, NeedsLogin),
        units!(ErrorCode; NoSuchRun, RunGone, Timeout, HubUnavailable, NotAdmin, Invalid, Unsupported),
        units!(ReadError; NeedsLogin, ProviderLimit, ScreenUnrecognized, Timeout, HarnessFailed),
        units!(CreditStatus; Available, Redeeming, Redeemed, Unknown),
        cover!(RunMode;
            RunMode::Auto => RunMode::Auto,
            RunMode::Pinned { .. } => RunMode::Pinned { pinned: account("acct-a") },
            RunMode::PinnedAuto { .. } => RunMode::PinnedAuto { pinned: account("acct-a") },
        ),
        cover!(Outcome;
            Outcome::Ok => Outcome::Ok,
            Outcome::Refused(_) => Outcome::Refused(Refusal::RestartCap),
        ),
        cover!(Assignment;
            Assignment::Account { .. } => Assignment::Account { account: account("acct-b"), generation: Generation(2) },
            Assignment::Wait => Assignment::Wait,
        ),
    ]
}

fn local_surface() -> Vec<Samples> {
    let mut all = shared();
    all.extend([
        cover!(HubLink;
            HubLink::Up => HubLink::Up,
            HubLink::Down => HubLink::Down,
            HubLink::VersionMismatch { .. } => HubLink::VersionMismatch { hub: Protocol(9) },
        ),
        cover!(RunRequest; RunRequest::State => RunRequest::State),
        cover!(RunReply;
            RunReply::State(_) => RunReply::State(run_state()),
            RunReply::Error { .. } => RunReply::Error { code: ErrorCode::RunGone },
        ),
        cover!(AgentRequest;
            AgentRequest::Status => AgentRequest::Status,
            AgentRequest::Sessions { .. } => AgentRequest::Sessions { all: true },
            AgentRequest::AssignRequest(_) => AgentRequest::AssignRequest(assign_request()),
            AgentRequest::PollRequest { .. } => AgentRequest::PollRequest { accounts: vec![account("acct-a")] },
            AgentRequest::SetSettings { .. } => AgentRequest::SetSettings { values: values() },
            AgentRequest::Upgrade { .. } => AgentRequest::Upgrade { exe: PathBuf::from("/nix/store/x/bin/aswap") },
            AgentRequest::Hold { .. } => AgentRequest::Hold { hold: true },
            AgentRequest::Run { .. } => AgentRequest::Run { run: run(), body: RunRequest::State },
        ),
        cover!(AgentReply;
            AgentReply::Ok => AgentReply::Ok,
            AgentReply::Error { .. } => AgentReply::Error { code: ErrorCode::NoSuchRun },
            AgentReply::Status(_) => AgentReply::Status(AgentStatus {
                rev: "rev-1".into(),
                hub: HubLink::VersionMismatch { hub: Protocol(9) },
                hold: true,
            }),
            AgentReply::Sessions { .. } => AgentReply::Sessions { rows: vec![session_row()] },
            AgentReply::Assigned(_) => AgentReply::Assigned(Assignment::Wait),
            AgentReply::Polled { .. } => AgentReply::Polled { usage: vec![usage_update()] },
            AgentReply::Run { .. } => AgentReply::Run { body: RunReply::State(run_state()) },
        ),
        cover!(ToAgent;
            ToAgent::RunState(_) => ToAgent::RunState(run_state()),
            ToAgent::RunEnded(_) => ToAgent::RunEnded(RunEnded { run: run() }),
            ToAgent::Evidence(_) => ToAgent::Evidence(evidence()),
            ToAgent::Ack(_) => ToAgent::Ack(Ack { run: run() }),
            ToAgent::Done(_) => ToAgent::Done(Done { run: run(), account: account("acct-b"), outcome: Outcome::Refused(Refusal::Rejected) }),
            ToAgent::Request { .. } => ToAgent::Request { id: RequestId(1), body: AgentRequest::Sessions { all: false } },
            ToAgent::Reply { .. } => ToAgent::Reply { id: RequestId(2), body: RunReply::State(run_state()) },
        ),
        cover!(FromAgent;
            FromAgent::SwitchOrder(_) => FromAgent::SwitchOrder(order()),
            FromAgent::Reload(_) => FromAgent::Reload(Reload { run: run(), account: account("acct-a"), generation: Generation(5) }),
            FromAgent::Queued(_) => FromAgent::Queued(Queued { run: run(), position: 2 }),
            FromAgent::Rotated(_) => FromAgent::Rotated(Rotated { run: run(), account: account("acct-a"), generation: Generation(5) }),
            FromAgent::Usage(_) => FromAgent::Usage(usage_update()),
            FromAgent::Settings(_) => FromAgent::Settings(settings()),
            FromAgent::Accounts(_) => FromAgent::Accounts(accounts()),
            FromAgent::Block(_) => FromAgent::Block(Block { account: account("acct-a"), reason: BlockReason::Limit, until: Some(1_900_000_700) }),
            FromAgent::Unblock(_) => FromAgent::Unblock(Unblock { account: account("acct-a") }),
            FromAgent::UpgradeNow(_) => FromAgent::UpgradeNow(UpgradeNow { exe: PathBuf::from("/nix/store/x/bin/aswap") }),
            FromAgent::Routed { .. } => FromAgent::Routed { id: RequestId(3), body: RunRequest::State },
            FromAgent::Reply { .. } => FromAgent::Reply { id: RequestId(4), body: AgentReply::Ok },
        ),
    ]);
    all
}

fn hub_surface() -> Vec<Samples> {
    let mut all = shared();
    all.extend([
        cover!(HubRequest;
            HubRequest::AssignRequest(_) => HubRequest::AssignRequest(assign_request()),
            HubRequest::PollRequest { .. } => HubRequest::PollRequest { accounts: vec![account("acct-a")] },
            HubRequest::SetSettings { .. } => HubRequest::SetSettings { values: values() },
            HubRequest::Sessions => HubRequest::Sessions,
        ),
        cover!(HubReply;
            HubReply::Ok => HubReply::Ok,
            HubReply::Error { .. } => HubReply::Error { code: ErrorCode::NotAdmin },
            HubReply::Assigned(_) => HubReply::Assigned(Assignment::Account { account: account("acct-b"), generation: Generation(2) }),
            HubReply::Polled { .. } => HubReply::Polled { usage: vec![usage_update()] },
            HubReply::Sessions { .. } => HubReply::Sessions { rows: vec![session_row()] },
        ),
        cover!(ToHub;
            ToHub::Resync(_) => ToHub::Resync(Resync {
                access: vec![HeldAccess { account: account("acct-a"), generation: Generation(4) }],
                usage: vec![HeldUsage { account: account("acct-a"), version: 9 }],
                settings_version: 3,
                accounts_version: 5,
                runs: vec![run_state()],
            }),
            ToHub::RunState(_) => ToHub::RunState(run_state()),
            ToHub::RunEnded(_) => ToHub::RunEnded(RunEnded { run: run() }),
            ToHub::Evidence(_) => ToHub::Evidence(evidence()),
            ToHub::Ack(_) => ToHub::Ack(Ack { run: run() }),
            ToHub::Done(_) => ToHub::Done(Done { run: run(), account: account("acct-b"), outcome: Outcome::Ok }),
            ToHub::Request { .. } => ToHub::Request { id: RequestId(1), body: HubRequest::Sessions },
            ToHub::Ping => ToHub::Ping,
            ToHub::Pong => ToHub::Pong,
        ),
        cover!(FromHub;
            FromHub::Access(_) => FromHub::Access(Access {
                account: account("acct-a"),
                generation: Generation(5),
                // Synthetic: the shape of an access-only credential file.
                creds: AccessCreds(serde_json::json!({"token": "synthetic-access", "expiresAt": 1_900_000_000u64})),
            }),
            FromHub::Usage(_) => FromHub::Usage(usage_update()),
            FromHub::Settings(_) => FromHub::Settings(settings()),
            FromHub::Accounts(_) => FromHub::Accounts(accounts()),
            FromHub::Block(_) => FromHub::Block(Block { account: account("acct-a"), reason: BlockReason::NeedsLogin, until: Some(1_900_000_700) }),
            FromHub::Unblock(_) => FromHub::Unblock(Unblock { account: account("acct-a") }),
            FromHub::SwitchOrder(_) => FromHub::SwitchOrder(order()),
            FromHub::Reload(_) => FromHub::Reload(Reload { run: run(), account: account("acct-a"), generation: Generation(5) }),
            FromHub::Queued(_) => FromHub::Queued(Queued { run: run(), position: 1 }),
            FromHub::UpgradeNow(_) => FromHub::UpgradeNow(UpgradeNow { exe: PathBuf::from("/nix/store/x/bin/aswapd") }),
            FromHub::Reply { .. } => FromHub::Reply { id: RequestId(4), body: HubReply::Ok },
            FromHub::Ping => FromHub::Ping,
            FromHub::Pong => FromHub::Pong,
        ),
    ]);
    all
}

fn handshake_surface() -> Vec<Samples> {
    vec![
        cover!(Role;
            Role::Supervisor { .. } => Role::Supervisor { run: run() },
            Role::Cli => Role::Cli,
        ),
        one(
            "local::Hello",
            local::Hello {
                protocol: Protocol(7),
                rev: "rev-1".into(),
                role: Role::Supervisor { run: run() },
            },
        ),
        cover!(local::Greeting;
            local::Greeting::Welcome(_) => local::Greeting::Welcome(local::Welcome { protocol: Protocol(7), rev: "rev-1".into() }),
            local::Greeting::VersionMismatch(_) => local::Greeting::VersionMismatch(VersionMismatch { protocol: Protocol(8) }),
        ),
        one(
            "hub::Hello",
            hub::Hello {
                protocol: Protocol(7),
                rev: "rev-1".into(),
                host: HostName::new("dev-host").unwrap(),
            },
        ),
        cover!(hub::Greeting;
            hub::Greeting::Welcome(_) => hub::Greeting::Welcome(hub::Welcome { protocol: Protocol(7), rev: "rev-1".into(), hub_time: 1_900_000_000 }),
            hub::Greeting::VersionMismatch(_) => hub::Greeting::VersionMismatch(VersionMismatch { protocol: Protocol(8) }),
        ),
    ]
}

/// `v` with every object's keys sorted, whatever serde_json's map order.
fn canonical(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let sorted: BTreeMap<&String, Value> =
                map.iter().map(|(k, v)| (k, canonical(v))).collect();
            Value::Object(sorted.into_iter().map(|(k, v)| (k.clone(), v)).collect())
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        v => v.clone(),
    }
}

fn schema_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/schema")
}

/// Compares `surface`'s samples with its golden `file`; writes a missing
/// golden when blessing; never rewrites one.
fn check(file: &str, bump: &str, surface: Vec<Samples>) {
    let mut names = std::collections::BTreeSet::new();
    let mut doc = serde_json::Map::new();
    for s in &surface {
        assert!(names.insert(s.name), "{} sampled twice", s.name);
        if let Err(e) = (s.round_trips)(&s.json) {
            panic!("{} does not round-trip: {e}", s.name);
        }
        doc.insert(s.name.to_string(), s.json.clone());
    }
    let text = serde_json::to_string_pretty(&canonical(&Value::Object(doc))).unwrap() + "\n";
    let path = schema_dir().join(file);
    match std::fs::read_to_string(&path) {
        Ok(golden) => {
            assert!(
                golden == text,
                "message shapes changed against tests/schema/{file}, which is frozen: {bump}, \
                 then write the new golden with ASWAP_BLESS_PROTOCOL=1"
            );
            // The golden decodes back into the same samples.
            let golden: serde_json::Map<String, Value> = serde_json::from_str(&golden).unwrap();
            for s in &surface {
                if let Err(e) = (s.round_trips)(&golden[s.name]) {
                    panic!("golden {} does not round-trip: {e}", s.name);
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            assert!(
                std::env::var_os("ASWAP_BLESS_PROTOCOL").is_some(),
                "no golden tests/schema/{file}: write it with ASWAP_BLESS_PROTOCOL=1"
            );
            std::fs::create_dir_all(schema_dir()).unwrap();
            std::fs::write(&path, text).unwrap();
        }
        Err(e) => panic!("reading tests/schema/{file}: {e}"),
    }
}

#[test]
fn local_socket_messages_match_their_protocol_number() {
    check(
        &format!("local-v{}.json", LOCAL_PROTOCOL.0),
        "bump LOCAL_PROTOCOL",
        local_surface(),
    );
}

#[test]
fn hub_link_messages_match_their_protocol_number() {
    check(
        &format!("hub-v{}.json", HUB_PROTOCOL.0),
        "bump HUB_PROTOCOL",
        hub_surface(),
    );
}

#[test]
fn the_handshake_is_frozen() {
    check(
        "handshake.json",
        "the handshake must decode across protocol numbers, so it never changes",
        handshake_surface(),
    );
}

#[test]
fn no_golden_is_ahead_of_its_protocol_number() {
    // A golden for a number above the current one means a bump was undone.
    for entry in std::fs::read_dir(schema_dir()).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        for (prefix, current) in [("local-v", LOCAL_PROTOCOL), ("hub-v", HUB_PROTOCOL)] {
            if let Some(n) = name
                .strip_prefix(prefix)
                .and_then(|r| r.strip_suffix(".json"))
            {
                let n: u32 = n.parse().unwrap();
                assert!(n <= current.0, "{name} is ahead of protocol {current}");
            }
        }
    }
}
