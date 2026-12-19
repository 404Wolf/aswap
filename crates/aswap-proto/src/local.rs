//! The local socket's messages (agent ⇄ supervisors and CLI commands; spec
//! section 7, "Local control plane").
//!
//! A connection starts with the client's [`Hello`] and the agent's
//! [`Greeting`]; after a `Welcome` the client sends [`ToAgent`] frames and
//! the agent sends [`FromAgent`] frames. Supervisors hold one persistent
//! connection; CLI commands connect, ask and leave. A request for one run
//! ([`AgentRequest::Run`]) is routed by the agent to that run's supervisor
//! as [`FromAgent::Routed`], and its [`ToAgent::Reply`] comes back to the
//! asker as [`AgentReply::Run`].
use crate::ids::{RequestId, RunId};
use crate::protocol::{Protocol, VersionMismatch};
use crate::types::{
    Accounts, Ack, AssignRequest, Assignment, Block, Done, ErrorCode, Evidence, Queued, Reload,
    Rotated, RunEnded, RunState, SessionRow, Settings, SwitchOrder, Unblock, UpgradeNow,
    UsageUpdate,
};
use aswap_core::AccountId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Who is connecting.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "kebab-case")]
pub enum Role {
    /// The supervisor of one run.
    Supervisor { run: RunId },
    /// A short-lived CLI command.
    Cli,
}

/// The client's first frame (frozen across protocol numbers).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: Protocol,
    pub rev: String,
    #[serde(flatten)]
    pub role: Role,
}

/// The agent's protocol matches; the connection is open.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    pub protocol: Protocol,
    pub rev: String,
}

/// The agent's first frame (frozen across protocol numbers).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Greeting {
    Welcome(Welcome),
    VersionMismatch(VersionMismatch),
}

/// A request to the agent itself, or (`Run`) to one run's supervisor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "request", rename_all = "kebab-case")]
pub enum AgentRequest {
    /// The agent's own state and its hub link (`aswap status`).
    Status,
    /// This host's runs, or the fleet's (`aswap sessions [--all]`).
    Sessions { all: bool },
    /// A new launch asks for an account (relayed to the hub).
    AssignRequest(AssignRequest),
    /// Read these accounts' usage now (`aswap usage --refresh`); empty: all.
    PollRequest { accounts: Vec<AccountId> },
    /// Change settings (`aswap auto ...`; admin hosts only).
    SetSettings {
        values: BTreeMap<String, serde_json::Value>,
    },
    /// Hand off to `exe` (`aswap upgrade`).
    Upgrade { exe: PathBuf },
    /// Pause or resume automatic upgrades on this host (`aswap upgrade --hold`).
    Hold { hold: bool },
    /// A request for one run, routed to its supervisor.
    Run { run: RunId, body: RunRequest },
}

/// A request the agent routes to one run's supervisor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "request", rename_all = "kebab-case")]
pub enum RunRequest {
    /// The run's current state.
    State,
}

/// A supervisor's answer to a [`RunRequest`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "kebab-case")]
pub enum RunReply {
    State(RunState),
    Error { code: ErrorCode },
}

/// The agent's hub link, as `Status` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "link", rename_all = "kebab-case")]
pub enum HubLink {
    Up,
    Down,
    /// The hub runs another protocol: this host runs degraded.
    VersionMismatch {
        hub: Protocol,
    },
}

/// The agent's answer to `Status`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentStatus {
    pub rev: String,
    #[serde(flatten)]
    pub hub: HubLink,
    /// Automatic upgrades are held on this host.
    pub hold: bool,
}

/// The agent's answer to an [`AgentRequest`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "kebab-case")]
pub enum AgentReply {
    Ok,
    Error {
        code: ErrorCode,
    },
    Status(AgentStatus),
    Sessions {
        rows: Vec<SessionRow>,
    },
    Assigned(Assignment),
    Polled {
        usage: Vec<UsageUpdate>,
    },
    /// A routed run's reply.
    Run {
        body: RunReply,
    },
}

/// Client → agent, after the handshake.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ToAgent {
    /// Supervisors only, for their own run.
    RunState(RunState),
    RunEnded(RunEnded),
    Evidence(Evidence),
    Ack(Ack),
    Done(Done),
    Request {
        id: RequestId,
        body: AgentRequest,
    },
    /// A supervisor's reply to a [`FromAgent::Routed`] request.
    Reply {
        id: RequestId,
        body: RunReply,
    },
}

/// Agent → client, after the handshake.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum FromAgent {
    SwitchOrder(SwitchOrder),
    Reload(Reload),
    Queued(Queued),
    /// The run's view was rewritten to a newer generation.
    Rotated(Rotated),
    Usage(UsageUpdate),
    Settings(Settings),
    Accounts(Accounts),
    Block(Block),
    Unblock(Unblock),
    UpgradeNow(UpgradeNow),
    /// A request for this supervisor's run; answer with [`ToAgent::Reply`].
    Routed {
        id: RequestId,
        body: RunRequest,
    },
    Reply {
        id: RequestId,
        body: AgentReply,
    },
}
