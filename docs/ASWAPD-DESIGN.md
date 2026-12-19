# aswapd: hub daemon, fleet switching, TUI usage reading, hot updates, modular core

Status: accepted direction (M20), revision 3: fleet-wide switch orchestration
by aswapd, a direct Noise-over-TCP hub link, Postgres private to aswapd, and a
feature-parity inventory. Supersedes DESIGN.md's "one refresh owner + SSH
followers" design and the "only `src/refresh.rs` may use reqwest" rule in
AGENTS.md/CLAUDE.md.

## 1. Hard rules

1. **aswap never talks to an AI provider.** No HTTP, no OAuth refresh (delete
   `src/refresh.rs` and `reqwest`), no `codex app-server` JSON-RPC (usage,
   `model/list`, reset redemption), no custom request of any kind. Provider
   CLIs make every provider request, including their own token refresh.
2. **Usage comes from the real TUI.** `aswapd` runs each account's provider
   TUI (`claude`, `codex`, `agy`) in a PTY, types `/usage` (or the kind's
   equivalent) and parses the rendered screen. Headless `-p /usage` is out.
3. **One hub.** aswapd runs on instantfill-vm. Canonical credentials live
   there, behind a `TokenStore` trait (Postgres deployed; files for tests).
   Other machines never refresh and never poll. SSH `aswap sync` goes.
4. **Modular core.** One declarative manifest per account kind and harness
   kind, implementations behind traits, no provider `match` arms outside the
   kinds crate.
5. **Clean tests.** Fake provider TUIs, a shared testkit, synthetic golden
   screens, real-TUI validation, and a guard that the binaries contain no
   HTTP client.
6. **No legacy cruft.** No compatibility shims, old-format readers or dual
   code paths after cutover. The one-shot `aswapd import` is the only bridge,
   deleted after cutover (P19). Rewriting is preferred over carrying old
   structure. External interfaces that tools consume (`aswap list --json`
   schema 1, read by the Herdr Usage view) are features, not legacy, and keep
   their shape.

## 2. Decisions

| # | decision (Wolf, 2026-12-19 unless noted) |
|---|---|
| D1 | aswapd runs as a dedicated system user `aswapd`; admin via `sudo -u aswapd aswapd ...` |
| D2 | Fresh hub logins for Claude and Codex (no refresh token is ever copied between machines); agy logins, labels and settings come from `aswapd import` |
| D3 | Codex reset redemption (M19) is a TUI action in aswapd driving "Redeem reset", off by default; the pure `decide` rule is kept |
| D4 | Codex model eligibility (M17): harvest the CLI's own model cache from the hub home; unknown = eligible; explicit model rejection still excludes |
| D5 | The agy weekly keeper moves into aswapd and types its prompt into the agy TUI; off by default |
| D6 | `--activate-live` (with live-backups and `restore`) and the client `auto watch` monitor are dropped; every launch goes through `aswap run` (PATH wrappers via `ASWAP_*_BIN`) |
| D7 | Persistent TUIs with recycling; `per-poll` lifecycle per kind. Budget 400 MiB per Claude/agy TUI, 150 MiB per Codex TUI; a kind goes `per-poll` above 12 GiB total |
| D8 | (superseded by D14) |
| D9 | Clients: Linux and macOS. Hub: Linux (NixOS) |
| D10 | "server" is instantfill-vm: the hub replaces the current owner on the same machine |
| D11 | The CLIs choose when to refresh; aswap accepts it and measures client 401s during shadow |
| D12 | agy clients get access-only tokens like the others; agy's reload-after-401 is verified in the real-harness tier before cutover |
| D13 | Hot handoff runs automatically on every deploy: agent first, then sessions one per 2 s; `aswap upgrade --hold` pauses a machine |
| D14 | (rev 3) Agents talk to aswapd over one persistent TCP connection on Tailscale, Noise_IK with per-host static keys; no client touches Postgres |
| D15 | (rev 3) Postgres is aswapd's private store: unix socket only, no per-host roles, no RLS, no NOTIFY |
| D16 | (rev 3) aswapd orchestrates every account switch fleet-wide through one gate (5 s default, per kind); supervisors execute orders; a local decision is only the documented degraded mode |
| D17 | (rev 3) Codex `ordinaryUsageAllowed` is dropped unless the Codex `/usage` screen shows it; a held account surfaces through limit evidence |
| D18 | (rev 3) Load debit in `assign`: 10 points per run, configurable per kind (`aswap auto <kind> spread-debit N`) |
| D19 | (rev 4) Every dev container is its own enrolled host with its own tailnet node; a container without its own tailnet access is unsupported (section 7, Containers) |

## 3. Target layout

One Cargo workspace (P0 in flight), two binaries: `aswap` everywhere,
`aswapd` on the hub.

```
crates/
  aswap-core/     pure, no I/O: KindId, Account, Usage/Window/Cached, health,
                  select (one run) and assign (fleet, load-spread), gate
                  queue, reset::decide, keeper::decide, Manifest schema,
                  Screen (text grid)
  aswap-kinds/    kinds/{claude,codex,agy}/{manifest.toml, mod.rs, screen.rs,
                  creds.rs}; registry(); the ONLY crate that names a provider
  aswap-pty/      PTY, process hygiene (setsid, PDEATHSIG, pgroup kill,
                  non-reaping exit probe), vt100 -> Screen, harness kinds, step
                  driver, exec handoff (memfd / unlinked file, fd map, probe,
                  fallback)
  aswap-proto/    every wire message (local socket and hub link), protocol
                  numbers, HandoffState, frame codec, local Unix socket
                  (peer-uid checks), hub link (TCP + Noise_IK via `snow`)
  aswap-store/    TokenStore trait; PgStore (private Postgres), FileStore
                  (tests / single machine); crypto at rest; migrations
  aswap/          client: run supervisor (event loop), launch views, session
                  tracking, limit evidence, leases, degraded gate, retention,
                  display/waybar, `aswap agent`, `enroll`, `upgrade`
  aswapd/         daemon: harness pool, scheduler, harvester, hub listener,
                  session registry, orchestrator + fleet gate, actions
                  (reset, keeper); `login`, `hosts`, `capture`, `selftest`,
                  `import` (deleted in P19)
  aswap-testkit/  fake-tui + scenarios, temp homes/stores/Postgres, simulated
                  hosts, golden helpers, structure + no-HTTP guards (dev only)
nix/  home-manager.nix (client: agent, hub link, upgrade trigger)
      nixos-aswapd.nix (hub: private Postgres, aswapd service, upgrade trigger)
```

`core` <- `kinds`, `pty`, `proto`, `store` <- `aswap`, `aswapd`. Guards:
provider names only in `aswap-kinds` and test data; no source file over
1000 lines.

### Port or rewrite, per current module

| module (lines) | fate |
|---|---|
| `refresh.rs` (937), `coordination.rs` (2664), `update.rs` (721), `provider.rs` (1268) | deleted (`access_only` transforms rewritten in `kinds/*/creds.rs`; `Provider` replaced by `KindId` + registry) |
| `runner.rs` (3362) | **rewritten**: single-threaded event-loop supervisor that executes switch orders (sections 8, 10) |
| `switch_gate.rs` (803) | queue/spacing rule **ported** to `core::gate` (used by aswapd's fleet gate); the flock file gate **ported** as the degraded per-host gate |
| `usage.rs` (2817) | types, health, selection **ported** to core (with #53's pure policy split) and extended with fleet `assign`; polling/cache **rewritten** in aswapd; RPC deleted |
| `terminal.rs` (1731) | PTY plumbing **ported** to `aswap-pty`; limit/auth/model screen text **ported** into `kinds/*/screen.rs` |
| `claude_usage.rs` (1795) | headless runner deleted; text, reset-spec and timezone parsing **ported** to `kinds/claude/screen.rs` over `Screen` |
| `agy.rs` (2546), `agy_keeper.rs` (1191) | **rewritten** as `kinds/agy` and an aswapd action; renewal and headless quota deleted; `keeper::decide` ported |
| `reset.rs` (4548) | `decide` **ported** to core; journal + port **rewritten** small as an aswapd TUI action |
| `shared.rs` (2004) | **rewritten**: one generic view builder driven by the manifest `home` section; legacy history migration deleted |
| `store.rs` (1591), `rename.rs` (168) | **rewritten**: accounts live in the hub; local dirs keyed by account UUID, so rename is one DB update and the journal goes |
| `limits.rs` (1625), `session.rs` (1169) | **ported**, provider specifics behind `AccountKind` |
| `live.rs` (449) + #53 `live/darwin.rs` | **ported** |
| `retention.rs` (909) | **ported** for finished views; `legacyHomes` deleted |
| `models.rs` (651) | **rewritten** (D4) |
| `display.rs`, `identity.rs` | **ported** (identity hashing into kinds) |
| `main.rs` (1280) | **rewritten** CLI |

No new binary reads `state.json`, profile dirs or `sync.log`; old stores
are read only by `aswapd import`.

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
credentials = [".credentials.json"]     # harvested on the hub, never shared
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
idle = { any = ['(?m)^\s*>\s*$'], quiet_s = 5 }   # prompt visible, no output: switch point
transcripts = "projects/*/{session}.jsonl"
switch_interval_s = 5                   # fleet gate spacing for this kind
```

Codex: `home.env = "CODEX_HOME"`, `credentials = ["auth.json"]`,
`access_only = "codex-external-tokens"` (`chatgptAuthTokens`, empty refresh
token), expiry from the access JWT `exp`, a seeded `config.toml` with
`check_for_update_on_startup = false`, usage via `/status` or `/usage`
(whichever the pinned version has; the real-harness tier decides),
`parser = "codex-status-v1"`, `resume = ["resume", "{session}"]`,
`[actions.redeem_reset]` (D3). Agy: `home.flag = "--gemini_dir={home}"`,
`env = { XDG_CONFIG_HOME = "{home}/xdg", DBUS_SESSION_BUS_ADDRESS = "" }`,
`credentials = ["antigravity-cli/antigravity-oauth-token"]`,
`parser = "agy-usage-v1"` with model-family buckets, `resume =
["--conversation", "{session}"]`, `refuse_args = ["--gemini_dir",
"--app_data_dir"]`, `[actions.keeper]` (D5).

```rust
pub trait AccountKind: Send + Sync + 'static {
    fn manifest(&self) -> &Manifest;
    fn identity(&self, creds: &Secret, account_config: Option<&Value>) -> Option<IdentityHash>;
    fn expires_at(&self, creds: &Secret) -> Option<u64>;
    fn access_only(&self, creds: &Secret) -> Result<Secret>;        // no refresh-capable field survives
    fn read_usage(&self, screen: &Screen, now: u64) -> ScreenRead;  // Usage | NotYet | LoginRequired | Unrecognized
    fn classify(&self, screen: &Screen) -> Vec<RunEvent>;           // limit / expired login / model rejected / idle
    fn transcript_event(&self, entry: &Value, since: SystemTime) -> Option<RunEvent> { None }
    fn resume_args(&self, session: &SessionId, original: &[OsString]) -> Result<Vec<OsString>>;
    fn check_launch(&self, args: &[OsString], home: &Path) -> Result<LaunchConstraints>; // refused args, model/family, paid-credit settings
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

## 5. TokenStore and the private Postgres

Postgres is aswapd's own database (D15): unix socket, peer auth for the
`aswapd` user only, no TCP listener, no other roles, no RLS, no NOTIFY.
`FileStore` implements the same trait for tests and a single machine.

```rust
pub trait TokenStore: Send + Sync {
    fn lease_daemon(&self, host: &str) -> Result<DaemonLease>;             // advisory-lock singleton
    fn accounts(&self) -> Result<Vec<AccountRow>>;
    fn upsert_account(&self, a: &AccountSpec) -> Result<AccountId>;
    fn set_state(&self, id: AccountId, s: AccountState) -> Result<()>;
    fn secret(&self, id: AccountId) -> Result<Option<(Generation, Secret)>>;
    fn put_secret(&self, id: AccountId, expect: Generation, s: &Secret) -> Result<Generation>; // CAS
    fn put_usage(&self, id: AccountId, u: &UsageRow) -> Result<()>;
    fn usage(&self) -> Result<Vec<UsageRow>>;
    fn settings(&self) -> Result<Settings>;
    fn put_settings(&self, s: &Settings) -> Result<()>;
    fn hosts(&self) -> Result<Vec<HostRow>>;
    fn put_host(&self, h: &HostRow) -> Result<()>;
    fn record(&self, e: &Event) -> Result<()>;                              // capped audit log
    fn put_blocks(&self, b: &[Block]) -> Result<()>;                        // account blocks survive restarts
}
```

Schema v1 (versioned migrations in one advisory-locked transaction, refuse
newer: #59's `migrations.rs`):

```sql
CREATE TABLE aswap_accounts (id uuid PRIMARY KEY, kind text NOT NULL, label text NOT NULL,
  identity bytea, reserved boolean NOT NULL DEFAULT false,
  state text NOT NULL CHECK (state IN ('active','login','needs_login','disabled')),
  updated_at timestamptz NOT NULL DEFAULT now(), UNIQUE (kind, label));
CREATE TABLE aswap_secrets (account uuid PRIMARY KEY REFERENCES aswap_accounts ON DELETE CASCADE,
  generation bigint NOT NULL, key_id text NOT NULL, nonce bytea NOT NULL,
  ciphertext bytea NOT NULL, harvested_at timestamptz NOT NULL);
CREATE TABLE aswap_usage (account uuid PRIMARY KEY REFERENCES aswap_accounts ON DELETE CASCADE,
  version bigint NOT NULL, observed_at timestamptz, attempted_at timestamptz NOT NULL,
  body jsonb, error_class text, next_poll timestamptz);   -- normalized Usage; no ids/emails
CREATE TABLE aswap_blocks (account uuid PRIMARY KEY REFERENCES aswap_accounts ON DELETE CASCADE,
  reason text NOT NULL, until timestamptz, since timestamptz NOT NULL);
CREATE TABLE aswap_settings (key text PRIMARY KEY, value jsonb NOT NULL);
CREATE TABLE aswap_hosts (name text PRIMARY KEY,
  noise_pub bytea NOT NULL CHECK (octet_length(noise_pub) = 32),
  admin boolean NOT NULL DEFAULT false,              -- may change settings/accounts over the link
  policy jsonb NOT NULL DEFAULT '{}',                -- account allow/deny (M18 parity)
  enrolled_at timestamptz NOT NULL DEFAULT now(), last_seen timestamptz, rev text);
CREATE TABLE aswap_events (id bigserial PRIMARY KEY, at timestamptz NOT NULL DEFAULT now(),
  account uuid, host text, kind text NOT NULL, code text);   -- fixed codes only, capped
CREATE TABLE aswap_daemon (one boolean PRIMARY KEY DEFAULT true CHECK (one), host text NOT NULL,
  pid integer NOT NULL, rev text NOT NULL, started_at timestamptz, heartbeat_at timestamptz);
```

Secrets are sealed with the hub master key (AES-256-GCM, random nonce,
`key_id`, AAD `account|secret|generation`: #59's `crypto.rs`); the key is a
sops secret readable only by `aswapd`. A dump or backup holds no usable
token. The session registry and the gate queue are memory state (rebuilt
from agents' resync, carried across handoff); blocks are persisted because
they outlive any session.

## 6. aswapd

NixOS system service, user `aswapd` (D1), homes in
`/var/lib/aswapd/homes/<kind>/<identity>` (0700), provider binaries from the
module's pinned packages, `MemoryMax`, `KillMode=control-group`,
`Type=notify`. One process, one thread per harness plus a `poll(2)` loop
for the listener, agent connections, timers and the orchestrator.

**Singleton**: `pg_advisory_lock` on a dedicated connection plus the
`aswap_daemon` row (pid, rev), heartbeat 10 s. A second instance exits.

**One harness per login identity** (aliases share it):

```
Down -> Starting -> (dialogs) -> Ready <-> Polling
          |                       |-> Recycling (age, RSS cap, pinned binary changed) -> Starting
          |-> NeedsLogin (login_required matched: account needs_login, event, no restart)
          `-> Wedged (timeout, unknown modal, exit) -> Down, backoff 30 s .. 30 min (3/h then stop)
```

Starts are staggered (one per 5 s), at most two polls at once. Polls run at
`interval_s`, on demand (`floor_s` per identity; a passed window reset
bypasses the interval once), when the orchestrator needs confirmation, and
**refresh-driven** at `expires_at - refresh_lead_s` (D11): the TUI refreshes
itself before an API call inside that lead. Expiry unmoved at `expires_at -
60 s` → restart the TUI; still unmoved at expiry → `refresh-stalled`.

**Reading usage**: steps typed, pattern awaited, screen snapshotted,
`read_usage`, `dismiss`. `Unrecognized` keeps the last usage (stale) and
records `screen-unrecognized` with the parser id and a SHA-256 of the
normalized screen. Raw screens are never logged; `aswapd capture` writes one
to a private 0600 file on the hub only.

**Harvesting**: inotify on each home's credential directories
(`IN_MOVED_TO`, `IN_CLOSE_WRITE`) plus a 30 s sweep, debounced 200 ms. On
change: parse; `identity-mismatch` (nothing stored) unless `identity()`
matches; if bytes changed, `put_secret` (CAS, generation + 1), compute
`access_only`, push `Access` to every connected agent whose host policy
allows the account. Account-bound config is harvested alike. At startup a
home whose credential file parses and matches is harvested (the CLI is its
only writer); a missing or corrupt home is materialized from the store.

**Admin** (on the hub, as `aswapd`): `aswapd login <kind> <label>` pauses
that identity's harness, runs the TUI in the foreground in its home for the
provider's own login flow, harvests, resumes; `aswap status` prints this
command for `needs_login` accounts. `aswapd hosts add <name> <noise-pub>
[--admin] [--allow kind:label]... [--deny ...]`, `aswapd accounts
rename|remove|reserve`. Settings (`aswap auto ...`) arrive from admin hosts
over the link.

## 7. Hub link and local control plane

### Hub link: agent ⇄ aswapd over TCP + Noise_IK (recommended, D14)

- **Listener**: aswapd binds only its Tailscale address (module option, e.g.
  `100.x.y.z:7414`); the firewall opens the port on `tailscale0` only.
- **Handshake**: `Noise_IK_25519_ChaChaPoly_BLAKE2s` via `snow` (pure Rust;
  no TLS, no HTTP). The agent knows the hub's static public key (pinned at
  enrollment); aswapd learns the agent's static key from message 1 and
  accepts only keys in `aswap_hosts`. Mutual authentication, forward secrecy,
  identity = host name of the matching key. Rekey every hour or 1 GiB.
- **Framing**: each Noise transport message is prefixed with a `u16` BE
  length (≤ 65535 bytes); the decrypted stream carries the same
  aswap-proto frames as the local socket (`u32` BE length ≤ 1 MiB + one JSON
  value of a typed enum).
- **Version**: first frames `Hello { protocol, rev, host }` → `Welcome {
  protocol, rev, hub_time }` or `VersionMismatch`. Exact protocol match
  (rule 6): hub and clients deploy from one flake and hand off together; a
  client left on another protocol runs degraded and says why.
- **One persistent connection per agent**, keepalive `Ping` every 15 s,
  dead after 45 s, reconnect 0.2–30 s with jitter, then `Resync { access
  generations, usage versions, settings version, registry of this host's
  runs }` and aswapd answers with everything newer. Nothing depends on a
  frame arriving exactly once.
- **Hub → agent**: `Access { account, generation, creds }` (access-only,
  encrypted in transit by the host's Noise session; the agent writes the
  mirror), `Usage`, `Settings`, `Accounts`, `Block/Unblock`, `SwitchOrder`,
  `UpgradeNow`, replies.
- **Agent → hub**: `RunState` (registry updates), `Evidence { run, account,
  kind, class, blocked_until }` (limit, auth rejected, model rejected),
  `Ack`/`Done` for orders, `PollRequest`, `SetSettings` (admin hosts),
  `AssignRequest` (new launch).

**Why direct, not Postgres over Tailscale (rev 2 reversed).** The rev-2
objections were (a) aswapd would need its own authentication and (b)
clients would depend on aswapd. With Noise_IK and enrolled static keys,
(a) is a small, standard, mutual-auth handshake (the WireGuard model) with
no CA and no passwords, and it removes far more: per-host DB roles, RLS
policies, scram passwords in sops, pg_hba pinning, NOTIFY triggers and the
per-host X25519 sealing layer. For (b): aswapd is now the brain (it
orchestrates switches), so clients depend on it anyway; Postgres over the
network would only add a second dependency, and the mirror plus degraded
mode cover outages. The `postgres` crate stays hub-only; clients gain only
`snow`.

### Containers and many hosts (D19)

Dev machines are LXC containers (dev-wolf, dev-britton, ...), each with its
own `tailscale0` address, all sharing ONE account pool through aswapd on
instantfill-vm (SSH alias `server`, Tailscale 100.122.253.79). The tailnet
node literally named `server` is a stale old node: configs name the hub by
its address or the MagicDNS name `instantfill-vm`, never `server`.

- **One container = one host.** Each runs its own `aswap agent` (mirror,
  local socket, outbox) with its own Noise static key; the host name is the
  container's hostname. Containers never share keys or mirrors.
- **Declarative enrollment.** Client side, `programs.aswap.hub.keyFile`
  points at a sops-nix secret in the container's Nix config (preferred:
  survives rebuilds), or is left unset and the agent generates
  `$XDG_DATA_HOME/aswap/hub/noise.key` (0600) on first start and prints the
  public key. Hub side, the NixOS module's `services.aswapd.hosts.<name> =
  { publicKey; admin ? false; allow ? [ ]; deny ? [ ]; }` is synced into
  `aswap_hosts` at service start and is authoritative for the hosts it
  names; `aswapd hosts add` covers ad-hoc hosts.
- **Other people's containers.** Per-host policy (`allow`/`deny` of
  `kind:label` globs, deny wins) limits e.g. dev-britton to the accounts
  meant for it: aswapd never sends their access tokens to, nor assigns them
  to runs on, a host whose policy excludes them. `admin` (settings, account
  changes over the link) is for Wolf's hosts only.
- **Fair sharing.** The session registry, load debit and fleet gate span
  every container: one limit on account A moves dev-wolf's and
  dev-britton's sessions through one queue, spread by fleet-wide load.
- **Tailnet required.** The hub listens only on its Tailscale address and
  identifies hosts by key, so each container joins the tailnet itself
  (they already have their own `tailscale0`). A container without tailnet
  access is unsupported; reaching the hub through the LXC host's tailnet
  (NAT or a relay) is rejected: it needs a relay to build and secure, and
  it couples a container's availability to its host's.
- **Phases.** P7b (key file loading, handshake by host key), P9b
  (declarative host sync, policy enforcement), P10 (`aswap enroll`, key
  generation on first start, hub address config), P14
  (`services.aswapd.hosts`, `programs.aswap.hub.{address,hubKey,keyFile}`).

### Local control plane: one agent-owned Unix socket per user

- `$XDG_RUNTIME_DIR/aswap/agent.sock` (macOS `$TMPDIR/aswap-<uid>/agent.sock`),
  0600 in a 0700 dir; peers checked with `SO_PEERCRED` / `getpeereid` (same
  uid). Same frame codec and `Hello` with exact protocol.
- **Supervisors** hold one persistent connection. The agent forwards
  `SwitchOrder`, `Access` (after rewriting that run's view: `Rotated`),
  usage/settings/block changes and `UpgradeNow`; supervisors send `RunState`,
  `Evidence`, `Done`, and replies to routed requests.
- **CLI commands** (`status`, `list`, `switch`, `usage --refresh`,
  `sessions`, `auto ...`, `upgrade`) are short-lived clients; requests for one
  run are routed by the agent. No per-supervisor sockets.
- **Agent down**: supervisors run on last state and the mirror files, queue
  reports in `hub/outbox/`, reconnect 1–30 s; CLIs read the mirror and say
  so. Supervisors reconnect after their own re-exec; the agent keeps its
  listening fd across its own re-exec.
- aswapd does not use this socket. gRPC (over TCP or UDS) is not used:
  `tonic` brings hyper/h2 and an async runtime into every binary, weakening
  the no-HTTP guard to a domain check, and the supervisor's single-threaded
  loop must account for every fd across an exec.

## 8. Fleet switch orchestration (D16)

### Session registry

aswapd keeps one in-memory row per live run, fleet-wide, fed by agents
(`RunState` on start, change and resync; removed on exit or when its host
stays disconnected past 10 minutes, kept as `unreachable` until then):
host, run id (lease id), kind, account, session id, state (`launching`,
`busy`, `idle`, `blocked`, `switching`, `degraded`), mode (`auto`, pinned
`--account X`, `--account X --auto`), run-scoped rejected accounts, launch
constraints (model, agy family), restart count in the last hour, last
switch time, rev. `aswap sessions` on any machine shows this host's rows;
`aswap sessions --all` shows the fleet.

### Evidence and confirmation

| source | handling |
|---|---|
| supervisor transcript evidence (`rate_limit` API error after launch, weekly-limit compaction failure, subagent transcripts): today's `limits.rs` rules | trusted as confirmed; `blocked_until` from the message or the usage window |
| supervisor screen evidence (limit notice, Claude choice menu, Codex limit lines, agy quota notice) under redraw guards | confirmed if aswapd's usage shows the window exhausted; otherwise aswapd polls now (floor permitting) and decides; unconfirmed → that run only is moved and the account is not blocked |
| aswapd's own poll shows a window at 100 % | confirmed, no session evidence needed |
| auth rejection | newer generation than the run's view → `Reload` order (rotation race, same account, max three per run); else aswapd checks its TUI: login screen → `needs_login`, fan out like a limit |
| model rejection | run-scoped exclusion only (D4), never an account block |

A confirmed limit writes `aswap_blocks (account, reason, until)` for the
account **and its aliases** (same identity), pushes `Block` everywhere, and
starts a fan-out.

### Fan-out

1. Affected runs: every live run on the blocked identity, any host. Pinned
   runs (`--account X` without `--auto`) are told, not moved.
2. Targets: `core::assign` takes the affected runs and the eligible
   accounts per run (kind, not blocked, not `needs_login`, under the
   threshold, not reserved unless it is that run's `--account`, not in the
   run's rejected set, model/family compatible, host policy allows it) and
   assigns greedily, most-constrained run first. Each account's score is its
   headroom minus a **load debit** per run already on it or assigned to it
   in this fan-out (`spread_debit`, default 10 points), so the runs spread
   instead of herding onto the single best account. `prefer = weekly-reset`
   orders accounts by soonest weekly reset among those whose debited
   headroom stays under the threshold; `headroom` orders by debited
   headroom. No eligible account under the threshold → today's last resort
   (least used under 100 %), then `wait` (the run stays blocked until an
   account frees up; Codex reset decision runs, D3).
3. Ordering in the gate: runs that are blocked now first (in the order their
   evidence arrived), then idle runs, then busy runs (ordered to switch at
   their next idle point).
4. Each order goes through the **fleet gate**, then `SwitchOrder { run,
   to_account, generation, when: Now | AtIdle, deadline }` is sent.
5. The supervisor executes at its safe point (section 9), replies `Done {
   run, account, ok | refused(reason) }`. A refusal (restart cap of 8/h,
   rejected meanwhile, provider exited) or no `Done` by the deadline (60 s,
   or 10 min for `AtIdle`) returns the run to step 2 with that account
   excluded for it.

### Fleet gate

One gate in aswapd for every kind and host: grants are FIFO within the
priority classes above and spaced by the granted kind's `switch_interval_s`
(default 5 s, `aswap auto <kind> switch-interval N`, 0 = unspaced). This is
today's machine-wide `switch_gate.rs` rule moved to the fleet. Initial
launches are not gated. A delayed run shows its place in line (pushed with
the order queue position).

### Proactive moves and resets

- **Threshold crossing** (aswapd's poll shows an account at or over the
  threshold, not exhausted): its `auto` runs get `AtIdle` orders through the
  gate, targets by `assign`, respecting today's hysteresis (target at least
  10 points lower, no run switched in the last 300 s) and cooldown.
- **Reset / recovery** (a block's `until` passes or a poll shows room): the
  block is removed and the account becomes eligible. No run is moved back.
  Run-scoped holds lapse by today's rules.
- **New launches**: `AssignRequest` → `assign` with the live load, answered
  in < 100 ms; no answer within 2 s → local choice from the mirror.

### Degraded mode

A supervisor that has evidence but no order within 10 s, or whose agent or
hub link is down, decides locally: `core::select` over the mirror with this
host's own runs as load, gated by the **per-host flock gate** (the ported
`switch_gate.rs`, same interval). It records `degraded` in its `RunState`.
When the link returns, aswapd adopts the run's actual account into the
registry (never moves it back unless that account is blocked). This is a
designed fallback, used only when the hub is unreachable.

## 9. Clients

Every machine, the hub included, runs **`aswap agent`** (Home Manager user
service, launchd on macOS): the hub link (section 7), the local socket, and
the **mirror** `$XDG_DATA_HOME/aswap/hub/` (`accounts.json`, `settings.json`,
`usage.json`, `blocks.json`, `access/<account>.json` 0600, temp + rename).
On `Access` it rewrites every live launch view of that account under the
view locks (today's hand-out) and tells those supervisors. It keeps an
outbox for evidence and states made while the link is down.

`status`, `list` (including `list --json` schema 1), `sessions`, `waybar`
read through the agent or, when it is down, the mirror. `aswap usage
--refresh` sends `PollRequest` and waits up to 30 s. `aswap switch <kind>
<label>` sets this host's default account for plain runs (local file).
Launch views: private access-only auth file (Claude reload sentinel, Codex
`chatgptAuthTokens`, agy access token: D12), everything else shared; MCP
OAuth records stay per machine and are merged into every view.

`aswap run [--auto] <kind> [--account X] -- args`:
1. `check_launch` (refused args, paid-credit settings, model/family); ask
   aswapd for an account (`AssignRequest`), else the mirror; build the view;
   launch `interactive-pty` (or `passthrough` for a non-terminal one-shot,
   which keeps today's re-run-before-first-output rule).
2. Watch `classify()` on the screen tap and `transcript_event()` on the
   tracked transcript and subagent transcripts (today's evidence, redraw and
   confirmation rules); send `Evidence` and `RunState` (`idle`/`busy`).
3. Execute `SwitchOrder`s: at the safe point (`Now`: immediately after the
   provider is stopped; `AtIdle`: when `idle` matches), stop the provider,
   swap the view's auth to the target generation, resume the exact session
   (`resume_args`, preserved options, one-shot input dropped, the forced-
   switch follow-up prompt unless disabled), `Done`.
4. `Reload`: rotation race, resume on the same account.
5. Degraded mode as in section 8. Tokens expired with no newer one and the
   hub unreachable: stop the provider, keep the session id, print the
   resume command. Never local polling or refresh.

Local-only state stays local: leases (`live.rs` + #53's macOS backend), the
degraded gate, run views, retention, session tracking.

## 10. Hot update without losing sessions (D13)

Goal: a deploy replaces the code of every supervisor, agent and aswapd
while every provider process, its PTY, its conversation and the user's
terminal continue untouched.

| | **re-exec in place** (chosen) | #53 holder + policy worker | kill + resume |
|---|---|---|---|
| provider process | untouched (same parent PID) | untouched | restarted |
| in-flight turn, tool calls, subagents | kept | kept | lost |
| what updates | all code | only the policy surface | everything |
| old code lifetime | until the next safe point | the session's whole life | none |
| compatibility burden | one state struct, exact protocol | a worker protocol kept across releases (rule 6) | none |
| risk | new image fails during takeover | low | redraw misread as evidence (2026-11-14), visible restart |

**Supervisor shape.** One thread runs a `poll(2)` loop over user stdin,
the PTY master, the agent connection, a signal self-pipe and timers on
`CLOCK_MONOTONIC` (`MonoTime`, serializable, system-wide). The provider is
forked **by that thread**: `PR_SET_PDEATHSIG` fires when the forking thread
dies and execve keeps the exec'ing thread, so fork and exec on one thread is
an invariant. Helper threads hold no handoff fd and are idle at a safe
point. Output and input queues are owned by the loop.

**Sequence.**
1. Trigger: `UpgradeNow { exe }` from the agent.
2. Trust and probe: `exe` in `/nix/store` or owned by the user/root and not
   writable by others (#53's rule); `exe handoff-probe` (empty environment,
   5 s) prints `{protocol, rev}`; refuse unless `protocol ==
   HANDOFF_PROTOCOL`. Refusal = deferred to the session's end; status shows it.
3. Safe point: no switch order in execution, no restart, gate ticket, store
   lock or poll; queues flushed (≤ 2 s, else retry in 5 s). The loop stops
   reading stdin and the master; new bytes wait in kernel buffers.
4. Serialize `HandoffState` to a sealed memfd (Linux) or an unlinked 0600
   file in the runtime dir (macOS), with a checksum.
5. Dry decode: `exe handoff-probe --check <fd>`; failure → refuse.
6. Fallback: `open("/proc/self/exe", O_PATH)` for `execveat` (macOS: the
   old store path, kept alive by its generation).
7. Exec: block all signals; clear `FD_CLOEXEC` on exactly the fd map (PTY
   master, state fd, lease/lock fds, fallback fd; the agent connection is
   closed, not passed); `execve(exe, ["aswap", "__resume", "--handoff-fd",
   N], original_env)`. Same PID: the provider stays our child, PDEATHSIG does
   not fire, the lease (pid + start ticks) stays valid, locks survive,
   termios survives, pending signals stay pending.
8. execve failed: restore CLOEXEC, unblock, continue, report `exec-failed`.
9. Takeover: verify checksum/protocol, adopt fds (dev/inode match),
   re-set CLOEXEC, install handlers, unblock. The commit point is the first
   read from the master; any failure before it execs back to the fallback
   image with the same state.
10. Resume: `TIOCSWINSZ` + `SIGWINCH` to the provider's group (redraw),
    open a redraw guard, update the lease's `rev`, reconnect to the agent,
    send `RunState`.

**HandoffState** (`HANDOFF_PROTOCOL`, exact match; a schema-fingerprint
test forces a bump): kind, account, view path and generation; argv, env,
cwd; session id and tracker state (paths, offsets, anchors, subagent
cursors); limit evidence; pending order; rejected accounts; restart and
rotation-race counters; timers; original termios and window size; provider
pid/pgid/start ticks; fd map; fallback. Not the vt100 screen (rebuilt by the
redraw) or caches (mirror).

**Agent**: keeps its listening fd; drops the hub link and local connections
(peers reconnect, resync by generation). **aswapd**: safe point = no poll,
action or gate grant in flight (≤ 60 s); state = per harness (pid, pgid,
master fd, state, timers, generation), the session registry, the gate queue
and outstanding orders, and the **TCP listen fd**; established Noise
sessions are dropped (agents reconnect within 0.2–30 s and resync; pending
orders are re-sent or re-derived). DB connections re-open and the advisory
lock is re-taken; inotify is recreated followed by a full harvest sweep;
`sd_notify` `RELOADING=1` / `READY=1`.

**Triggers.** Hub: `/etc/aswapd/current` points at the package;
`aswapd.service` has `restartIfChanged = false; reloadIfChanged = true;
ExecReload = "kill -HUP $MAINPID"`; on `SIGHUP` aswapd hands off to
`/etc/aswapd/current/bin/aswapd`. Clients: the agent unit has
`X-RestartIfChanged=false`; `home.activation.aswapUpgrade` runs `<new
pkg>/bin/aswap upgrade --exe <new pkg>/bin/aswap`; the agent hands itself
off, then sends `UpgradeNow` to each supervisor, one per 2 s (D13); a watch
on the profile's `bin/aswap` covers manual installs. A Nix rollback is
another handoff, allowed when the protocol matches. `update.rs` is deleted.

## 11. Failure modes

| failure | handling |
|---|---|
| aswapd down or restarting | agents reconnect with backoff; runs use the mirror; limits are handled in degraded mode; systemd restarts aswapd; registry rebuilt from resync |
| hub link down for one client (Tailscale, hub offline) | that host runs degraded; outbox queues evidence; tokens last until expiry, then runs stop with the resume command |
| `aswap agent` down | supervisors run on last state + mirror, degraded decisions with the flock gate, reconnect 1–30 s |
| two decisions for one run (degraded host + aswapd) | aswapd adopts the run's reported account; orders carry the run's current account and are refused if stale |
| herd after a shared limit | fleet gate spacing + load debit in `assign` |
| order lost or not executed | deadline → reassign with the target excluded for that run |
| CLI rotates and revokes the old access token in seconds | harvest < 1 s, push < 1 s, view rewrite; sentinel reload; `Reload` as backstop |
| TUI never refreshes before expiry | refresh-driven poll, restart at expiry − 60 s, `refresh-stalled`, health stale |
| provider changes its screen | `screen-unrecognized`, last usage stale, never a guessed number; pinned versions; real-harness tier gates bumps |
| unknown modal / onboarding | dialog rules; Wedged with backoff; stop after 3/h with an event |
| login expired or revoked | `needs_login`, block + fan-out; status prints the `aswapd login` command |
| wrong account in a home | `identity-mismatch`, nothing stored |
| second aswapd | advisory-lock singleton; it exits |
| unknown host key / revoked host | handshake rejected; `aswapd hosts remove` drops it from the next handshake |
| protocol mismatch hub vs client | client degraded with `version-mismatch`; same-flake deploy avoids it |
| master key lost | `aswapd rekey --from-homes` (homes hold plaintext creds) else re-login |
| client key lost | re-enroll |
| TUI memory growth | recycle on RSS cap and age; `MemoryMax` |
| handoff refused / exec fails / new image fails before commit | deferred / continue / exec back to the old image |
| new image crashes after commit | ordinary crash (PTY closes, provider SIGHUP); covered by the soak test and staged rollout |
| clock skew | hub clock in messages; client clock only for display |

## 12. Feature-parity inventory

Every user-visible feature of README.md, DESIGN.md and GOALS.md M1–M19,
with its new home (crate / phase) or an explicit drop. Nothing else
disappears.

| feature (origin) | new home or drop |
|---|---|
| add / list / remove / status / usage (M1, M2) | `aswapd login` + `aswapd accounts remove` on the hub (D2); `list`/`status`/`usage` from the mirror (`aswap`, P10) |
| `reauth`, login inside a run saved to its profile (M15) | dropped: clients never hold refresh-capable logins (rule 3); re-login is `aswapd login` (D2) |
| `switch` (default account for runs) | `aswap switch`, per host, local (P11b) |
| `--activate-live`, live-backups, `restore`, `auto watch` monitor | dropped (D6) |
| parallel sessions, many runs per account, leases (M1, M11) | `live.rs` ported + macOS leases (#53) (P11a) |
| `run --auto` failover on limits, exact session resume, cwd preserved (M1, M7, M18) | supervisor + `resume_args` + aswapd orders (P11, P20, P21) |
| argument retention across switches, one-shot input dropped, `--session-id` preallocation (M7) | `session.rs` ported (P11a) |
| forced-switch follow-up prompt (`resume_prompt`, M6) | settings via hub; sent by the supervisor after an order (P11b) |
| threshold, hysteresis (10 pts, 300 s), cooldown, last resort under 100 % | `core::select`/`assign` (P2, P20) |
| `prefer weekly-reset` default, `headroom` (M12) | `core::select`/`assign` (P2, P20) |
| reserve / unreserve, `--account X --auto` uses a reserved account | `aswap_accounts.reserved`; `assign` (P9b, P20) |
| switch spacing gate (`switch_interval_seconds`, 4 s machine-wide) | fleet gate in aswapd, 5 s default per kind (D16, P20); per-host flock gate in degraded mode (P21) |
| restart cap 8/h per run, doubling limit holds, run-scoped rejection of accounts and aliases (M18) | supervisor + registry (P11b, P20) |
| aliases share quota, usage and limits (M13, M18) | one harness per identity; blocks per identity (P9a, P20) |
| duplicate identity warnings | `aswapd login` refuses or warns on an existing identity (P9b) |
| rename + continuation (M6) | `aswapd accounts rename`: one DB update; local dirs keyed by account id (P9b) |
| shared provider state, account-private config keys, three-way merges (M7) | manifest-driven view builder (P11a) |
| legacy history migration (M7), retention `legacyHomes` | dropped (rule 6) |
| MCP OAuth record shared across views | client-local, merged into views (P11a) |
| usage via official CLI, cadence 900 s, `[polling]`, Claude 300 s floor, alias sharing (M8) | aswapd scheduler (P9a); interval in hub settings |
| redacted error classes, backoff, Retry-After, reset-passed reads, stale dimmed bars (M8, M13, M14) | aswapd error classes over screens; display ported (P9a, P10) |
| OAuth refresh by aswap, refresh owner, SSH sync, sync policy diagnostics (M8, M10) | dropped (rules 1, 3); provider TUIs refresh on the hub |
| per-machine sync import allow/deny (M18) | per-host account `policy` in `aswap_hosts`, enforced by aswapd (P9b) |
| Codex windows named by duration, credits balance, available reset count (M9) | `kinds/codex` parser, if the screen shows them (P5b, real tier P16) |
| Codex `ordinaryUsageAllowed` | dropped unless the TUI screen shows it (D17) |
| readable status: grouping, bars, ages, wrap, NO_COLOR, narrow, next reset, sort by reset (M5, M13, M14) | `display.rs` ported (P10) |
| identity hints in terminal only, never JSON (M5) | `kinds` identity + display (P5, P10) |
| `list --json` schema 1 (Herdr Usage view), `status --json`, `usage --json` | from the mirror, same fields (P10) |
| `sessions` (terminal/PID/account), `limit_blocked`/`blocked_until` (M15, M19) | `aswap sessions` from local leases + registry; `--all` fleet-wide (P10, P20) |
| waybar stream | from the mirror, push-driven (P10) |
| expired-login failover, rotation-race resume (M15) | evidence → aswapd (`needs_login` / `Reload`) (P20, P21) |
| Claude transcript limit evidence incl. subagents, compaction failure, choice menu, redraw guards (2026-11-14) | `limits.rs` ported + `kinds/claude` (P5a, P11a) |
| Codex limit lines, confirmation windows; agy quota notice, 15 s early rule | `kinds/*/screen.rs` + evidence rules (P5b, P5c, P11a) |
| model-compatible Codex selection, model rejection (M17) | D4 (P15); run-scoped exclusion (P20) |
| agy: personal sign-in only, refuse paid credits/`useG1Credits`, refused args, family-aware launch, one-shot passthrough re-run | `kinds/agy` `check_launch` + supervisor (P5c, P11b) |
| agy renewal, `renew-idle` | dropped: the persistent hub TUI renews itself (rule 2, D7) |
| agy separate store, `legacy-compatibility` fence | dropped (rule 6) |
| agy weekly keeper (designated host, daily, give-up, money halt) | aswapd action; the hub is the designated host (D5, P15) |
| Codex reset credits (decide, journal, money halt, retry/dismiss, session-window opt-in) | aswapd TUI action (D3, P15); app-server idempotency key replaced by journal + re-read before any retry |
| retention `gc` (views, archives, SQLite online backups, Codex index) (M16) | `retention.rs` ported (P11b) |
| `ASWAP_*_BIN` real binary for PATH wrappers (M12) | manifest `binary_env` (P5) |
| `ASWAP_TRACE_SELECTION` | `aswapd` trace setting logging `assign` inputs (P20) |
| `aswap update` self-update | dropped: Nix installs, hot handoff (D13, P12, P13) |
| #53 hot policy updates | superseded by re-exec handoff (P12, P13) |
| Home Manager module options | rewritten: hub link, auto policy, retention, keeper/reset modes (P14) |

## 13. Reuse from #59 and #53, and deletions

**#59** (mined, not merged): `crypto.rs`, `migrations.rs`, statement
timeouts, test patterns from `tests/storage.rs`, the NixOS Postgres module
(reduced to a unix-socket-only database for `aswapd`). Dropped: `mirror.rs`,
`aswap_refresh_owner`, the key/value `StorageBackend`, the Tailscale address
policy, `storage migrate/verify`, the `refreshOwner` assertion.

**#53** (mined, not merged): `child_process::exited_unreaped`, the
Linux-only PDEATHSIG guard, `live/darwin.rs`, the pure
`Decision`/`Candidate` split (into `core::select`), the trusted-executable
rule. Dropped: `hot_update/` holder/worker.

**Deleted**: `refresh.rs`, `coordination.rs`, `update.rs`, `provider.rs`,
`tests/refresh.rs`, `tests/sync.rs`, `tests/update.rs`, Python fixtures,
`reqwest`, headless usage runners, `usage.rs` fetch/RPC, `models.rs` RPC,
the `reset.rs` app-server port, agy renewal, everything marked dropped in
section 12, `tests/no_direct_http_usage.rs` (replaced by the stronger
guard). After cutover (P19): `aswapd import`.

## 14. Tests

**Testkit.** `fake-tui`: a Rust binary playing a scenario TOML: screens,
transitions on input, timers (slow start, wedge), side effects (credential
rotation, logout, limit notice, transcript limit entries, idle prompt), a
numbered output stream (lost/duplicated bytes across a handoff) and an input
log; it stands in for every kind via `ASWAP_*_BIN`. `TempHome`, `TempStore`,
`TempPg` (initdb + postgres on a unix socket), synthetic credentials
(fake JWTs, `example.invalid` emails), and **`SimHost`**: an `aswap agent`
with its own runtime dir, data dir and Noise key, connected to an in-test
aswapd on loopback (test-only bind).

**Golden screens** (synthetic only):
`crates/aswap-kinds/tests/screens/<kind>/<parser>/<case>.screen` +
`.expect.json`, hand-authored after the real layout, rendered at 80×24 and
200×60; every parser id has a golden per outcome (test-enforced).

**Tiers**
1. core: selection, `assign` (spread, prefer, reserved, rejected, model,
   policy; property: no account receives more than its share while another
   eligible one has more debited headroom), gate spacing and priority,
   decide rules, manifest validation, serde fingerprints.
2. kinds: goldens; `access_only` leaves no refresh-capable field (property
   test); identity hashing; `check_launch` refusals.
3. pty/proto: harness lifecycle (dialogs, wedge, pgroup kill, no zombies,
   PDEATHSIG fork/exec invariant); local socket peer checks; Noise handshake
   accepts enrolled keys only, rejects replay/unknown keys/protocol
   mismatch; frame size limits.
4. store: FileStore/PgStore conformance; CAS; migrations refuse newer.
5. aswapd with fake-tui: rotation → harvested → pushed; identity-mismatch;
   needs_login; refresh-stalled; recycle; singleton.
6. **orchestration** (P21): two `SimHost`s, accounts A (busy, about to be
   exhausted), B (high headroom), C (medium); four fake-tui runs on A across
   both hosts, one idle. One run emits a transcript limit → A and its alias
   blocked; orders spread over B and C by debited headroom; grants spaced by
   the configured interval (200 ms in test); blocked runs first, the idle
   one at its idle point; every run resumes its exact session; refused order
   → reassigned. Threshold crossing → `AtIdle` moves, hysteresis honored.
   Reset → eligible, nobody moved back. **Degraded**: cut the hub link, emit
   a limit → local decision from the mirror through the flock gate;
   reconnect → registry adopts the run's account. aswapd handoff mid-fan-out
   → orders resume after resync.
7. **handoff**: a streaming fake-tui session survives two consecutive
   upgrades (same PIDs, no lost/duplicated bytes, input delivered, termios
   restored, lease unchanged, an order executes afterwards); downgrade
   refusal (other protocol → deferred); exec failure; decode failure →
   back to the old image; child exit during handoff; aswapd keeps its TCP
   listen fd and agents reconnect. Linux in Nix checks; macOS on a darwin
   builder.
8. end to end: TempPg + aswapd + two SimHosts + `aswap run --auto` on
   fake-tui: failover, rotation delivered < 2 s, hub killed → degraded and
   clean stop at expiry, outbox replay, HM-style upgrade trigger.
9. **real-harness tier** (pinned Nix provider versions, isolated homes,
   outside the Nix sandbox):
   - **R0, no login, anywhere** (`just real-tui`, non-sandboxed CI job):
     start in an empty home, dialogs, `login_required`, `/usage` logged out
     yields `LoginRequired`/`NotYet`, `versions` match, idle detection,
     passthrough keys, no leftover processes. Runs on every provider bump.
   - **R1, real logins, hub only** (`sudo -u aswapd aswapd selftest
     --real`): ready, dialogs, `/usage` parses, values cross-checked against
     the old owner during shadow (± 2 points, ± 2 min), a refresh harvested
     and delivered to an enrolled test host, agy reload-after-401 (D12),
     codex `/status` vs `/usage`, action screens reached without
     confirming. Fixed result codes only; nothing printed, logged or
     committed. Every manifest and parser passes R1 before cutover and
     before each provider bump is deployed.

**No-HTTP guard** (testkit test + Nix check): `cargo metadata` for `aswap`
and `aswapd` (normal + build deps) contains none of `reqwest hyper h2 ureq
isahc curl curl-sys attohttpc surf http-body hyper-util tower-http tonic`;
`crates/*/src` (not test data) has no `https?://` to anthropic.com,
claude.ai, claude.com, openai.com, chatgpt.com, google.com, googleapis.com;
`TcpStream::connect` only in `aswap-proto`'s hub link (to the enrolled hub
address); `strings` of the binaries has no `reqwest`/`hyper::`.

## 15. Cutover on instantfill-vm (D10)

0. **Deploy freeze**: every machine stays on 0.2.2-preview.agy.12 until
   step 5. Old-release sessions cannot hand off; they are restarted with
   resume at step 5.
1. **Hub infra** next to the running owner: `nixos-aswapd.nix` (private
   Postgres, `aswapd` user, master key, Noise static key, listener on the
   Tailscale address); service disabled.
2. **Accounts**: `sudo -u aswapd aswapd login` for each Claude and Codex
   account (D2); `sudo aswapd import --from ~wolf/.local/share/aswap` opens
   the old store read-only as root, drops to `aswapd`, imports agy logins,
   labels, reserved flags, auto settings and per-machine sync policies (as
   host policies). Nothing is written to the old store.
3. **Shadow ≥ 2 days**: start aswapd (orchestration off: `shadow = true`,
   no orders sent). Clients still on SSH sync. R1 runs; watch
   `screen-unrecognized`, wedges, `refresh-stalled`, memory, a handoff on
   `nixos-rebuild switch`.
4. **Enroll** dev-wolf, laptops and wolf@instantfill-vm: `aswap enroll --hub
   <tailscale-addr>:7414 --hub-key <pub>` prints the host key; `aswapd hosts
   add`; agent in observe mode (mirror only, no view rewrites, no orders).
5. **Switch**: stop the old owner service and every follower's sync; deploy
   the new release everywhere (HM `hub = { address, hubKey, keyFile }`
   replaces `syncHost`/`refreshOwner`); turn orchestration on; restart running
   sessions with resume.
6. **Rollback window, 7 days**: the old store is untouched. Rollback = old
   release + old owner service + `syncHost` on clients (re-login there if its
   refresh tokens aged out).
7. **Decommission**: remove the old store and service, close the M8/M10/M18
   sync items, then P19.

## 16. Phases (PR-sized; parallel groups)

Changed in rev 3: P6a (no `HubView`, no per-host sealing), P6b (private
Postgres only), P7 (split: local socket + hub link), P9b (pushes over the
link, host policy), P10 (agent connects to aswapd), P11b (executes orders),
new P20/P21. **P0, P1, P2, P4 are unchanged** (P2's `select` stays the
single-run rule; fleet `assign` and the gate queue are P20).

| id | PR | depends on | group |
|---|---|---|---|
| P0 | Workspace skeleton (in flight) | – | serial |
| P1 | Delete `refresh.rs`, `reqwest`, `update.rs`; no-HTTP guard; rewrite AGENTS/CLAUDE rules | P0 | A |
| P2 | aswap-core: types, Screen, manifest schema, `select`, `reset::decide`, `keeper::decide` | P0 | A |
| P4 | aswap-testkit: fake-tui + scenarios, Temp*, structure guards (warn-only until P11) | P0 | A |
| P3 | aswap-pty: PTY, hygiene, vt100, step driver, harness kinds | P2 | B |
| P5a/b/c | kinds: claude / codex / agy (manifest, AccountKind, parsers, creds, goldens) | P2, P4 | B |
| P6a | aswap-store: TokenStore, FileStore, crypto, conformance suite | P2 | B |
| P7a | aswap-proto: message enums, codec, agent-owned local socket, peer checks | P2 | B |
| P7b | aswap-proto: hub link (TCP + Noise_IK via `snow`, Hello/Welcome, keepalive, reconnect, resync framing) | P7a | C |
| P6b | PgStore: schema v1, private unix-socket Postgres in `nixos-aswapd.nix` | P6a, P4 | C |
| P8 | Real-harness tier R0 for all kinds | P3, P5a–c | C |
| P9a | aswapd core: singleton, harness pool, scheduler, usage | P3, P5a, P6a | C |
| P11a | Supervisor rewrite: single-thread event loop on kind traits (fake-tui parity) | P3, P5a, P7a | C |
| P9b | aswapd listener, host keys + policy, harvester + `Access` pushes, `login`/`hosts`/`accounts`/`capture`/`import` | P9a, P6b, P7b | D |
| P10 | `aswap agent`, `enroll`, hub link client, mirror, view rewrites, outbox; status/list/waybar/sessions | P7b | D |
| P12 | Handoff core in aswap-pty + supervisor handoff + tests | P11a | D |
| P20 | Orchestration core: `core::assign` (load debit, prefer, constraints), `core::gate` (priority classes, per-kind spacing), unit/property tests | P2 | B |
| P11b | Client run/auto: launch via `AssignRequest`, evidence/`RunState`, order execution, degraded mode + flock gate; delete headless/RPC/renewal/polling; guards hard | P10, P11a, P20 | E |
| P21 | aswapd orchestrator: registry, evidence confirmation, blocks, fan-out, fleet gate, proactive moves, reset eligibility; orchestration tier with two SimHosts incl. degraded mode | P9b, P10, P20 | E |
| P13 | Handoff for agent and aswapd (TCP listen fd, registry, gate); `aswap upgrade`; HM + NixOS triggers | P12, P9b, P10 | E |
| P14 | Delete SSH sync and its HM options; client HM module; aswapd NixOS service | P10, P11b | E |
| P15 | aswapd actions: Codex reset via TUI (D3), agy keeper (D5), Codex model cache (D4) | P9b, P5b, P5c | E |
| P16 | Real-harness tier R1 + shadow cross-check | P9b, P8 | E |
| P17 | End-to-end suite, cutover runbook, DESIGN/README/AGENTS rewrite | P11b, P13, P14, P21 | F |
| P18 | Cutover (section 15; ops) | P16 green on all kinds, P17 | G |
| P19 | Delete `aswapd import` and the shadow cross-check | P18 + 7 days | H |

Critical path: P0 → P2 → P3 → P11a → P12 → P13 → P17 → P18 (P21 runs
alongside P13). Most parallel point: group B (P3, P5a–c, P6a, P7a, P20:
seven workers).

## 17. Open questions

None. Rev-3 questions are decided as D17 and D18. The implementation order
and per-phase acceptance criteria for implementers are in
[ASWAPD-HANDOFF.md](ASWAPD-HANDOFF.md).
