# aswapd: hub daemon, TUI usage reading and a modular core

Status: proposal (M20). Supersedes the "one refresh owner + SSH followers"
design in DESIGN.md and the "only `src/refresh.rs` may use reqwest" rule in
AGENTS.md/CLAUDE.md once the phases below land.

## 1. Hard rules (Wolf, 2026-12)

1. **aswap never talks to an AI provider.** No HTTP, no OAuth refresh (delete
   `src/refresh.rs` and `reqwest`), no `codex app-server` JSON-RPC (usage,
   `model/list`, reset redemption), no custom request of any kind. Provider
   CLIs make every provider request, including their own token refresh.
2. **Usage comes from the real TUI.** `aswapd` runs each account's provider
   TUI (`claude`, `codex`, `agy`) in a PTY, types `/usage` (or the kind's
   equivalent), and parses the rendered screen. Headless `-p /usage` is out.
3. **One hub.** aswapd runs on instantfill-vm. Canonical credentials live
   there, in Postgres, behind a `TokenStore` trait (files for tests and
   single-machine use). Other machines never refresh and never poll: they
   read access-only credentials and usage from the hub. SSH `aswap sync` goes.
4. **Modular core.** One declarative manifest per account kind and per harness
   kind, implementations behind traits; no provider `match` arms outside the
   kinds crate.
5. **Clean tests.** Fake provider TUIs, a shared testkit, synthetic golden
   screens, and a guard that the built binaries contain no HTTP client.

## 2. Target layout

One Cargo workspace, two binaries (`aswap` everywhere, `aswapd` on the hub).

```
Cargo.toml                    workspace; [workspace.dependencies] pins versions
crates/
  aswap-core/     pure, no I/O: KindId, Account, Usage/Window/Cached, health,
                  selection policy (choose, prefer, last resort), reset::decide,
                  Manifest schema + validation, Screen (plain text grid snapshot)
  aswap-kinds/    kinds/{claude,codex,agy}/{manifest.toml, mod.rs, screen.rs,
                  creds.rs}; registry(); the ONLY crate that names a provider
  aswap-pty/      PTY spawn + process hygiene (setsid, PDEATHSIG, pgroup kill,
                  non-reaping exit probe), vt100 -> core::Screen, HarnessKind impls,
                  manifest step driver (send keys / wait for pattern)
  aswap-store/    TokenStore (hub) + HubView (client) traits; FileStore, PgStore;
                  crypto (AES-256-GCM, X25519 sealing), migrations, address policy
  aswap/          client CLI: run/auto supervisor, launch views, session tracking,
                  limit detection glue, leases, switch gate, retention, rename,
                  display/waybar, `aswap agent` (hub mirror), `aswap enroll`
  aswapd/         daemon: harness pool, poll scheduler, credential harvester,
                  request handler, publisher; admin subcommands (login, import,
                  hosts, status)
  aswap-testkit/  fake-tui binary + scenario format, temp homes, ephemeral
                  Postgres, golden-screen helpers (dev-dependency only)
nix/
  home-manager.nix   client: package, agent user service, hub connection, auto policy
  nixos-aswapd.nix   hub: Postgres (from #59, extended), roles, aswapd system service
```

Dependency direction: `core` <- `kinds`, `pty`, `store` <- `aswap`, `aswapd`.
`kinds` depends on `core` only (it parses `core::Screen`, never a PTY).

Structural guards (tests in `aswap-testkit/tests/structure.rs`):
- `Provider::`/`"claude"`/`"codex"`/`"agy"` identifiers appear only in
  `crates/aswap-kinds` (plus test fixtures). Everything else goes through
  `&dyn AccountKind` looked up by `KindId`.
- No source file over 1000 lines (today: reset.rs 4548, runner.rs 3362,
  usage.rs 2817, coordination.rs 2664, agy.rs 2546, shared.rs 2004).

## 3. Account kind manifest

Each kind is one TOML file embedded with `include_str!` and validated by a
unit test at build time. Data that is a *fact about the provider* lives in
the manifest; behaviour that needs code is named in the manifest and
implemented behind the trait. Example (`crates/aswap-kinds/kinds/claude/manifest.toml`):

```toml
[kind]
id = "claude"
display = "Claude Code"
binary = "claude"
binary_env = "ASWAP_CLAUDE_BIN"        # real binary when PATH holds a wrapper

[home]
env = "CLAUDE_CONFIG_DIR"               # agy: flag = "--gemini_dir={home}"
default = "~/.claude"
credentials = [".credentials.json"]     # harvested, sealed, never shared
account_config = { file = ".claude.json", private_keys = [
  "oauthAccount", "primaryApiKey", "customApiKeyResponses", "userID",
  "anonymousId", "hasCompletedOnboarding" ],
  private_prefixes = ["account", "auth", "oauth", "organization", "subscription"] }
shared = "rest"                         # every other entry is symlinked/shared

[credentials]
access_only = "claude-sentinel"         # named impl in creds.rs
expiry = { pointer = "/claudeAiOauth/expiresAt", unit = "ms" }
identity = ["/oauthAccount/accountUuid", "/oauthAccount/organizationUuid"]
refresh_lead_s = 240                    # the CLI refreshes itself inside this window

[harness]                               # how aswapd drives the TUI (HarnessKind "tui-pty")
kind = "tui-pty"
argv = []
env = { DISABLE_AUTOUPDATER = "1" }
size = [160, 50]
lifecycle = "persistent"                # or "per-poll"
recycle_after_s = 21600
ready = { any = ['(?m)^\s*>\s'], timeout_s = 90 }
login_required = ['Select login method', 'Please run /login', 'OAuth error']
dialogs = [                             # first match wins, max 8 per start
  { match = 'Do you trust the files in this folder', keys = ["Enter"] },
  { match = 'Choose the text style',               keys = ["Enter"] },
  { match = 'Press Enter to continue',             keys = ["Enter"] },
]

[usage]
steps = [ { type = "/usage" }, { key = "Enter" },
          { wait = '(?i)current week', timeout_s = 30 } ]
dismiss = ["Escape"]
parser = "claude-usage-v1"              # named impl in screen.rs
interval_s = 900                        # default; [polling] settings override
floor_s = 300                           # per login identity, forced reads included

[run]                                   # client supervision ("interactive-pty")
new_session = ["--session-id", "{session}"]
resume = ["--resume", "{session}"]
limit_screen = "claude-limit-v1"        # screen classifier impl
transcripts = "projects/*/{session}.jsonl"
```

Codex differs in: `home.env = "CODEX_HOME"`, `credentials = ["auth.json"]`,
`access_only = "codex-external-tokens"` (today's `chatgptAuthTokens` mode,
empty refresh token), `expiry` from the access-token JWT `exp`,
`harness.env` empty plus a seeded `config.toml` with
`check_for_update_on_startup = false`, usage step `/status` or `/usage`
(version-gated: `usage.min_version`), `parser = "codex-status-v1"`,
`resume = ["resume", "{session}"]`. Agy: `home.flag = "--gemini_dir={home}"`,
`env = { XDG_CONFIG_HOME = "{home}/xdg", DBUS_SESSION_BUS_ADDRESS = "" }`,
`credentials = ["antigravity-cli/antigravity-oauth-token"]`,
`parser = "agy-usage-v1"` with model-family buckets.

### Traits (aswap-core, implemented in aswap-kinds / aswap-pty)

```rust
pub struct KindId(&'static str);

pub trait AccountKind: Send + Sync + 'static {
    fn manifest(&self) -> &Manifest;
    /// Hash of stable account identity (never raw tokens); aliases share it.
    fn identity(&self, creds: &Secret, account_config: Option<&Value>) -> Option<IdentityHash>;
    fn expires_at(&self, creds: &Secret) -> Option<u64>;
    /// Strip every refresh-capable field; add the kind's reload sentinel.
    fn access_only(&self, creds: &Secret) -> Result<Secret>;
    /// Parse a /usage screen. NotYet keeps waiting; Unrecognized is an error class.
    fn read_usage(&self, screen: &Screen, now: u64) -> ScreenRead; // Usage | NotYet | LoginRequired | Unrecognized
    /// Client-side: limit / expired-login / unsupported-model evidence.
    fn classify(&self, screen: &Screen) -> Vec<RunEvent>;
    fn transcript_event(&self, entry: &Value, since: SystemTime) -> Option<RunEvent> { None }
    fn resume_args(&self, session: &SessionId, original: &[OsString]) -> Result<Vec<OsString>>;
}

pub trait HarnessKind: Send + Sync {          // "tui-pty", "interactive-pty", "passthrough"
    fn launch(&self, spec: &LaunchSpec) -> Result<Box<dyn Harness>>;
}
pub trait Harness: Send {
    fn screen(&self) -> Screen;
    fn send(&mut self, keys: &[Key]) -> Result<()>;
    fn wait(&mut self, until: &dyn Fn(&Screen) -> bool, deadline: Instant) -> Result<Screen, WaitErr>;
    fn liveness(&mut self) -> Liveness;         // Running | Exited(status) ; never reaps early
    fn stop(self: Box<Self>, grace: Duration);  // SIGTERM pgroup, then SIGKILL pgroup
}
```

`LaunchSpec` = kind, home dir, argv, env, cwd, size. Harness kinds:
`tui-pty` (aswapd: headless vt100, no user terminal), `interactive-pty`
(client `run --auto`: user terminal forwarded, screen tapped for `classify`;
today's `terminal.rs`), `passthrough` (non-TTY one-shot). A step driver in
`aswap-pty` executes manifest `steps`/`dialogs` against any `Harness`.
Adding a provider = one manifest, one `mod.rs` implementing `AccountKind`,
golden screens, one line in `registry()`.

## 4. TokenStore and Postgres schema

```rust
/// Hub side (aswapd and hub admin). Holds refresh-capable secrets.
pub trait TokenStore: Send + Sync {
    fn lease_daemon(&self, host: &str) -> Result<DaemonLease>;      // singleton
    fn accounts(&self) -> Result<Vec<AccountRow>>;
    fn upsert_account(&self, a: &AccountSpec) -> Result<AccountId>;  // admin
    fn set_state(&self, id: AccountId, s: AccountState) -> Result<()>;
    fn secret(&self, id: AccountId) -> Result<Option<(Generation, Secret)>>;
    fn put_secret(&self, id: AccountId, expect: Generation, s: &Secret) -> Result<Generation>; // CAS
    fn publish_access(&self, id: AccountId, g: Generation, rows: &[SealedFor]) -> Result<()>;
    fn put_usage(&self, id: AccountId, u: &UsageRow) -> Result<()>;
    fn hosts(&self) -> Result<Vec<HostRow>>;
    fn take_requests(&self, after: RequestId) -> Result<Vec<Request>>;
    fn subscribe(&self, channels: &[Channel]) -> Result<Box<dyn Subscription>>;
}
/// Client side (every machine, hub included). Read-mostly, least privilege.
pub trait HubView: Send + Sync {
    fn accounts(&self) -> Result<Vec<AccountRow>>;
    fn settings(&self) -> Result<Settings>;
    fn usage(&self) -> Result<Vec<UsageRow>>;
    fn access(&self, id: AccountId) -> Result<Option<SealedAccess>>; // own host only
    fn request(&self, r: &NewRequest) -> Result<()>;                // poll / limit_hit / auth_rejected
    fn heartbeat(&self) -> Result<()>;
    fn subscribe(&self) -> Result<Box<dyn Subscription>>;
}
```

`FileStore` implements both over a 0700 directory (flock + inotify for
`subscribe`), for tests and a single machine without Postgres. `PgStore`
implements both with the synchronous `postgres` crate (as in #59).

Schema v1 (`aswap_schema` + one-transaction advisory-locked migrations, from #59):

```sql
CREATE TABLE aswap_accounts (
  id uuid PRIMARY KEY, kind text NOT NULL, label text NOT NULL,
  identity bytea,                      -- sha256 of stable identity, never email
  state text NOT NULL CHECK (state IN ('active','login','needs_login','disabled','removed')),
  reserved boolean NOT NULL DEFAULT false,
  updated_at timestamptz NOT NULL DEFAULT now(), UNIQUE (kind, label));
CREATE TABLE aswap_secrets (            -- refresh-capable; aswapd only
  account uuid PRIMARY KEY REFERENCES aswap_accounts, generation bigint NOT NULL,
  key_id text NOT NULL, nonce bytea NOT NULL, ciphertext bytea NOT NULL,
  harvested_at timestamptz NOT NULL);
CREATE TABLE aswap_hosts (
  name text PRIMARY KEY,               -- = Postgres role name, aswap_host_<name>
  pubkey bytea NOT NULL CHECK (octet_length(pubkey) = 32),  -- X25519
  enrolled_at timestamptz NOT NULL DEFAULT now(), last_seen timestamptz);
CREATE TABLE aswap_access (             -- access-only, sealed per host
  account uuid REFERENCES aswap_accounts, host text REFERENCES aswap_hosts,
  generation bigint NOT NULL, expires_at timestamptz,
  eph_pub bytea NOT NULL, nonce bytea NOT NULL, ciphertext bytea NOT NULL,
  PRIMARY KEY (account, host));
CREATE TABLE aswap_usage (              -- normalized Usage JSON; no ids, emails, banners
  account uuid PRIMARY KEY REFERENCES aswap_accounts, version bigint NOT NULL,
  observed_at timestamptz, attempted_at timestamptz NOT NULL,
  body jsonb, error_class text, next_poll timestamptz);
CREATE TABLE aswap_settings (key text PRIMARY KEY, value jsonb NOT NULL); -- auto policy
CREATE TABLE aswap_requests (
  id bigserial PRIMARY KEY, host text NOT NULL DEFAULT session_user,
  account uuid REFERENCES aswap_accounts,
  kind text NOT NULL CHECK (kind IN ('poll','limit_hit','auth_rejected','model_rejected')),
  at timestamptz NOT NULL DEFAULT now(), handled_at timestamptz);
CREATE TABLE aswap_events (id bigserial PRIMARY KEY, at timestamptz DEFAULT now(),
  account uuid, kind text NOT NULL, code text);  -- fixed codes only, capped by aswapd
CREATE TABLE aswap_daemon (one boolean PRIMARY KEY DEFAULT true CHECK (one),
  host text NOT NULL, pid integer NOT NULL, started_at timestamptz, heartbeat_at timestamptz);
```

Triggers `NOTIFY aswap, '<table>:<account>:<generation|version>'` on writes
to `aswap_access`, `aswap_usage`, `aswap_accounts`, `aswap_settings` and
`aswap_requests` (payloads carry no secret). NOTIFY is not durable, so every
listener resyncs by generation/version after (re)connecting.

**Encryption.** `aswap_secrets` is sealed with the hub master key (AES-256-GCM,
random 96-bit nonce, `key_id`, AAD = `namespace|account|secret|generation`:
#59's `crypto.rs`, unchanged). `aswap_access` rows are sealed per host:
ephemeral X25519 against the host's enrolled public key, HKDF-SHA256, AES-256-GCM,
AAD = `host|account|generation` (ring provides all of it). The master key
lives only on the hub (sops secret, owner `aswapd`, 0400); each host's private
key is generated by `aswap enroll` and never leaves that host. A DB dump,
a backup or a compromised client role yields no refresh token, and a host can
decrypt only its own rows.

**Roles** (created by `nixos-aswapd.nix`; PUBLIC loses CONNECT, as in #59):

| role | auth | rights |
|---|---|---|
| `aswapd` | unix peer (system user `aswapd`) | owner of all tables |
| `aswap_admin` | unix peer (wolf on hub) | accounts/settings/hosts write, requests insert; no `aswap_secrets` |
| `aswap_client` (group) | - | SELECT accounts, settings, usage; SELECT `aswap_access` WHERE `host = session_user` (RLS); INSERT requests (RLS `host = session_user`); UPDATE own `aswap_hosts.last_seen` |
| `aswap_host_<name>` | scram-sha-256 over tailscale0, pg_hba pinned to the host's /32; hub host via unix peer | member of `aswap_client` |

#59's connection policy stays: unix socket, loopback or Tailscale addresses
only, refused before connecting; statement timeouts on every query.

## 5. aswapd: keeping TUIs alive and harvesting tokens

aswapd is a NixOS system service on instantfill-vm under its own user
`aswapd` (homes in `/var/lib/aswapd/homes/<kind>/<identity>`, 0700), so
agents running as wolf on the hub cannot read refresh tokens. Provider
binaries come from the module's pinned packages, not PATH. The service has
`MemoryMax`, `TasksMax` and `KillMode=control-group`.

**Singleton.** Startup takes `pg_advisory_lock` on a dedicated connection and
upserts `aswap_daemon`; heartbeats every 10 s. A second aswapd exits.

**One harness per login identity**, not per label: aliases share it, so a
login is polled and refreshed once. Per harness a thread runs:

```
Down -> Starting -> (dialogs) -> Ready <-> Polling
          |                       |-> Recycling (age > recycle_after_s, RSS > cap, binary changed) -> Starting
          |-> NeedsLogin (login_required matched; account state needs_login, event, no restart)
          `-> Wedged (timeout, unknown modal, exit) -> Down, backoff 30 s .. 30 min
```

Starts are staggered (one per 5 s); at most two polls run at once. Polls
happen at `interval_s`, on a `poll`/`limit_hit` request (respecting
`floor_s` per identity; a passed window reset bypasses the interval once, as
today), and **refresh-driven**: at `expires_at - refresh_lead_s` aswapd runs a
poll, because the TUI refreshes its own token before an API call inside its
lead. If the harvested expiry has not moved by `expires_at - 60 s`, the TUI
is restarted (startup refresh); still unchanged at expiry → event
`refresh-stalled`, account health `stale`. Usage `per-poll` lifecycle (spawn,
ready, steps, exit) is available per kind for providers whose idle TUI is
too expensive.

**Reading usage.** The step driver types the manifest steps, waits for the
pattern, snapshots the vt100 screen, calls `AccountKind::read_usage`, then
sends `dismiss`. `Unrecognized` keeps the last known usage (marked stale) and
records `screen-unrecognized` with the parser id and a SHA-256 of the
normalized screen; raw screens are never logged. `aswapd capture <account>`
writes the current screen to a private 0600 file on the hub for building a
*synthetic* golden fixture by hand; it never enters the repo as captured.

**Harvesting tokens.** An inotify watch on each home's credential
directories (CLIs write by rename: `IN_MOVED_TO`, `IN_CLOSE_WRITE`), plus a
30 s stat fallback, debounced 200 ms. On change: parse; reject (event
`identity-mismatch`, nothing published) unless `identity()` equals the
account's; if bytes differ from the last generation, `put_secret` with CAS
(generation + 1), compute `access_only`, seal one row per enrolled host,
`publish_access` in the same transaction, NOTIFY. Account-bound config
(`account_config` private keys) is harvested the same way. At startup a home
whose credential file parses and matches the identity is harvested (the CLI
is its only writer, so it is never older than the DB); a missing or corrupt
home is materialized from `aswap_secrets`.

**Login and admin.** `sudo -u aswapd aswapd login <kind> <label>` pauses that
identity's harness, runs the provider TUI in the foreground in the account's
home (the user completes the provider's own browser/device flow), then
harvests and resumes. Re-login of an expired account is the same command;
`aswap status` prints it verbatim. `aswapd import` (cutover only) reads an old
file store. `aswap admin hosts add <name>` (as `aswap_admin`) registers a
host's public key and creates its role. Settings (`aswap auto ...`) are
written to `aswap_settings` by the admin role.

**Requests.** aswapd LISTENs on `aswap`; `poll` → poll now (floor permitting);
`limit_hit` → poll now, ignoring interval but not floor; `auth_rejected` →
compare generations: newer than the reporter's → republish; same and the
hub TUI is healthy → poll to confirm; hub TUI on a login screen →
`needs_login`. `model_rejected` is recorded for the catalog (section 9).

## 6. Clients: getting tokens and usage

**Recommendation: Postgres over Tailscale with LISTEN/NOTIFY, not an aswapd
socket/API.** Postgres already gives per-host authentication (scram, pg_hba
per /32), row-level authorization (RLS), transactions, durability while
aswapd restarts, and push (NOTIFY) — all through the `postgres` crate, which
pulls no HTTP stack. A custom aswapd API would need its own authentication
(Tailscale identity needs the tailscaled LocalAPI, which is HTTP, banned),
its own durability and its own protocol tests, and would make clients depend
on aswapd being up rather than on the database. The cost is a tokio-based
`postgres` dependency and one TCP connection per host.

Each machine, the hub included, runs **`aswap agent`** (Home Manager user
service):
- one connection as `aswap_host_<name>`, `LISTEN aswap`, TCP keepalive 15 s,
  reconnect with backoff 1–30 s and a full resync by generation/version;
- keeps the **mirror** `$XDG_DATA_HOME/aswap/hub/`: `accounts.json`,
  `settings.json`, `usage.json`, and per account `access/<id>.json`
  (decrypted access-only credentials, 0600), each written by temp + rename;
- hands a new generation to every live launch view of that account at once
  (today's hand-out under the view locks: liveness records name their view);
- forwards queued requests (`hub/outbox/`, so limit reports made while offline
  are delivered later) and heartbeats `last_seen` every 60 s.

Supervisors, `status`, `list`, `sessions` and `waybar` read only the mirror.
If the mirror is older than 120 s and the agent is not running, a supervisor
does one direct `HubView` read itself. `aswap usage --refresh` inserts `poll`
requests and waits up to 30 s for the new usage versions. Status shows
`hub: ok | unreachable since T | aswapd down since T` from the mirror and
`aswap_daemon.heartbeat_at`.

Launch views stay as today (`shared.rs`): per-run private auth file,
everything else shared. The auth file is `access_only()` output: Claude
gets the public reload sentinel (`OWNER_MANAGED`) so its 401 path re-reads
the file; Codex gets `chatgptAuthTokens` with an empty refresh token; agy
gets the access token only (today it receives the whole login; see Q6). MCP
OAuth records stay per machine (`mcp/claude.json`), merged into views as now.

## 7. Auto-switching on a client

`aswap run --auto <kind> -- args` is unchanged for the user:
1. Choose an account from mirror usage with `core::select` (threshold,
   prefer, reserved, rejected-for-this-run, aliases); build the view from
   `access/<id>.json`; launch via `interactive-pty`.
2. Watch `classify()` on the screen tap and `transcript_event()` on the
   tracked transcript (today's `limits.rs` evidence rules, redraw guards and
   confirmation windows, now per kind).
3. On a limit: enqueue `limit_hit`, mark the account blocked for this run,
   take the switch gate (local, per machine), choose the next account from the
   mirror, swap the view's auth to it, resume the exact session
   (`resume_args`). aswapd's immediate re-poll publishes fresh usage that
   every machine sees within a second.
4. On an auth error: if the mirror has a newer generation than the view
   started with, it is a rotation race: reload and resume on the same account
   (max three per run, as today). Otherwise enqueue `auth_rejected`, exclude
   the account for the run and switch.
5. Hub unreachable: keep using mirror usage (shown stale) and the last access
   tokens until they expire; no local polling, no local refresh. When the
   current token has expired and no newer one exists, the supervisor stops the
   provider, prints `hub unreachable; resume with aswap run --auto ...` and
   keeps the session id.

Local-only state stays local: leases (`live.rs`, plus #53's macOS backend),
switch gate, run views, retention, rename journal, session tracking.

## 8. Failure modes

| failure | effect | handling |
|---|---|---|
| aswapd down, Postgres up | no new usage, no new tokens | clients use mirror; status shows aswapd heartbeat age; systemd restarts; tokens valid ~hours |
| Postgres down / hub offline | as above plus no requests | agent backs off, outbox queues; runs continue until token expiry |
| Tailscale partition of one client | that client only | same as above for that host |
| CLI rotates, old access token revoked within seconds | clients see 401 | harvest <1 s + NOTIFY <1 s + view hand-out; sentinel reload retries; rotation-race resume as backstop |
| TUI never refreshes before expiry | all hosts lose that account | refresh-driven poll, restart at expiry-60 s, `refresh-stalled` event, health stale |
| provider changes its screen | `screen-unrecognized` | last-known usage marked stale; pinned provider versions; golden fixture + parser update; never a guessed number |
| unknown modal / onboarding | harness Wedged | dialog rules; after 3 wedges in an hour stop retrying, event |
| login expired / revoked | `needs_login` | excluded from selection; status prints the `aswapd login` command |
| wrong account logged into a home | identity-mismatch | nothing harvested or published; event |
| two aswapd | split-brain refresh | advisory-lock singleton; second exits |
| master key lost | secrets unreadable | re-login all accounts (homes still hold plaintext creds: `aswapd rekey --from-homes`) |
| client key lost | host cannot decrypt | re-enroll host; old rows deleted |
| TUI memory growth | OOM | recycle on RSS cap and age; service MemoryMax |
| provider auto-update in TUI | screen drift | updates disabled in harness env/config; binaries pinned by Nix |
| clock skew | wrong reset/expiry math | times from the hub's clock in rows; clients compare with own clock only for display |

## 9. What happens to existing features

| feature | fate |
|---|---|
| OAuth refresh (`refresh.rs`, reqwest) | deleted; `access_only`/`launch_auth` transforms move to `kinds/*/creds.rs` |
| SSH sync (`coordination.rs`, `sync`, HM `refreshOwner`/`syncHost`/`syncProfiles`) | deleted; replaced by hub + agent |
| Claude headless `/usage` (`claude_usage.rs`) | runner deleted; text/reset-spec parsing moves to `kinds/claude/screen.rs` |
| Codex `app-server` usage (`usage.rs::codex_rpc`) | deleted; `/status`/`/usage` screen parser |
| Codex model catalog (`models.rs`, `model/list`) | replaced: harvest the CLI's own model cache from the hub home if present, else unknown = eligible and M17's explicit rejection handling (Q4) |
| Codex reset redemption (M19, `reset.rs` app-server port) | `decide` kept in core; port reimplemented as a TUI action (manifest `[actions.redeem_reset]` steps on the /usage screen) in aswapd, off by default (Q3) |
| agy headless quota + idle renewal (`agy.rs` renew, `RenewIdle`) | deleted; the persistent agy TUI refreshes itself and is harvested |
| agy weekly keeper | moves to aswapd: types the prompt into the agy harness TUI (Q5) |
| `--activate-live`, `auto watch` monitor | dropped on clients (Q7); waybar reads the mirror |
| per-store usage cache, backoff, alias sharing | moves to the aswapd scheduler (one per identity) |
| hot updates (#53 `hot_update/`) | not ported now; revisit after cutover |

### Keep/reuse from PR #59 (feat/postgres-store) — do not merge it as is
- `storage/crypto.rs` (AES-GCM sealing, key file checks), `migrations.rs`
  (versioned, advisory-locked, refuse newer), the address policy and statement
  timeouts in `postgres.rs`, `nix/nixos-postgres.nix` (extended with roles,
  RLS and aswapd), `storage migrate/verify` ideas for `aswapd import --verify`,
  tests/storage.rs patterns.
- Drop: `mirror.rs` (hydrate a local working copy and commit on unlock),
  `aswap_refresh_owner` (replaced by `aswap_daemon`), the `StorageBackend`
  key/value surface (replaced by the typed traits), the Home Manager assertion
  tying Postgres to `refreshOwner`.

### Keep/reuse from PR #53 (wolf/unix-supervision-review) — do not merge it as is
- `child_process::exited_unreaped` → `aswap-pty`; Linux-only `PR_SET_PDEATHSIG`
  guard; `live/darwin.rs` macOS boot UUID and process birth times → client leases.
- `hot_update/policy.rs`'s pure `Decision`/`Candidate` split of `choose` →
  `aswap-core::select` (numbers, flags and enums only).
- Drop for now: registry, worker, `hot-update` command.

### Deleted outright
`src/refresh.rs`, `src/coordination.rs`, `tests/refresh.rs`, `tests/sync.rs`,
`reqwest` (and transitively hyper/h2/rustls-for-HTTP), headless runners in
`claude_usage.rs`/`agy.rs`, `usage.rs` fetch/RPC, `models.rs` RPC, the
`reset.rs` app-server port, the `sync` subcommand and its HM options,
`tests/no_direct_http_usage.rs` (superseded by the stronger guard below).
AGENTS.md and CLAUDE.md permanent-rule text is rewritten to rules 1–3.

## 10. Test strategy

**aswap-testkit**
- `fake-tui`: a small Rust binary that plays a scenario TOML: screens
  (text with ANSI, rendered at the PTY size), transitions on typed input
  (`"/usage\r"` → usage screen), timers (slow start, wedge), side effects
  (rewrite its credential file with a new synthetic token = a rotation; delete
  it = logout; exit code), and a "provider log" of what it received. The same
  binary stands in for claude, codex and agy via `ASWAP_*_BIN`. Replaces the
  Python fixtures (`wake_provider.py`, `tests/hot_update.py`).
- `TempHome`, `TempStore` (FileStore), `TempPg` (initdb + postgres on a unix
  socket in a tempdir; `postgresql` comes from the dev shell and Nix checks),
  synthetic credential builders per kind (fake JWTs, fixed fake emails on
  `example.invalid`).

**Golden screens**: `crates/aswap-kinds/tests/screens/<kind>/<parser>/<case>.screen`
with `<case>.expect.json` (normalized `Usage` or `NotYet/LoginRequired/
Unrecognized`). Hand-authored, synthetic, reviewed for identity data; each
rendered through vt100 at 80×24 and 200×60 to test wrapping. A test asserts
every parser id named by a manifest has at least one golden per outcome.

**Layers**
1. core: pure unit/property tests (selection, reset decide, manifest validation).
2. kinds: goldens; `access_only` never leaves a refresh-capable field
   (property test over random JSON shapes); identity hashing.
3. pty: harness lifecycle against fake-tui (dialogs, wedge timeout, pgroup
   kill, no zombies, PDEATHSIG).
4. store: FileStore and PgStore pass one shared trait-conformance suite; RLS
   tests (host A cannot read host B's access rows or any secret; cannot insert
   requests as another host); NOTIFY on every write; schema migration refuses newer.
5. aswapd: scenarios with fake-tui: rotation → harvested, sealed, notified;
   identity mismatch; needs_login; refresh-stalled; recycle; singleton.
6. end to end: TempPg + aswapd + two `aswap agent`s + `aswap run --auto` on
   fake-tui: limit → failover + exact resume; rotation → view updated < 2 s;
   hub killed → stale display and clean stop at expiry; outbox replay.

**No-HTTP guard** (`aswap-testkit/tests/no_http.rs`, also a Nix check):
- `cargo metadata` resolve for `aswap` and `aswapd` (normal + build deps):
  fail on any of `reqwest hyper h2 ureq isahc curl curl-sys attohttpc surf
  http-body hyper-util tower-http`.
- source scan of `crates/*/src` (not test data): no `https?://` with
  anthropic.com, claude.ai, claude.com, openai.com, chatgpt.com, google.com,
  googleapis.com; no `TcpStream::connect`/`UdpSocket` (Postgres connects
  inside its crate).
- Nix check: `strings` of the built binaries contains no `reqwest`/`hyper::`.

## 11. Migration and cutover (from today's SSH owner "server")

0. **Deploy freeze.** All machines stay on the current release
   (0.2.2-preview.agy.12, SSH sync) until step 6. Main may lose refresh/sync
   early (P1) without affecting them.
1. **Hub infra.** Enable `nixos-aswapd.nix` on instantfill-vm with
   `aswapd.enable = false`: Postgres, roles, master key (sops), firewall on
   tailscale0 only.
2. **Accounts.** For Claude and Codex, `aswapd login` each account fresh on
   the hub (new refresh chain; the old owner's chain keeps working and nothing
   copies a refresh token across machines). For agy, `aswapd import --from
   <old store>` is acceptable (Google does not rotate refresh tokens). Labels
   and auto settings import from the old `state.json`.
3. **Shadow (≥ 2 days).** Start aswapd. Clients still use SSH sync. Compare
   `aswap usage --json` on the old owner with hub rows per account (a script
   diffs used% within 2 points and reset times within 2 minutes); watch for
   `screen-unrecognized`, wedges, refresh-stalled, memory.
4. **Enroll.** On dev-wolf, laptops and the hub user: `aswap enroll`,
   `aswap admin hosts add`, agent in observe mode (mirror only, no hand-out).
   Verify mirrors decrypt and update on rotation.
5. **Cut over host by host** (dev-wolf first): let runs finish or stop them,
   switch Home Manager from `syncHost` to `hub = { host, keyFile, passwordFile }`,
   deploy the new release, start new runs. Then the old owner: `aswap sync
   --off`, stop its services, switch it to hub mode too.
6. **Rollback window (7 days).** Keep the old owner store untouched; rollback
   = redeploy old release + `sync --owner` there + `syncHost` on clients.
7. **Decommission.** Remove old stores' credentials (`aswap remove` on the
   old owner), delete legacy dirs, close M8/M10/M18 sync items.

If "server" *is* instantfill-vm, steps 1–2 happen there and the old owner
service is stopped at step 5 instead of moved.

## 12. Implementation plan (PR-sized, for parallel workers)

Open PRs #48–#51 should be merged or closed before P0; #53 and #59 are
mined (section 9), not merged.

| id | PR | depends on | notes |
|---|---|---|---|
| P0 | Workspace skeleton: move the crate to `crates/aswap` unchanged; empty core/kinds/pty/store/testkit/aswapd crates; flake builds all | – | serial, small; everyone rebases on it |
| P1 | Rules + guard: delete `refresh.rs`, reqwest, refresh call sites (runs get creds as stored); new `no_http` guard; rewrite AGENTS/CLAUDE rule | P0 | breaks owner refresh on main (deploy freeze) |
| P2 | aswap-core: types, `Screen`, manifest schema + validation, pure `select` (from usage.rs + #53 policy), `reset::decide` | P0 | moves code, keeps tests |
| P3 | aswap-pty: PTY + hygiene + vt100 Screen + step driver; `tui-pty` and `passthrough` harnesses | P0, P2(Screen) | from terminal.rs, claude_usage ProcessGroup, #53 |
| P4 | aswap-testkit: `fake-tui` + scenario format, TempHome/TempStore/TempPg, structure guards (warn-only until P9) | P0 | parallel with P2/P3 |
| P5a/b/c | kinds: claude / codex / agy manifest + `AccountKind` + screen parsers + creds transforms + goldens | P2, P4 | three independent PRs |
| P6a | aswap-store: traits, FileStore, crypto (#59), sealing, conformance suite | P2 | |
| P6b | PgStore: schema v1, roles, RLS, NOTIFY triggers, address policy; `nixos-aswapd.nix` Postgres part | P6a, P4(TempPg) | |
| P7a | aswapd core: singleton, harness pool + state machine, scheduler (interval, floor, refresh-driven), usage publish | P3, P5a, P6a | one kind suffices to start |
| P7b | aswapd harvester + per-host publish + requests + `login`/`import`/`capture`/`hosts` | P7a, P6b | |
| P8 | `aswap agent` + `enroll` + mirror + view hand-out + outbox; status/list/waybar/sessions from mirror | P6b | parallel with P7 |
| P9a | Split runner.rs/shared.rs/limits.rs into client modules behind kind traits (no behaviour change) | P2, P5* | can start after P5a with claude |
| P9b | Client run/auto on the mirror; limit/auth reports; delete codex_rpc, headless runners, agy renew, models RPC, `usage` polling | P8, P9a | structure guards become hard failures |
| P10 | Delete SSH sync + HM options; new HM client options and aswapd NixOS service | P8, P9b | |
| P11a | Codex reset redemption as a TUI action (off by default) | P7b, P5b | after Q3 |
| P11b | agy keeper in aswapd; codex model cache harvest | P7b, P5b/c | after Q4/Q5 |
| P12 | End-to-end suite (2 agents + aswapd + fake-tui), shadow-compare script, cutover runbook, DESIGN/README rewrite | P7b, P9b, P10 | |
| P13 | Cutover (ops, section 11) | P12 | Wolf + PM |

Critical path: P0 → P2 → P3/P5a → P7a → P7b → P12 → P13. Maximum
parallelism after P2: P3, P4, P5a–c, P6a, P9a.

## 13. Open questions for Wolf (with recommendations)

1. **Dedicated `aswapd` system user on the hub?** Rec: yes; wolf's own agents
   on instantfill-vm then cannot read refresh tokens; admin via `sudo -u aswapd`.
2. **Bootstrap: fresh logins on the hub or import from the current owner?**
   Rec: fresh logins for Claude/Codex (no refresh token ever copied between
   machines), import for agy.
3. **Codex reset redemption (M19)** is an app-server request, now banned.
   Rec: keep the pure decision, redeem by driving the TUI's own "Redeem reset"
   from aswapd, off by default, after cutover. Alternative: drop the feature.
4. **Codex model eligibility (M17)** used app-server `model/list`. Rec:
   harvest the CLI's own on-disk model cache in the hub home; unknown means
   eligible, relying on explicit model-rejection handling.
5. **agy weekly keeper** sends a prompt. Rec: keep, moved into aswapd typing
   into the agy TUI, still off by default.
6. **agy clients get access-only tokens** (today they get the whole login).
   Rule 3 requires it; agy's reload-on-401 behaviour is unverified. Rec:
   verify during shadow; if agy cannot reload, run agy clients with
   `per-poll`-style restarts on rotation (resume the exact session).
7. **Drop `--activate-live` and the client `auto watch` monitor?** Rec: yes;
   all launches go through `aswap run` (PATH wrappers via `ASWAP_*_BIN`).
8. **Persistent TUIs vs spawn per poll.** Rec: persistent with recycle
   (cheap polls, refresh-driven polls are instant); `per-poll` per kind if
   memory on instantfill-vm is tight. How many accounts per kind to budget for?
9. **Client DB auth.** Rec: scram passwords per host (sops) over Tailscale,
   pg_hba pinned to each /32, no Postgres TLS (WireGuard encrypts).
10. **Client platforms.** Are laptops macOS? Rec: support Linux + macOS
    clients (agent + run), hub Linux only.
11. **Is "server" the same machine as instantfill-vm?** Changes cutover steps 1–5.
12. **CLI-chosen refresh timing.** The CLI refreshes inside its own lead
    (Claude ~minutes before expiry), so clients get new tokens later than the
    old 15-minute margin. Rec: accept and measure the 401 rate during shadow.
