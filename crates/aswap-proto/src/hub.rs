//! The hub link's messages (agent ⇄ aswapd; spec section 7, "Hub link").
//!
//! The transport (TCP + Noise) is P7b; these are the frames it carries, in
//! the same codec as the local socket. A link starts with the agent's
//! [`Hello`] and the hub's [`Greeting`]; then the agent sends [`ToHub`] and
//! the hub [`FromHub`]. Nothing depends on a frame arriving exactly once:
//! after a reconnect the agent sends [`Resync`] and the hub answers with
//! everything newer.
use crate::ids::{Generation, HostName, RequestId};
use crate::protocol::{Protocol, VersionMismatch};
use crate::types::{
    Accounts, Ack, AssignRequest, Assignment, Block, Done, ErrorCode, Evidence, Queued, Reload,
    RunEnded, RunState, SessionRow, Settings, SwitchOrder, Unblock, UpgradeNow, UsageUpdate,
};
use aswap_core::AccountId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

/// The agent's first frame (frozen across protocol numbers).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: Protocol,
    pub rev: String,
    pub host: HostName,
}

/// The hub's protocol matches; the link is open.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    pub protocol: Protocol,
    pub rev: String,
    /// The hub's Unix time, for clock-skew reports.
    pub hub_time: u64,
}

/// The hub's first frame (frozen across protocol numbers).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Greeting {
    Welcome(Welcome),
    VersionMismatch(VersionMismatch),
}

/// An account's access-only credentials (never a refresh-capable field:
/// the kind's `access_only` produced them). Opaque here; `Debug` never
/// shows the content.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AccessCreds(pub serde_json::Value);
impl fmt::Debug for AccessCreds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AccessCreds(<redacted>)")
    }
}

/// A newer generation of an account's credentials, for the mirror.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Access {
    pub account: AccountId,
    pub generation: Generation,
    pub creds: AccessCreds,
}

/// The generation of one account's credentials an agent holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldAccess {
    pub account: AccountId,
    pub generation: Generation,
}

/// The usage version of one account an agent holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldUsage {
    pub account: AccountId,
    pub version: u64,
}

/// After every (re)connect: what the agent holds, so that the hub sends
/// everything newer, and this host's live runs for the registry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resync {
    pub access: Vec<HeldAccess>,
    pub usage: Vec<HeldUsage>,
    pub settings_version: u64,
    pub accounts_version: u64,
    pub runs: Vec<RunState>,
}

/// A request from an agent to the hub.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "request", rename_all = "kebab-case")]
pub enum HubRequest {
    AssignRequest(AssignRequest),
    /// Read these accounts' usage now; empty: every account the host may use.
    PollRequest {
        accounts: Vec<AccountId>,
    },
    /// Admin hosts only.
    SetSettings {
        values: BTreeMap<String, serde_json::Value>,
    },
    /// The fleet's session registry.
    Sessions,
}

/// The hub's answer to a [`HubRequest`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "kebab-case")]
pub enum HubReply {
    Ok,
    Error { code: ErrorCode },
    Assigned(Assignment),
    Polled { usage: Vec<UsageUpdate> },
    Sessions { rows: Vec<SessionRow> },
}

/// Agent → hub, after the handshake.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ToHub {
    Resync(Resync),
    RunState(RunState),
    RunEnded(RunEnded),
    Evidence(Evidence),
    Ack(Ack),
    Done(Done),
    Request { id: RequestId, body: HubRequest },
    Ping,
    Pong,
}

/// Hub → agent, after the handshake.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum FromHub {
    Access(Access),
    Usage(UsageUpdate),
    Settings(Settings),
    Accounts(Accounts),
    Block(Block),
    Unblock(Unblock),
    SwitchOrder(SwitchOrder),
    Reload(Reload),
    Queued(Queued),
    UpgradeNow(UpgradeNow),
    Reply { id: RequestId, body: HubReply },
    Ping,
    Pong,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_creds_never_show_in_debug() {
        let access = Access {
            account: AccountId::new("acct-1").unwrap(),
            generation: Generation(3),
            creds: AccessCreds(serde_json::json!({"token": "synthetic-secret-value"})),
        };
        let shown = format!("{access:?}");
        assert!(!shown.contains("synthetic-secret-value"), "{shown}");
        assert!(shown.contains("redacted"));
    }
}
