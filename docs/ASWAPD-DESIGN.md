# aswapd: hub daemon, TUI usage reading, hot updates and a modular core

Status: accepted direction (M20), revision 2 after Wolf's review of PR #60.
Supersedes DESIGN.md's "one refresh owner + SSH followers" design and the
"only `src/refresh.rs` may use reqwest" rule in AGENTS.md/CLAUDE.md.

## 1. Hard rules

1. **aswap never talks to an AI provider.** No HTTP, no OAuth refresh (delete
   `src/refresh.rs` and `reqwest`), no `codex app-server` JSON-RPC (usage,
   `model/list`, reset redemption), no custom request of any kind. Provider
   CLIs make every provider request, including their own token refresh.
2. **Usage comes from the real TUI.** `aswapd` runs each account's provider
   TUI (`claude`, `codex`, `agy`) in a PTY, types `/usage` (or the kind's
   equivalent) and parses the rendered screen. Headless `-p /usage` is out.
3. **One hub.** aswapd runs on instantfill-vm. Canonical credentials live
   there, in Postgres, behind a `TokenStore` trait (files for tests and
   single-machine use). Other machines never refresh and never poll. SSH
   `aswap sync` goes.
4. **Modular core.** One declarative manifest per account kind and harness
   kind, implementations behind traits, no provider `match` arms outside the
   kinds crate.
5. **Clean tests.** Fake provider TUIs, a shared testkit, synthetic golden
   screens, real-TUI validation, and a guard that the binaries contain no HTTP
   client.
6. **No legacy cruft.** No compatibility shims, old-format readers or dual
   code paths after cutover. The one-shot `aswapd import` is the only bridge,
   and it is deleted after cutover (P19). Rewriting is preferred over carrying
   old structure.

## 2. Decisions (Wolf, 2026-12-19)

| # | decision |
|---|---|
| D1 | aswapd runs as a dedicated system user `aswapd`; admin via `sudo -u aswapd aswapd ...` |
| D2 | Fresh hub logins for Claude and Codex (no refresh token is ever copied between machines); agy logins, labels and settings come from `aswapd import` |
| D3 | Codex reset redemption (M19) is a TUI action in aswapd driving "Redeem reset", off by default; the pure `decide` rule is kept |
| D4 | Codex model eligibility (M17): harvest the CLI's own model cache from the hub home; unknown = eligible; explicit model rejection still excludes |
| D5 | The agy weekly keeper moves into aswapd and types its prompt into the agy TUI; off by default |
| D6 | `--activate-live` and the client `auto watch` monitor are dropped; every launch goes through `aswap run` (PATH wrappers via `ASWAP_*_BIN`) |
| D7 | Persistent TUIs with recycling; `per-poll` lifecycle available per kind |
| D8 | Client database auth: scram-sha-256 per host role over Tailscale, pg_hba pinned to the host's /32, password from sops |
| D9 | Clients: Linux and macOS. Hub: Linux (NixOS) |
| D10 | "server" is instantfill-vm: the hub replaces the current owner on the same machine |
| D11 | The CLIs choose when to refresh; aswap accepts it and measures client 401s during shadow |
| D12 | agy clients get access-only tokens like the others; agy's reload-after-401 behaviour is verified in the real-harness tier before cutover |

## 3. Target layout

One Cargo workspace, two binaries (`aswap` on every machine, `aswapd` on the hub).

```
crates/
  aswap-core/     pure, no I/O: KindId, Account, Usage/Window/Cached, health,
                  selection policy, reset::decide, keeper::decide, Manifest
                  schema + validation, Screen (text grid)
  aswap-kinds/    kinds/{claude,codex,agy}/{manifest.toml, mod.rs, screen.rs,
                  creds.rs}; registry(); the ONLY crate that names a provider
  aswap-pty/      OS layer: PTY, process hygiene (setsid, PDEATHSIG, pgroup
                  kill, non-reaping exit probe), vt100 -> Screen, harness kinds,
                  step driver, exec handoff (memfd / unlinked file, fd map,
                  CLOEXEC, probe, fallback)
  aswap-proto/    local control plane: message enums, CONTROL_PROTOCOL and
                  HANDOFF_PROTOCOL numbers, HandoffState, frame codec, Unix
                  socket client/server with peer-uid checks
  aswap-store/    TokenStore (hub) + HubView (client) traits; FileStore, PgStore;
                  crypto (AES-256-GCM, X25519 sealing), migrations
  aswap/          client: run supervisor (event loop), launch views, session
                  tracking, limit evidence, leases, switch gate, retention,
                  display/waybar, `aswap agent`, `aswap enroll`, `aswap upgrade`
  aswapd/         daemon: harness pool, scheduler, harvester, requests,
                  publisher, actions (reset, keeper); `login`, `capture`,
                  `selftest`, `import` (deleted in P19)
  aswap-testkit/  fake-tui binary + scenarios, temp homes/stores/Postgres,
                  golden helpers, structure + no-HTTP guards (dev only)
nix/  home-manager.nix (client, agent, upgrade trigger)
      nixos-aswapd.nix  (hub: Postgres, roles, aswapd service, upgrade trigger)
```

`core` <- `kinds`, `pty`, `proto`, `store` <- `aswap`, `aswapd` (aswapd uses
`proto` only for `HandoffState`). Structural guards:
provider names appear only in `aswap-kinds` and test data; no source file
over 1000 lines.

### Port or rewrite, per current module

| module (lines) | fate |
|---|---|
| `refresh.rs` (937), `coordination.rs` (2664), `update.rs` (721), `provider.rs` (1268) | deleted (`access_only` transforms rewritten in `kinds/*/creds.rs`; `Provider` replaced by `KindId` + registry) |
| `runner.rs` (3362) | **rewritten** as a single-threaded event-loop supervisor (`aswap/src/supervise/`): required for handoff (section 9) |
| `terminal.rs` (1731) | PTY plumbing **ported** to `aswap-pty`; limit/auth/model screen text **ported** into `kinds/*/screen.rs` |
| `usage.rs` (2817) | types, health and selection **ported** to core (with #53's pure policy split); cache/backoff/polling **rewritten** in the aswapd scheduler; RPC deleted |
| `claude_usage.rs` (1795) | headless runner deleted; text, reset-spec and timezone parsing **ported** to `kinds/claude/screen.rs` over `Screen` |
| `agy.rs` (2546), `agy_keeper.rs` (1191) | **rewritten** as `kinds/agy` (manifest-driven) and an aswapd action; renewal and headless quota deleted; `keeper::decide` ported |
| `reset.rs` (4548) | `decide` **ported** to core; journal + port **rewritten** small as an aswapd TUI action |
| `shared.rs` (2004) | **rewritten**: one generic view builder driven by the manifest `home` section; legacy history migration deleted |
| `store.rs` (1591), `rename.rs` (168) | **rewritten**: accounts live in the hub; local dirs keyed by account UUID, so rename is a single DB update and the rename journal goes |
| `limits.rs` (1625), `session.rs` (1169) | **ported**, provider specifics moved behind `AccountKind` |
| `live.rs` (449) + #53 `live/darwin.rs`, `switch_gate.rs` (803) | **ported** as is |
| `retention.rs` (909) | **ported** for finished views only; `legacyHomes` archiving deleted |
| `models.rs` (651) | **rewritten** (D4) |
| `display.rs`, `identity.rs` | **ported** (identity hashing into kinds) |
| `main.rs` (1280) | **rewritten** CLI; no `sync`, `restore`, `reauth`, `update`, `gc` legacy verbs |

No new binary reads `state.json`, profile dirs or `sync.log`; old stores are
read only by `aswapd import`.

## 4. Account kind manifest and traits

Each kind is one TOML file embedded with `include_str!`, validated by a unit
test. Facts about the provider live in the manifest; behaviour that needs
code is named there and implemented behind the trait.
`crates/aswap-kinds/kinds/claude/manifest.toml`:

```toml
[kind]
id = "claude"
binary = "claude"
binary_env = "ASWAP_CLAUDE_BIN"
versions = ">=2.1.81"                   # validated by the real-harness tier

[home]
env = "CLAUDE_CONFIG_DIR"               # agy: flag = "--gemini_dir={home}"
credentials = [".credentials.json"]     # harvested, sealed, never shared
account_config = { file = ".claude.json", private_keys = [
  "oauthAccount", "primaryApiKey", "customApiKeyResponses", "userID",
  "anonymousId", "hasCompletedOnboarding" ],
  private_prefixes = ["account", "auth", "oauth", "organization", "subscription"] }
shared = "rest"

[credentials]
access_only = "claude-sentinel"         # named impl in creds.rs
expiry = { pointer = "/claudeAiOauth/expiresAt", unit = "ms" }
identity = ["/oauthAccount/accountUuid", "/oauthAccount/organizationUuid"]
refresh_lead_s = 240                    # the CLI refreshes itself inside this window

[harness]
kind = "tui-pty"
env = { DISABLE_AUTOUPDATER = "1" }
size = [160, 50]
lifecycle = "persistent"
recycle_after_s = 21600
ready = { any = ['(?m)^\s*>\s'], timeout_s = 90 }
login_required = ['Select login method', 'Please run /login', 'OAuth error']
dialogs = [
  { match = 'Do you trust the files in this folder', keys = ["Enter"] },
  { match = 'Choose the text style',               keys = ["Enter"] },
]

[usage]
steps = [ { type = "/usage" }, { key = "Enter" },
          { wait = '(?i)current week', timeout_s = 30 } ]
dismiss = ["Escape"]
parser = "claude-usage-v1"
interval_s = 900
floor_s = 300                           # per login identity, forced reads included

[run]
new_session = ["--session-id", "{session}"]
resume = ["--resume", "{session}"]
limit_screen = "claude-limit-v1"
transcripts = "projects/*/{session}.jsonl"
```

Codex: `home.env = "CODEX_HOME"`, `credentials = ["auth.json"]`,
`access_only = "codex-external-tokens"` (`chatgptAuthTokens`, empty refresh
token), expiry from the access JWT `exp`, a seeded `config.toml` with
`check_for_update_on_startup = false`, usage via `/status` or `/usage`
(whichever the pinned version has; the real-harness tier decides),
`parser = "codex-status-v1"`, `resume = ["resume", "{session}"]`,
`[actions.redeem_reset]` steps (D3). Agy: `home.flag = "--gemini_dir={home}"`,
`env = { XDG_CONFIG_HOME = "{home}/xdg", DBUS_SESSION_BUS_ADDRESS = "" }`,
`credentials = ["antigravity-cli/antigravity-oauth-token"]`,
`parser = "agy-usage-v1"`, `[actions.keeper]` steps (D5).

```rust
pub trait AccountKind: Send + Sync + 'static {
    fn manifest(&self) -> &Manifest;
    fn identity(&self, creds: &Secret, account_config: Option<&Value>) -> Option<IdentityHash>;
    fn expires_at(&self, creds: &Secret) -> Option<u64>;
    fn access_only(&self, creds: &Secret) -> Result<Secret>;        // no refresh-capable field survives
    fn read_usage(&self, screen: &Screen, now: u64) -> ScreenRead;  // Usage | NotYet | LoginRequired | Unrecognized
    fn classify(&self, screen: &Screen) -> Vec<RunEvent>;           // limit / expired login / model rejected
    fn transcript_event(&self, entry: &Value, since: SystemTime) -> Option<RunEvent> { None }
    fn resume_args(&self, session: &SessionId, original: &[OsString]) -> Result<Vec<OsString>>;
}
pub trait HarnessKind: Send + Sync {         // "tui-pty", "interactive-pty", "passthrough"
    fn launch(&self, spec: &LaunchSpec) -> Result<Box<dyn Harness>>;
    fn adopt(&self, state: &HarnessState, fds: &mut FdMap) -> Result<Box<dyn Harness>>; // after handoff
}
pub trait Harness: Send {
    fn screen(&self) -> Screen;
    fn send(&mut self, keys: &[Key]) -> Result<()>;
    fn wait(&mut self, until: &dyn Fn(&Screen) -> bool, deadline: MonoTime) -> Result<Screen, WaitErr>;
    fn liveness(&mut self) -> Liveness;      // never reaps early
    fn stop(self: Box<Self>, grace: Duration);
    fn freeze(&mut self) -> Result<HarnessState>; // handoff: fds + pids, no reads pending
}
```

Adding a provider = a manifest, a `mod.rs`, goldens, a registry line, and a
pass of the real-harness tier.

## 5. TokenStore and Postgres schema

```rust
pub trait TokenStore: Send + Sync {          // hub: aswapd (+ admin subset)
    fn lease_daemon(&self, host: &str) -> Result<DaemonLease>;
    fn accounts(&self) -> Result<Vec<AccountRow>>;
    fn upsert_account(&self, a: &AccountSpec) -> Result<AccountId>;
    fn set_state(&self, id: AccountId, s: AccountState) -> Result<()>;
    fn secret(&self, id: AccountId) -> Result<Option<(Generation, Secret)>>;
    fn put_secret(&self, id: AccountId, expect: Generation, s: &Secret) -> Result<Generation>; // CAS
    fn publish_access(&self, id: AccountId, g: Generation, rows: &[SealedFor]) -> Result<()>;
    fn put_usage(&self, id: AccountId, u: &UsageRow) -> Result<()>;
    fn hosts(&self) -> Result<Vec<HostRow>>;
    fn take_requests(&self, after: RequestId) -> Result<Vec<Request>>;
    fn subscribe(&self) -> Result<Box<dyn Subscription>>;
}
pub trait HubView: Send + Sync {             // every machine, least privilege
    fn accounts(&self) -> Result<Vec<AccountRow>>;
    fn settings(&self) -> Result<Settings>;
    fn usage(&self) -> Result<Vec<UsageRow>>;
    fn access(&self, id: AccountId) -> Result<Option<SealedAccess>>; // own host only
    fn request(&self, r: &NewRequest) -> Result<()>;                // poll | limit_hit | auth_rejected | model_rejected
    fn heartbeat(&self, rev: &str) -> Result<()>;
    fn subscribe(&self) -> Result<Box<dyn Subscription>>;
}
```

`FileStore` implements both over a 0700 directory (flock, inotify/kqueue);
`PgStore` uses the synchronous `postgres` crate (as #59). Schema v1:

```sql
CREATE TABLE aswap_accounts (id uuid PRIMARY KEY, kind text NOT NULL, label text NOT NULL,
  identity bytea, reserved boolean NOT NULL DEFAULT false,
  state text NOT NULL CHECK (state IN ('active','login','needs_login','disabled')),
  updated_at timestamptz NOT NULL DEFAULT now(), UNIQUE (kind, label));
CREATE TABLE aswap_secrets (account uuid PRIMARY KEY REFERENCES aswap_accounts ON DELETE CASCADE,
  generation bigint NOT NULL, key_id text NOT NULL, nonce bytea NOT NULL,
  ciphertext bytea NOT NULL, harvested_at timestamptz NOT NULL);
CREATE TABLE aswap_hosts (name text PRIMARY KEY, pubkey bytea NOT NULL CHECK (octet_length(pubkey) = 32),
  enrolled_at timestamptz NOT NULL DEFAULT now(), last_seen timestamptz, rev text);
CREATE TABLE aswap_access (account uuid REFERENCES aswap_accounts ON DELETE CASCADE,
  host text REFERENCES aswap_hosts ON DELETE CASCADE, generation bigint NOT NULL,
  expires_at timestamptz, eph_pub bytea NOT NULL, nonce bytea NOT NULL,
  ciphertext bytea NOT NULL, PRIMARY KEY (account, host));
CREATE TABLE aswap_usage (account uuid PRIMARY KEY REFERENCES aswap_accounts ON DELETE CASCADE,
  version bigint NOT NULL, observed_at timestamptz, attempted_at timestamptz NOT NULL,
  body jsonb, error_class text, next_poll timestamptz);   -- normalized Usage; no ids/emails
CREATE TABLE aswap_settings (key text PRIMARY KEY, value jsonb NOT NULL);
CREATE TABLE aswap_requests (id bigserial PRIMARY KEY, host text NOT NULL DEFAULT session_user,
  account uuid REFERENCES aswap_accounts ON DELETE CASCADE,
  kind text NOT NULL CHECK (kind IN ('poll','limit_hit','auth_rejected','model_rejected')),
  at timestamptz NOT NULL DEFAULT now(), handled_at timestamptz);
CREATE TABLE aswap_events (id bigserial PRIMARY KEY, at timestamptz NOT NULL DEFAULT now(),
  account uuid, kind text NOT NULL, code text);            -- fixed codes only, capped
CREATE TABLE aswap_daemon (one boolean PRIMARY KEY DEFAULT true CHECK (one), host text NOT NULL,
  pid integer NOT NULL, rev text NOT NULL, started_at timestamptz, heartbeat_at timestamptz);
```

Triggers `NOTIFY aswap, '<table>:<account>:<generation|version>'` on writes to
access, usage, accounts, settings and requests (no secret in payloads).
NOTIFY is not durable: listeners resync by generation/version on reconnect.

**Encryption.** `aswap_secrets` is sealed with the hub master key
(AES-256-GCM, random nonce, `key_id`, AAD `account|secret|generation`; #59's
`crypto.rs`). `aswap_access` rows are sealed per host: ephemeral X25519 to the
host's enrolled key, HKDF-SHA256, AES-256-GCM, AAD `host|account|generation`
(all in `ring`). The master key is a sops secret readable only by `aswapd`;
each host key is generated by `aswap enroll` and never leaves the host. A
dump, a backup or a stolen client password yields no refresh token and only
that host's access tokens.

**Roles** (`nixos-aswapd.nix`; PUBLIC loses CONNECT, as in #59):

| role | auth | rights |
|---|---|---|
| `aswapd` | unix peer | owner of everything |
| `aswap_admin` | unix peer (wolf on the hub) | accounts, settings, hosts; requests insert; nothing in `aswap_secrets`/`aswap_access` |
| `aswap_client` (group) | – | SELECT accounts, settings, usage, `aswap_daemon`; SELECT own `aswap_access` (RLS `host = session_user`); INSERT own requests (RLS); UPDATE own `aswap_hosts.last_seen, rev` |
| `aswap_host_<name>` | scram over tailscale0 pinned to the /32 (D8); the hub's wolf user via unix peer | member of `aswap_client` |

#59's address policy (unix socket, loopback, Tailscale ranges only; refused
before connecting) and statement timeouts are kept.

## 6. aswapd

NixOS system service, user `aswapd` (D1), homes in
`/var/lib/aswapd/homes/<kind>/<identity>` (0700), provider binaries from the
module's pinned packages, `MemoryMax`, `KillMode=control-group`,
`Type=notify`.

**Singleton**: `pg_advisory_lock` on a dedicated connection plus the
`aswap_daemon` row (pid, rev), heartbeat 10 s. A second instance exits.

**One harness per login identity** (aliases share it, so a login is polled
and refreshed once):

```
Down -> Starting -> (dialogs) -> Ready <-> Polling
          |                       |-> Recycling (age, RSS cap, pinned binary changed) -> Starting
          |-> NeedsLogin (login_required matched: account needs_login, event, no restart)
          `-> Wedged (timeout, unknown modal, exit) -> Down, backoff 30 s .. 30 min (3/h then stop)
```

Starts are staggered (one per 5 s), at most two polls at once. Polls run at
`interval_s`, on requests (`floor_s` per identity; a passed window reset
bypasses the interval once), and **refresh-driven** at `expires_at -
refresh_lead_s`, because the TUI refreshes itself before an API call inside
that lead (D11). If the harvested expiry has not moved by `expires_at - 60 s`
the TUI restarts; still unchanged at expiry → `refresh-stalled`, health stale.

**Reading usage**: the step driver types the steps, waits, snapshots the
screen, calls `read_usage`, sends `dismiss`. `Unrecognized` keeps the last
usage (stale) and records `screen-unrecognized` with the parser id and a
SHA-256 of the normalized screen. Raw screens are never logged;
`aswapd capture` writes one to a private 0600 file on the hub only.

**Harvesting**: inotify on each home's credential directories
(`IN_MOVED_TO`, `IN_CLOSE_WRITE`) plus a 30 s stat sweep, debounced 200 ms.
On change: parse; reject with `identity-mismatch` unless `identity()` matches
the account; if bytes changed, `put_secret` (CAS, generation + 1),
`access_only`, seal per enrolled host, `publish_access` in the same
transaction (NOTIFY fires). Account-bound config is harvested alike. At
startup a home whose credential file parses and matches is harvested (the
CLI is its only writer); a missing or corrupt home is materialized from
`aswap_secrets`.

**Requests**: `poll` → poll (floor permitting); `limit_hit` → poll now;
`auth_rejected` → if a newer generation exists republish, else poll to
confirm, and a login screen means `needs_login`; `model_rejected` → catalog
(D4).

**Admin**: `sudo -u aswapd aswapd login <kind> <label>` pauses that
identity's harness, runs the TUI in the foreground in its home for the
provider's own login flow, harvests, resumes; `aswap status` prints this
command for `needs_login` accounts. `aswap admin hosts add <name> <pubkey>`
(role `aswap_admin`) registers a host and creates its role. `aswap auto ...`
writes `aswap_settings`.

## 7. Control plane

**Hub data plane: Postgres + LISTEN/NOTIFY over Tailscale (recommended), not
gRPC to aswapd.** The rule bans provider requests, not HTTP in general, so
gRPC is allowed in principle, but:
- Postgres already provides per-host authentication (D8), row-level
  authorization, durability and push. With gRPC, aswapd would need mTLS or
  its own tokens per host, authorization code, a persistence story for
  clients while aswapd restarts, and stream resync logic: more code, more
  attack surface, same result.
- Clients keep working (mirror, last usage) when aswapd is restarting or
  upgrading, because the database, not the daemon, is the source.
- `tonic` brings `hyper`, `h2`, `tower` and an async runtime into every
  binary. The no-HTTP guard would weaken to a provider-domain guard, which
  cannot see URLs built at runtime. Keeping no HTTP stack at all keeps rule 1
  mechanically checkable.
- Cost: one TCP connection per host, the `postgres` crate's internal tokio.

**Local control plane: one Unix socket per user per machine, owned by
`aswap agent`**, speaking length-prefixed JSON (not gRPC over UDS, not
postcard). aswapd does not use it: the hub daemon talks only to Postgres.
- Socket: `$XDG_RUNTIME_DIR/aswap/agent.sock` (macOS
  `$TMPDIR/aswap-<uid>/agent.sock`), 0600 in a 0700 dir. The agent checks
  every peer with `SO_PEERCRED` (Linux) / `getpeereid` (macOS): same uid only.
  There are no per-supervisor sockets.
- Frames: `u32` big-endian length (max 1 MiB) + one `serde_json` value of a
  typed enum from `aswap-proto`. First frame both ways:
  `Hello { protocol: u32, rev, role: Supervisor { lease } | Cli }`. **Exact
  protocol match** or the connection ends with `version-mismatch`: no
  old-format readers (rule 6).
- **Supervisors** (`aswap run`) hold one persistent connection. Agent →
  supervisor pushes: `Rotated { account, generation }` (after the agent
  rewrote that run's view), `UsageChanged`, `SettingsChanged`, `UpgradeNow
  { exe }`, and routed CLI requests. Supervisor → agent: `Report { account,
  event }` (→ outbox → `aswap_requests`), `RunState` (account, session,
  rev, deferred-upgrade reason) and replies.
- **CLI commands** (`status`, `list`, `switch`, `usage --refresh`,
  `sessions`, `upgrade`) are short-lived clients. A request aimed at one
  run (e.g. `sessions --json` details, `upgrade` status of a session) is
  routed by the agent over that supervisor's connection; the CLI never
  talks to a supervisor directly.
- **Agent down**: supervisors keep running on their last state and the
  mirror files (re-read on change via inotify/kqueue), queue reports in the
  mirror outbox directory, and reconnect with backoff 1–30 s. CLI commands
  fall back to reading the mirror read-only and say the agent is down.
- **Across re-exec**: a supervisor does not pass its connection fd; it
  reconnects after its own handoff and re-sends `RunState`. The agent keeps
  its listening fd across its own re-exec (accepted connections drop and
  clients reconnect).
- Why not gRPC/UDS: the supervisor is a single-threaded poll loop whose
  every fd must be accounted for across an exec (section 9); an async
  runtime with its own threads and fds works against that. JSON over a
  socket is debuggable with `socat`, uses crates we already have, and serde
  types are shared with the handoff state.

## 8. Clients and auto-switching

Every machine, the hub included, runs **`aswap agent`** (Home Manager user
service, launchd on macOS):
- one connection as `aswap_host_<name>`, `LISTEN aswap`, TCP keepalive 15 s,
  reconnect 1–30 s backoff, full resync by generation/version;
- the **mirror** `$XDG_DATA_HOME/aswap/hub/`: `accounts.json`, `settings.json`,
  `usage.json`, `access/<account>.json` (decrypted access-only, 0600), each
  temp + rename;
- on a new generation, rewrites every live launch view of that account under
  the view locks (today's hand-out) and pushes `Rotated` to those supervisors
  over their connections; usage and settings changes are pushed the same way;
- an outbox for reports made offline; heartbeat with its rev every 60 s.

Supervisors get state pushed by the agent and fall back to the mirror files
when it is down; `status`, `list`, `sessions` and `waybar` ask the agent, or
read the mirror when it is down. A supervisor reads the hub directly once if
the mirror is older than 120 s and the agent is absent. `aswap usage
--refresh` asks the agent, which inserts `poll` requests and replies when
the new usage versions arrive (up to 30 s). Launch views: private access-only auth file (Claude reload
sentinel, Codex `chatgptAuthTokens`, agy access token: D12), everything else
shared; MCP OAuth records stay per machine.

`aswap run --auto <kind> -- args`:
1. choose with `core::select` from mirror usage (threshold, prefer, reserved,
   rejected-for-this-run, aliases); build the view; launch `interactive-pty`;
2. watch `classify()` on the screen tap and `transcript_event()` on the
   tracked transcript (today's evidence, redraw and confirmation rules);
3. on a limit: report `limit_hit`, block the account for the run, take the
   local switch gate, choose again, swap the view's auth, resume the exact
   session; aswapd's immediate re-poll reaches every machine within a second;
4. on an auth error: a newer generation than the view started with is a
   rotation race (reload, resume on the same account, max three per run);
   otherwise report `auth_rejected`, exclude for the run, switch;
5. hub unreachable: mirror usage (shown stale) and last tokens until they
   expire; then stop the provider, keep the session id, print the resume
   command. Never local polling or refresh.

## 9. Hot update without losing sessions

Goal: a deploy replaces the code running every supervisor, the agent and
aswapd, while every provider process, its PTY, its conversation and the
user's terminal continue untouched.

### Options

| | **re-exec in place** (recommended) | #53 holder + policy worker | kill + resume |
|---|---|---|---|
| provider process | untouched (same parent PID) | untouched | restarted |
| in-flight turn, tool calls, subagents | kept | kept | lost |
| what updates | all supervisor code | only the policy surface | everything |
| old code lifetime | until next safe point (seconds) | the session's whole life (days): PTY, tracker, parsers, store stay old | none |
| compatibility burden | one state struct, exact protocol match | a worker protocol kept compatible across releases (rule 6 violation) | none |
| risk | new image fails during takeover | low | redraw misread as evidence (2026-11-14 incident), visible restart |

Re-exec gives full updates without touching the provider; #53's design
updates too little and keeps legacy code alive; kill + resume loses work.
Kill + resume stays only as the user-visible end of a refused handoff: the
session keeps its old image until it ends.

### Supervisor shape (prerequisite)

The rewritten supervisor is one thread running a `poll(2)` loop over: user
stdin, PTY master, its agent connection, a self-pipe for
signals, and timers on `CLOCK_MONOTONIC` (a `MonoTime` that serializes; it is
system-wide and survives exec). The provider is forked **by that thread**:
`PR_SET_PDEATHSIG` fires when the forking *thread* dies, and execve keeps the
exec'ing thread, so fork and exec on the same thread is an invariant (test
P13). Helper work (/proc scans, transcript reads) runs on short-lived
threads that hold no handoff fd and are idle at a safe point. Output to the
user and input to the master go through bounded userspace queues the loop
owns.

### Handoff sequence

1. **Trigger**: `UpgradeNow { exe }` pushed by the agent over the
   supervisor's connection (`aswap upgrade` asks the agent to do this).
2. **Trust and probe**: `exe` must be in `/nix/store` or owned by the user or
   root and not writable by others (#53's rule). Run `exe handoff-probe`
   (empty environment, 5 s): it prints `{protocol, rev}`. Refuse unless
   `protocol == HANDOFF_PROTOCOL`. Refusal = deferred: the session keeps this
   image to its end; status shows `old rev, deferred: protocol`.
3. **Safe point**: no switch, restart, gate ticket, store lock or poll in
   progress; provider running; output and input queues flushed (bounded 2 s,
   else retry in 5 s). The loop stops reading stdin and the master; anything
   arriving now waits in the kernel tty/PTY buffers (a provider writing more
   than the PTY buffer simply blocks for the few ms of the handoff).
4. **Serialize** `HandoffState` (below) to a memfd (Linux; sealed
   `F_SEAL_WRITE|F_SEAL_GROW|F_SEAL_SHRINK`) or an unlinked 0600 temp file in
   the private runtime dir (macOS; a pipe could block past 64 KiB). Checksum
   included.
5. **Dry decode**: `exe handoff-probe --check <fd>` decodes and validates the
   state (fds present with the recorded dev/inode) without side effects.
   Failure → refuse as in 2.
6. **Fallback**: open the running image for a return trip (Linux
   `open("/proc/self/exe", O_PATH)`, for `execveat`; macOS: its store path,
   which the old generation keeps alive) and record it in the state.
7. **Exec**: block all signals; clear `FD_CLOEXEC` on exactly the fds in the
   state's fd map (PTY master, handoff fd, lease/lock fds, fallback fd; the
   agent connection is closed, not passed); `execve(exe, ["aswap", "__resume", "--handoff-fd", N],
   original_env)`. Same PID: the provider stays our child, its PDEATHSIG does
   not fire, the liveness record (pid + start ticks) stays valid, flock and
   POSIX locks survive, termios (raw mode) is a property of the tty and
   survives. Pending signals stay pending across exec (mask is inherited).
8. **execve failed** (ENOENT, ENOEXEC, E2BIG): restore `FD_CLOEXEC`, unblock
   signals, continue on the old image, report `exec-failed`.
9. **Takeover** in the new image: verify checksum and protocol; adopt fds
   (fstat matches the recorded dev/inode), set `FD_CLOEXEC` again, install
   signal handlers, unblock signals. Then the **commit point**: the first
   read from the master. Any failure before it (decode, adopt, panic hook)
   execs back to the fallback image with the same state, which the old
   binary understands (same protocol). After it, errors are ordinary
   runtime errors.
10. **Resume**: re-read the window size and `TIOCSWINSZ` the master, send
    `SIGWINCH` to the provider's process group so it redraws, and open a
    redraw guard (as after a resume: screen evidence inside it does not
    count). Update the liveness record's `rev`, reconnect to the agent,
    send `RunState` with the new rev (the agent's upgrade report), continue
    the loop.

Child exit during the handoff: SIGCHLD stays pending and the zombie is
reaped by the new image, so the exit status is not lost. Ctrl-C typed
during it is an ordinary byte in the tty buffer (raw mode).

### HandoffState (versioned by `HANDOFF_PROTOCOL`, exact match)

Kind, account id, view path and generation, history label; original argv,
env and cwd; session id and tracker state (transcript path, offsets,
anchors, subagent cursors); limit evidence and pending screen evidence;
run-scoped rejected accounts; restart and rotation-race counters with their
windows; timers as `MonoTime`; original termios (restored at exit) and last
window size; provider pid, pgid and start ticks; fd map (purpose → fd, dev,
inode); fallback image. Not included: the vt100
screen (rebuilt from the forced redraw), caches (re-read from the mirror).
A test snapshots a schema fingerprint of `HandoffState` and fails if it
changes without bumping `HANDOFF_PROTOCOL`.

### Agent and aswapd

The same `aswap-pty` handoff code serves both. **Agent**: state is its
listening fd (kept, so `agent.sock` never disappears), outbox cursor, mirror
generations and pending routed requests; accepted connections and the
Postgres connection are dropped and re-established (supervisors and CLIs
reconnect; resync by generation). **aswapd**: safe point
= no poll or action in flight (wait up to 60 s); state = per harness (pid,
pgid, master fd, state-machine state, timers, last generation) and the
request cursor. DB connections are re-opened and the advisory lock
re-taken (the `aswap_daemon` row keeps the same pid, and systemd runs a
single instance); inotify watches are recreated followed by a full harvest
sweep, so a rotation during the handoff is caught. Each harness gets the
same `SIGWINCH` redraw and returns to Ready via `dismiss`. `sd_notify`
`RELOADING=1` before and `READY=1` after (same `MAINPID`).

### Deploy triggers

- **Hub (nixos-rebuild switch)**: the module keeps `/etc/aswapd/current`
  pointing at the package; `aswapd.service` has `restartIfChanged = false;
  reloadIfChanged = true; ExecReload = "kill -HUP $MAINPID"`. The switch
  updates `/etc` before reloading units, so on `SIGHUP` aswapd hands off to
  `/etc/aswapd/current/bin/aswapd` (no socket: aswapd's only interfaces are
  Postgres and signals).
- **Clients (Home Manager, Linux and macOS)**: the agent unit sets
  `X-RestartIfChanged=false`; `home.activation.aswapUpgrade` (after
  `writeBoundary`) runs `<new pkg>/bin/aswap upgrade --exe <new pkg>/bin/aswap`,
  which tells the agent over `agent.sock`; the agent hands itself off,
  then pushes `UpgradeNow` to every connected supervisor (one per 2 s) and
  reports per-session outcomes from their `RunState` after they reconnect. A watch on the profile's `bin/aswap` symlink (inotify/kqueue,
  plus a 60 s check) covers manual `nix profile` installs.
- **Rollback**: a Nix rollback is just another handoff to an older store
  path; allowed when the protocol matches, deferred otherwise.

`update.rs` (download, SHA-256/Ed25519 verify, staged swap, rollback) is
deleted: Nix installs binaries; aswap only hands off to them.

## 10. Failure modes

| failure | handling |
|---|---|
| `aswap agent` down | supervisors run on last state + mirror files, queue reports, reconnect 1–30 s; CLIs read the mirror and say so |
| aswapd down, Postgres up | clients use the mirror; status shows daemon heartbeat age; systemd restarts it |
| Postgres down / hub offline / client partitioned | agent backs off, outbox queues, runs continue until token expiry, then stop with the resume command |
| CLI rotates and revokes the old access token in seconds | harvest < 1 s, NOTIFY < 1 s, view rewrite; sentinel reload; rotation-race resume as backstop |
| TUI never refreshes before expiry | refresh-driven poll, restart at expiry − 60 s, `refresh-stalled`, health stale |
| provider changes its screen | `screen-unrecognized`, last usage stale, never a guessed number; pinned versions; real-harness tier gates bumps |
| unknown modal / onboarding | dialog rules; Wedged with backoff; stop after 3/h with an event |
| login expired or revoked | `needs_login`, excluded; status prints the `aswapd login` command |
| wrong account in a home | `identity-mismatch`, nothing published |
| second aswapd | advisory-lock singleton; it exits |
| master key lost | `aswapd rekey --from-homes` (homes hold plaintext creds) else re-login |
| client key lost | re-enroll; its access rows are replaced |
| TUI memory growth | recycle on RSS cap and age; `MemoryMax` |
| handoff: probe/dry decode fails, protocol differs | deferred; session finishes on the old image |
| handoff: exec fails | continue on old image |
| handoff: new image fails before commit | exec back to the fallback image |
| handoff: new image crashes after commit | ordinary crash: PTY closes, provider gets SIGHUP; covered by the 2-upgrade soak test and staged rollout (agent and one session first) |
| clock skew | hub clock in rows; client clock only for display |

## 11. Reuse from #59 and #53, and deletions

**#59 (feat/postgres-store), mined, not merged**: keep `crypto.rs`,
`migrations.rs` (one transaction, advisory lock, refuse newer), the address
policy and statement timeouts from `postgres.rs`, `nixos-postgres.nix`
(extended into `nixos-aswapd.nix`), test patterns from `tests/storage.rs`.
Drop `mirror.rs`, `aswap_refresh_owner`, the key/value `StorageBackend`
surface, `storage migrate/verify` (import covers the one-shot need) and the
Home Manager `refreshOwner` assertion.

**#53 (wolf/unix-supervision-review), mined, not merged**: keep
`child_process::exited_unreaped`, the Linux-only `PR_SET_PDEATHSIG` guard,
`live/darwin.rs` (macOS boot UUID, process birth times), the pure
`policy::Decision`/`Candidate` split (into `core::select`) and its
trusted-executable rule (handoff step 2). Drop the holder/worker
`hot_update/` machinery: superseded by section 9.

**Deleted**: `refresh.rs`, `coordination.rs`, `update.rs`, `provider.rs`,
`tests/refresh.rs`, `tests/sync.rs`, `tests/update.rs`, the Python fixtures,
`reqwest`, headless usage runners, `usage.rs` fetch/RPC, `models.rs` RPC,
`reset.rs` app-server port, agy renewal, `--activate-live`/`auto watch`,
`sync`/`restore`/`reauth`/`update` verbs and their Home Manager options,
legacy history migration and `legacyHomes`, `tests/no_direct_http_usage.rs`
(replaced by the stronger guard). After cutover (P19): `aswapd import`.

## 12. Tests

**Testkit.** `fake-tui`: a Rust binary playing a scenario TOML: screens
(ANSI text rendered at the PTY size), transitions on input, timers (slow
start, wedge), side effects (rewrite its credential file = rotation, delete
it = logout, exit codes), a continuous numbered output stream (to detect lost
or duplicated bytes across a handoff) and a log of received input. It stands
in for every kind via `ASWAP_*_BIN`. Plus `TempHome`, `TempStore`, `TempPg`
(initdb + postgres on a unix socket, from the dev shell / Nix checks),
synthetic credential builders (fake JWTs, `example.invalid` emails).

**Golden screens** (synthetic only):
`crates/aswap-kinds/tests/screens/<kind>/<parser>/<case>.screen` +
`.expect.json`, hand-authored after the real layout, rendered through vt100 at
80×24 and 200×60. Every parser id named by a manifest has a golden per
outcome (test-enforced).

**Tiers**
1. core: unit and property tests (selection, decide rules, manifest
   validation, control/handoff serde and schema fingerprints).
2. kinds: goldens; `access_only` leaves no refresh-capable field (property
   test over random JSON); identity hashing.
3. pty/proto: harness lifecycle against fake-tui (dialogs, wedge, pgroup kill, no
   zombies, PDEATHSIG fork/exec-thread invariant); `agent.sock` peer checks,
   exact-protocol refusal, routed requests, supervisors surviving an agent
   restart and reconnecting.
4. store: one conformance suite for FileStore and PgStore; RLS (host A cannot
   read host B's access rows, any secret, or insert requests as B); NOTIFY on
   every write; newer schema refused.
5. aswapd with fake-tui: rotation → harvested, sealed, notified;
   identity-mismatch; needs_login; refresh-stalled; recycle; singleton.
6. **handoff**: a fake-tui session streaming numbered output while input is
   typed survives **two consecutive upgrades** (A → B → C: same PIDs, no lost
   or duplicated bytes, input delivered, termios restored at exit, lease
   unchanged, a limit failover works afterwards); **downgrade refusal**
   (candidate reports another protocol → deferred, session unaffected);
   exec failure → continues; decode failure in the new image → returns to the
   old; child exit during handoff → status reported. aswapd: harnesses
   survive, a rotation written mid-handoff is harvested. Linux in Nix checks;
   macOS on a darwin builder.
7. end to end: TempPg + aswapd + two agents + `aswap run --auto` on fake-tui:
   failover + exact resume, rotation delivered < 2 s, hub killed → stale and
   clean stop at expiry, outbox replay, HM-style upgrade trigger.
8. **real-harness tier** (pinned Nix provider versions, isolated homes, outside
   the Nix sandbox because the TUIs need network):
   - **R0, no login, runnable anywhere** (`just real-tui`, a non-sandboxed CI
     job): each kind starts in an empty home, dialogs are handled, the logged-
     out state is detected as `login_required`, `/usage` logged out yields
     `LoginRequired`/`NotYet` (never a usage), `versions` matches, the
     interactive harness passes keys through, no processes survive. Runs on
     every provider version bump before the bump merges.
   - **R1, real logins, hub only** (`sudo -u aswapd aswapd selftest --real`):
     for every account and manifest: ready, dialogs, `/usage` parses, values
     cross-checked against the old owner's readings during shadow (used %
     ± 2, resets ± 2 min), a refresh harvested and delivered to an enrolled
     test host, agy's reload-after-401 (D12), codex `/status` vs `/usage`
     choice, reset/keeper action screens reached without confirming. Results
     are pass/fail with fixed codes; screens, tokens and emails are never
     printed, logged or committed. **Every manifest and parser must pass R1
     before cutover**, and again before each provider bump is deployed.

**No-HTTP guard** (testkit test + Nix check): `cargo metadata` for `aswap`
and `aswapd` (normal + build deps) contains none of `reqwest hyper h2 ureq
isahc curl curl-sys attohttpc surf http-body hyper-util tower-http tonic`;
`crates/*/src` (not test data) has no `https?://` to anthropic.com,
claude.ai, claude.com, openai.com, chatgpt.com, google.com, googleapis.com and
no `TcpStream::connect`/`UdpSocket`; `strings` of the built binaries has no
`reqwest`/`hyper::`.

## 13. Cutover on instantfill-vm (current owner = hub, D10)

0. **Deploy freeze**: every machine stays on 0.2.2-preview.agy.12 until step 5.
   Old-release sessions cannot hand off (no protocol); they are restarted with
   resume at step 5.
1. **Hub infra** on instantfill-vm next to the running owner (wolf's user
   service): `nixos-aswapd.nix` with Postgres, roles, master key, firewall on
   tailscale0, `aswapd` user; service disabled.
2. **Accounts**: `sudo -u aswapd aswapd login` for each Claude and Codex
   account (D2). `sudo aswapd import --from ~wolf/.local/share/aswap` opens
   the old store read-only as root, drops to `aswapd`, and imports agy
   logins, labels, reserved flags and auto settings. Nothing is written to
   the old store.
3. **Shadow ≥ 2 days**: start aswapd; clients still on SSH sync. R1 runs
   (including the cross-check); watch `screen-unrecognized`, wedges,
   `refresh-stalled`, memory, handoff on a `nixos-rebuild switch`.
4. **Enroll** dev-wolf, laptops and wolf@instantfill-vm: `aswap enroll`,
   `aswap admin hosts add`, agent in observe mode (mirror, no view rewrites).
5. **Switch**: stop the old owner service and every follower's sync; deploy
   the new release everywhere (HM `hub = { host, passwordFile, keyFile }`
   replaces `syncHost`/`refreshOwner`); restart running sessions with resume.
6. **Rollback window, 7 days**: the old store is untouched on the same
   machine. Rollback = old release + restart the old owner service +
   `syncHost` on clients (its Claude/Codex refresh tokens were not rotated by
   anyone else, but may still have aged out: re-login there if so).
7. **Decommission**: remove the old store and its user service, close the
   M8/M10/M18 sync items, then P19 deletes `aswapd import` and the shadow
   cross-check.

## 14. Phases (PR-sized; parallel groups marked)

Merge or close #48–#51 before P0; #53 and #59 are mined, not merged.

| id | PR | depends on | group |
|---|---|---|---|
| P0 | Workspace skeleton: crate moved to `crates/aswap` unchanged; empty crates; flake builds all | – | serial |
| P1 | Delete `refresh.rs`, `reqwest`, `update.rs`; no-HTTP guard; rewrite AGENTS/CLAUDE rules | P0 | A |
| P2 | aswap-core: types, Screen, manifest schema, `select`, `reset::decide`, `keeper::decide` | P0 | A |
| P3 | aswap-pty: PTY, hygiene, vt100, step driver, harness kinds | P2 | B |
| P4 | aswap-testkit: fake-tui + scenarios, Temp*, structure guards (warn-only until P11) | P0 | A |
| P5a/b/c | kinds: claude / codex / agy (manifest, AccountKind, parsers, creds, goldens) | P2, P4 | B (3 workers) |
| P6a | aswap-store: traits, FileStore, crypto, sealing, conformance suite | P2 | B |
| P6b | PgStore: schema v1, roles, RLS, NOTIFY, address policy; Postgres part of `nixos-aswapd.nix` | P6a | C |
| P7 | aswap-proto: messages, codec, agent-owned `agent.sock`, frames, Hello, peer checks, push + routing, reconnect | P2 | B |
| P8 | Real-harness tier R0 (no login) for all kinds | P3, P5a–c | C |
| P9a | aswapd core: singleton, harness pool, scheduler, usage publish | P3, P5a, P6a | C |
| P9b | aswapd harvester, per-host publish, requests, `login`/`capture`/`import`/`hosts` | P9a, P6b | D |
| P10 | `aswap agent`, `enroll`, mirror, view rewrite, outbox; status/list/waybar/sessions | P6b, P7 | D |
| P11a | Supervisor rewrite: single-thread event loop on kind traits (fake-tui parity) | P3, P5a, P7 | C |
| P11b | Client run/auto on the mirror; reports; delete headless/RPC/renewal/per-store polling; guards hard | P10, P11a | E |
| P12 | Handoff core in aswap-pty (state fd, CLOEXEC map, probe, fallback) + supervisor handoff + tests | P11a | D |
| P13 | Handoff for agent and aswapd; `aswap upgrade`; HM activation + NixOS reload triggers | P12, P9b, P10 | E |
| P14 | Delete SSH sync and its HM options; client HM module; aswapd NixOS service | P10, P11b | E |
| P15 | aswapd actions: Codex reset via TUI (D3), agy keeper (D5), Codex model cache (D4) | P9b, P5b, P5c | E |
| P16 | Real-harness tier R1 (`aswapd selftest --real`) + shadow cross-check script | P9b, P8 | E |
| P17 | End-to-end suite, cutover runbook, DESIGN/README/AGENTS rewrite | P11b, P13, P14 | F |
| P18 | Cutover (section 13; ops) | P16 green on all kinds, P17 | G |
| P19 | Delete `aswapd import` and the shadow cross-check | P18 + 7 days | H |

Groups run in parallel within themselves. Critical path: P0 → P2 → P3 →
P11a → P12 → P13 → P17 → P18. Most parallel point: group B (P3, P5a–c, P6a,
P7: six workers).

## 15. Remaining questions

1. **Memory budget**: how many accounts per kind should instantfill-vm hold
   persistent TUIs for? Rec: budget 400 MiB per Claude/agy TUI and 150 MiB per
   Codex TUI; switch a kind to `per-poll` above 12 GiB total.
2. **Automatic handoff on every deploy?** Rec: yes, automatic (agent first,
   then sessions one per 2 s); `aswap upgrade --hold` pauses it on a machine.
