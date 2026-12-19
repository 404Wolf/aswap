//! Payloads shared by the local socket and the hub link (spec sections 7
//! and 8). Times are Unix seconds; monotonic instants never cross a process.
use crate::ids::{Generation, HostName, RunId, SessionId};
use aswap_core::{Account, AccountId, Cached, KindId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// What a run is doing, as its supervisor reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RunPhase {
    Launching,
    Busy,
    /// The provider waits for input: a safe point for an `AtIdle` order.
    Idle,
    /// Held by a limit (or a rejected login) until an order moves it.
    Blocked,
    /// Executing a switch order.
    Switching,
    /// Switched by a local decision while the hub was unreachable.
    Degraded,
}

/// How a run chooses its account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "kebab-case")]
pub enum RunMode {
    /// Any eligible account; moved on limits and threshold crossings.
    Auto,
    /// `--account X`: told about limits, never moved.
    Pinned { pinned: AccountId },
    /// `--account X --auto`: starts on X, moved like `Auto`.
    PinnedAuto { pinned: AccountId },
}

/// Launch constraints that limit the accounts a run may move to.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchConstraints {
    /// The model the run asked for, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The model family, for kinds whose quota is per family.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
}

/// One live run, as its supervisor reports it on start, on every change and
/// on resync. The hub's session registry keeps one row per run, adding the
/// host from the connection's identity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunState {
    pub run: RunId,
    pub kind: KindId,
    pub account: AccountId,
    /// The credential generation in the run's view.
    pub generation: Generation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionId>,
    pub phase: RunPhase,
    #[serde(flatten)]
    pub mode: RunMode,
    /// Accounts this run must not move to (run-scoped rejections).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejected: Vec<AccountId>,
    #[serde(default)]
    pub constraints: LaunchConstraints,
    /// Provider restarts in the last hour (the cap is 8).
    pub restarts_last_hour: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_switch_at: Option<u64>,
    /// The supervisor's build revision.
    pub rev: String,
}

/// A run has ended (its provider exited and the supervisor is done).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunEnded {
    pub run: RunId,
}

/// What a piece of evidence says.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EvidenceClass {
    Limit,
    AuthRejected,
    ModelRejected,
}

/// Where a supervisor saw the evidence: transcript evidence is trusted as
/// confirmed; screen evidence is confirmed by the hub (spec section 8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EvidenceSource {
    Transcript,
    Screen,
}

/// A supervisor's evidence about the account its run is on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    pub run: RunId,
    pub account: AccountId,
    pub kind: KindId,
    pub class: EvidenceClass,
    pub source: EvidenceSource,
    /// Until when the evidence says the account is held, if it says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_until: Option<u64>,
}

/// When a switch order is executed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum When {
    /// As soon as the provider is stopped.
    Now,
    /// At the run's next idle point.
    AtIdle,
}

/// Move a run to another account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchOrder {
    pub run: RunId,
    pub to_account: AccountId,
    /// The target account's credential generation to switch to.
    pub generation: Generation,
    pub when: When,
    /// Unix seconds; no `Done` by then and the hub reassigns the run.
    pub deadline: u64,
}

/// Resume on the same account with a newer generation (a rotation race:
/// the run's login was rejected while a newer one existed).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reload {
    pub run: RunId,
    pub account: AccountId,
    pub generation: Generation,
}

/// A run's place in the fleet gate's line while its order waits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Queued {
    pub run: RunId,
    /// 1 is next.
    pub position: u32,
}

/// The supervisor has received an order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ack {
    pub run: RunId,
}

/// Why a supervisor did not execute an order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Refusal {
    /// Eight restarts in the last hour.
    RestartCap,
    /// The target account was rejected for this run meanwhile.
    Rejected,
    /// The provider exited.
    ProviderExited,
}

/// How an order ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", content = "reason", rename_all = "kebab-case")]
pub enum Outcome {
    Ok,
    Refused(Refusal),
}

/// An order has ended, executed or refused.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Done {
    pub run: RunId,
    pub account: AccountId,
    pub outcome: Outcome,
}

/// The run's view now holds a newer generation of its account (the agent
/// rewrote it after an `Access` from the hub).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rotated {
    pub run: RunId,
    pub account: AccountId,
    pub generation: Generation,
}

/// An account's latest usage reading. `version` grows with every reading
/// the hub stores for the account.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageUpdate {
    pub account: AccountId,
    pub version: u64,
    pub cached: Cached,
}

/// Fleet settings (`aswap auto ...`), as key/value pairs (the hub stores
/// them so). `version` grows with every change.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    pub version: u64,
    pub values: BTreeMap<String, serde_json::Value>,
}

/// An account's login state on the hub.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AccountState {
    Active,
    /// An `aswapd login` is in progress.
    Login,
    NeedsLogin,
    Disabled,
}

/// One account as the hub lists it to a host (only accounts the host's
/// policy allows).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountEntry {
    #[serde(flatten)]
    pub account: Account,
    pub state: AccountState,
}

/// The hub's account list. `version` grows with every change.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Accounts {
    pub version: u64,
    pub accounts: Vec<AccountEntry>,
}

/// Why an account is blocked.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BlockReason {
    /// A confirmed usage limit.
    Limit,
    /// The login was rejected and the hub's TUI asks for a login.
    NeedsLogin,
}

/// A confirmed block on an account (and its aliases, each named).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Block {
    pub account: AccountId,
    pub reason: BlockReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<u64>,
}

/// A block has lapsed or been lifted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unblock {
    pub account: AccountId,
}

/// Hand off to a new build at the next safe point.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeNow {
    pub exe: PathBuf,
}

/// A new launch asks for an account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssignRequest {
    pub run: RunId,
    pub kind: KindId,
    #[serde(flatten)]
    pub mode: RunMode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejected: Vec<AccountId>,
    #[serde(default)]
    pub constraints: LaunchConstraints,
}

/// The answer to an [`AssignRequest`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "assignment", rename_all = "kebab-case")]
pub enum Assignment {
    Account {
        account: AccountId,
        generation: Generation,
    },
    /// No eligible account: wait until one frees up.
    Wait,
}

/// A run in the fleet's session registry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRow {
    pub host: HostName,
    pub state: RunState,
    /// The run's host has been disconnected (kept for 10 minutes).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unreachable: bool,
}

/// Why a request failed: fixed codes only, never a message from a peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ErrorCode {
    /// No connected supervisor has that run.
    NoSuchRun,
    /// The run's supervisor disconnected before replying.
    RunGone,
    /// No reply in time.
    Timeout,
    /// The hub is unreachable (or on another protocol).
    HubUnavailable,
    /// The host may not do this (settings and account changes need admin).
    NotAdmin,
    /// The request names something that does not exist or is malformed.
    Invalid,
    /// The receiver does not handle this request.
    Unsupported,
}
