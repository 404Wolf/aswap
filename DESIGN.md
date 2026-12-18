# aswap design

## M0: reference findings

Source reviewed: realiti4/claude-swap, local reference checkout supplied in
GOALS.md, especially paths.py, credentials.py, oauth.py, switcher.py,
autoswitch.py, poll_policy.py, session.py, settings.py and pace.py.
claude-swap is MIT, copyright 2026 Onur Cetinkol; its notice must be retained.
No user credentials or reference runtime stores were inspected.

The reference provides add/list/switch/remove, usage, best/next-available
selection, auto monitoring, aliases and account policies, mappings, isolated
parallel sessions, JSON output, TUI and macOS menu bar. aswap targets the
Linux command-line subset specified in GOALS.md, with a Waybar stream instead
of the reference's platform-specific UI.

On Linux its store is XDG_DATA_HOME/claude-swap (default
~/.local/share/claude-swap); legacy macOS/Windows storage is
~/.claude-swap-backup. It separates configs, credentials, sessions, mappings,
settings and cache/usage.json, with advisory locks and atomic private writes.
Claude credentials resolve to CLAUDE_CONFIG_DIR/.credentials.json or
~/.claude/.credentials.json. Global config uses legacy .config.json when
applicable, otherwise CLAUDE_CONFIG_DIR/.claude.json or ~/.claude.json.
Default switching saves the old credentials/config, replaces credentials and
account identity while preserving unrelated global config. This is a file
swap, not an environment change. Running Claude processes can pick it up;
it does not normally kill and restart every session.

Usage is GET https://api.anthropic.com/api/oauth/usage with Authorization:
Bearer, anthropic-beta: oauth-2025-04-20, User-Agent: claude-swap/1.0 and a
5-second timeout. It returns five_hour and seven_day utilization/reset values,
plus optional model windows. The profile endpoint is /api/oauth/profile;
refresh uses https://platform.claude.com/v1/oauth/token. These are provider
interfaces, not a stability guarantee. The reference caches successful usage,
coordinates polls, distinguishes stale/unknown from zero, honors Retry-After
and backs off rather than burning quota probing a saturated usage endpoint.
Normal freshness floor is 180s, active cadence up to 300s, idle/exhausted up
to 600s; bounded urgent mode is 60s. Recent 429s increase cadence up to 1800s.

Auto defaults: threshold 90%, cooldown 300s, hysteresis 10 points, unhealthy
failover after 3 ticks. It compares all relevant windows and selects the
eligible account with most headroom, with additional reset-aware strategies
and per-account/weekly overrides. pace.py compares weekly consumption with
elapsed window fraction (15 points ahead is significant). aswap will
use conservative shared caching and max-window utilization with hysteresis.

`cswap run` uses a persistent isolated CLAUDE_CONFIG_DIR per account, seeded
with plaintext credentials. It shares selected settings via links by default;
history sharing is opt-in. `-- --resume` forwards resume to Claude, which
finds transcripts under projects/. Default auto swapping preserves the live
session. A profile-changing restart must explicitly preserve session history;
never invent a session ID or replay a prompt automatically on arbitrary errors.

macOS uses Keychain services (hashed config-dir service names for profiles)
with plaintext fallback. Windows uses file storage and copy-based sharing.
aswap initially supports Unix/Linux files only; it must not claim macOS
Keychain support. No keychain inspection is needed for development.

## Implementation boundaries

### PERMANENT RULE: No direct provider HTTP usage API calls

`aswap` is **permanently banned** from directly calling any provider HTTP
usage, quota, account, or billing API endpoint (such as
`api.anthropic.com/api/oauth/usage`, `chatgpt.com/backend-api/wham/usage`, or
`claude.ai/api/...`). All usage polling MUST go through the official provider
CLI inside an isolated per-account access-only sandbox:

- **Claude**: `claude --safe-mode -p /usage --output-format stream-json --verbose --no-session-persistence --strict-mcp-config --no-chrome` (`src/claude_usage.rs`), parsing the CLI's structured `usage_report.rate_limits.limits` twin with text/ANSI fallback for older CLI builds.
- **Codex**: `codex app-server --listen stdio://` JSON-RPC `account/rateLimits/read` (`src/usage.rs`), with initialize/initialized handshake.
- **Agy**: `agy -p /usage --output-format json` (`src/agy.rs`), zero-turn print mode.

Every spawned CLI poller receives only the profile's access token (never the
refresh token), a strict wall-clock timeout, and `PR_SET_PDEATHSIG(SIGKILL)`:
- Claude (`src/claude_usage.rs`): `env_clear()`, disposable `0700` `HOME` + XDG/temp tree (deleted on drop), `setsid()` process group, and non-reaping `waitid(WNOWAIT)` + `-pgid SIGKILL` cleanup on normal exit, timeout, and drop.
- Codex (`src/usage.rs`): disposable `0700` `CODEX_HOME` (deleted on drop), `setsid()` process group, and `-pgid SIGKILL` cleanup on drop.
- Agy (`src/agy.rs`): `env_clear()`, disposable `0700` `HOME` + XDG/temp tree (deleted on drop), and `PR_SET_PDEATHSIG(SIGKILL)`.
Raw stdout, stderr, and sandbox debug logs never enter errors, caches, or logs.

The **only** permitted HTTP client in `src/` is OAuth token refresh in
`src/refresh.rs` (`https://platform.claude.com/v1/oauth/token` and
`https://auth.openai.com/oauth/token`), which requires single-owner locking and
atomic pending-sidecar crash recovery. `tests/no_direct_http_usage.rs` enforces
this boundary automatically in `cargo test` and `nix flake check`.

Store data only below XDG_DATA_HOME/aswap, with validated labels instead
of email-based paths, private directories and files, a process-wide store
lock and independent per-session liveness records. Metadata and secret bytes are separate;
metadata/usage output never serializes credentials. Error text must not
include provider response bodies, credentials, arbitrary filesystem paths or
child stderr. Tests create synthetic credentials at runtime in temp dirs.
Development commands never inspect real Claude/Codex homes.

Switch selects the default profile for aswap launchers; Claude additionally
supports an explicit default-file activation operation. Isolated run never
rewrites another profile. Avoid sharing writable auth files or replacing
Home Manager managed files. Managed provider processes only receive access tokens;
canonical refresh/write-back is serialized by aswap. Never restore stale backup credentials.

Codex uses CODEX_HOME profiles with auth.json. Quota should be read through
Codex's app-server account/rateLimits/read RPC, with initialize/initialized
handshake, rather than scraping a terminal UI or guessing a private endpoint.
Primary/secondary windows expose usedPercent, windowDurationMins, resetsAt;
missing limits (including API-key accounts) remain unknown. Multiple named
rate-limit buckets may exist. See official protocol documentation:
https://learn.chatgpt.com/docs/app-server and configuration documentation:
https://developers.openai.com/codex/config-basic .
No direct OpenAI API key is needed: aswap delegates auth to Codex.

## Implemented session behavior

`aswap switch` selects the profile for future `aswap run` invocations.
`--activate-live` explicitly requests the reference-style default credential
swap; symlinks and malformed global config are refused. This avoids silently
rewriting a Home Manager managed login. `auto ... watch --activate-live` is
the equivalent default-login monitor. Unrelated default processes are never
killed by the monitor.

`run` uses a private authentication view for both plain and supervised launches.
State is shared with the caller's provider home. `run --auto` forwards provider
arguments on the first launch, then preserves options while replacing selectors
with the exact tracked session ID and omitting one-shot prompt/print/stdin input.
Clean exits do not restart; forced switches send the configured follow-up unless
disabled. Restarts are capped at eight per hour (per run, before 2026-11-14:
a session living for days could exhaust it and then sit at a limit). Limit
rejections lapse after a doubling hold once a fresh reading is below the
threshold, or after a verified window reset with quota remaining. When every
alternative is at or above the soft threshold, an exhausted session uses the
least-used eligible account below 100% as a last resort and logs that decision.
Login and model rejections last the run. No code changes the caller's cwd.

Every supervisor restart (an account switch, a return to a recovered account, a
resume on a rotated token) first takes the switch slot (`src/switch_gate.rs`),
with the provider stopped and the terminal still responsive. At most one slot
is granted per `switch_interval_seconds` (default 4; 0 disables) across all
providers and supervisors sharing the account store (`$XDG_DATA_HOME/aswap`),
so a shared limit or reset doesn't relaunch every session at once. The gate
spaces grants: the account commit and launch after a grant take their own
time, and a grant whose commit finds no eligible account is spent. Waiters
queue first come, first served in `switch-gate.json`, read and rewritten only
under an exclusive `flock` on `switch-gate.lock` next to `state.json`. The
clock is read under the lock, the lock is never held across a sleep, each try
for it lasts at most 250 ms, and the state is written once without the store's
retries. A busy lock (its holder stalled on a slow disk) is retried between
terminal pumps for up to 30 s or two intervals, whichever is longer, so a
short stall still spaces the herd; past that, or when the gate can't be
opened, read or written, the restart goes through with a warning. Each waiter refreshes its ticket's heartbeat (the head
on every poll); a ticket silent for two intervals plus slack (18 s at 4 s) is
dropped, so a killed or stopped waiter holds up those behind it for at most
that long, and a waiter that stops waiting removes its own. The recorded
switch never moves back unless it is more than that TTL ahead of the clock,
which means the clock stepped back; it then counts as now. Initial launches are
not gated: nothing has a limit yet, and a delay would only slow a new session.
The per-session Wake stagger (1–30 s) still spreads quota checks; the gate is
the hard cap on restarts only.

Store trouble (a full disk, EIO, EAGAIN) never ends a provider. Store locks and
private writes retry with backoff, but under the store lock for at most 1.5
seconds: every supervisor takes that lock on its terminal thread, so a long
wait there would freeze every session's UI. Longer waits retry the whole locked
step with the lock released in between. A supervisor waits up to ten minutes while
no provider runs (preparing a launch or a restart) and one second per attempt
while one does, when a failed bookkeeping step (leases, tracking, choosing an
account, recording a limit) is reported once and retried on later ticks. If
a switch can't be committed, the conversation resumes on the same account. The
monitor logs a failed tick and tries again. Locks and directories are chmodded
only when their mode differs, since a full ZFS/btrfs refuses even an unchanged
chmod.

OAuth refresh now follows the provider-native flows below on an explicit owner.
Every managed CLI receives an access-only view, on the owner as well as followers.
Active local runs refresh canonical credentials through aswap; inactive background
refresh requires the explicit owner role. Followers consume only the owner's
access tokens and quota. Session count never determines account eligibility.

Interactive auto sessions use a Linux PTY, forwarding terminal I/O and window
size while preserving native provider UIs. Signal cleanup restores terminal
mode on normal handled termination. Before default-file activation, private
live-backups preserve the outgoing login (the newest 20 per provider). It is
saved to a profile only when it is the same account (the authoritative account
key), aswap put that profile's login live in this same slot (live-activations
holds one record per live auth file, written last, once an activation
stands), the profile still holds it, and the slot now holds another: only the
provider's CLI rotates the slot, so that is its newest login. It is installed
as a refresh would (aliases, running views, backoff). Without that record,
with a profile changed since, or with a pending rotation, nothing is saved,
and aswap says so. A different or unknown account is backed up only, and
aswap prints the backup and the `aswap restore <provider> <label> --from
<backup>` command (same account only). `restore` refuses, without `--force`,
when the profile's login changed since the backup or a rotation is pending;
the replaced login and any pending copy are backed up first.

## Profile quota display and identity

Usage transport and cache remain isolated per provider/label: Claude reads the
profile credential file, Codex receives that profile as CODEX_HOME, and each
profile has its own usage-cache.json. OAuth usage utilization and Codex
usedPercent are percentage points (0–100); values below one are not rescaled.
The old single remaining-quota line used the maximum utilization of all windows,
so equal weekly observations could conceal different session headroom. Status
now refreshes through the existing TTL/backoff gate and renders separate windows;
list stays offline and explicitly labels cached observation age. Automatic
selection and the JSON compatibility summary retain the conservative maximum.
Tests reproduce equal weekly limits with different session limits synthetically.

Human terminal views read email and tier hints from each profile's local config
and auth claims. Neither those hints nor account fingerprints enter JSON,
Waybar, cache files, diagnostics or errors. Duplicate matching compares SHA-256
hashes of stable account identity (including Claude organization when present),
with email as a fallback. It never hashes or compares raw tokens. Missing identity
is unknown, not a duplicate; identity extraction failures do not expose content.
Status preserves old observations during backoff but labels them unavailable;
expired windows are shown as last observed rather than current quota. Terminal
rendering strips control characters from local hints and wraps to terminal width.

## Label rename and forced-switch follow-up

Rename validates both labels and holds the store lock while checking old/new
live-session records and legacy locks. It moves the profile (including usage-cache.json and native histories)
and sessions/<provider>/<label>, then relabels the account and active selection.
Auto policy is provider-wide and survives unchanged, including cooldown and the
resume prompt. No separate label-keyed usage cache or policy exists. A private
rename-transaction.json journal makes interrupted moves recoverable: the next
store lock finishes the directory moves and atomic metadata replacement before
returning to a reader. Preflight refuses existing destination metadata/directories,
symlinks and running profiles. Lock files are retained to avoid inode-lock races.

New launch views live below runtimes/<provider>/<initial-label>/run-*; the
history owner's per-session liveness record remains registered across account switches to protect migration
and rename. Canonical transcripts live in the caller's shared provider home.
Legacy sessions/<provider>/<label>/run-* and anonymous sessions/run-* histories
are migrated as new files when the owning/all provider profiles are idle.

Auto settings persist resume_prompt as nullable text. Missing fields receive the
default follow-up; null disables it. A forced switch uses --resume <tracked UUID>
for Claude or resume <tracked UUID> for Codex. Prompts are literal argv elements,
never shell text. One-shot input is dropped with a generic note; options retain
their original spelling, order and values. Option arity is a parsing aid, not an
allowlist. CLI help can describe otherwise unknown options; if arity is ambiguous,
the initial launch still passes everything through but restart fails safely.

## Shared-state layout and migration

Use unprivileged per-entry symlinks, rather than user-namespace mounts: the
providers support config-home overrides and ordinary filesystem paths, symlinks
work without kernel/userns dependencies, and the layout is portable across the
three Linux machines. Auth is always a regular private file in the launch view;
canonical profile files retain only auth, account-bound config and aswap metadata.
All other ordinary home entries, including future provider entries, are shared.
Known history directories exist before symlinking so native directory creation
and transcript writers work. Settings/CLAUDE.md created during a launch publish
on exit; providers that replace a settings symlink are reconciled only if the
shared source has not changed concurrently. Managed root symlinks (files or
directories) are copied into a private view and never merged back. Migration and
reconciliation skip destination symlinks at every path component. Managed global
Claude config is read but never modified or replaced.

Claude's [official settings docs](https://code.claude.com/docs/en/settings)
identify account details, MCP config and project trust in ~/.claude.json; the
[storage documentation](https://code.claude.com/docs/en/claude-directory) locates
projects, instructions and history. Inspection of Anthropic's published npm
package @anthropic-ai/claude-code 2.1.81 (source, not any user's files) confirms
that oauthAccount, primaryApiKey and customApiKeyResponses participate in login;
userID/anonymousId identify the installation, and subscription/extra-usage and
feature-gate caches depend on the login. These fields stay private, including
userID as requested; hasCompletedOnboarding is also private to avoid repeated
login setup. Account/auth/oauth/organization/subscription-prefixed future keys
stay private conservatively. All remaining keys, notably projects (trust,
allowed tools, project MCP enablement), mcpServers, preferences and UI state,
are shared. Account-key classification is an explicit compatibility boundary,
not a claim of a documented exhaustive provider schema.

At launch, account keys are removed from the shared config and overlaid from the
selected profile. At exit and before a switch, account-bound config edits use a three-way merge
against that view's baseline; auth is re-read from canonical storage, never saved
from the access-only runtime. Non-account changes use a recursive three-way merge against the
launch baseline under the store lock: unchanged keys do not write back, nested
project changes compose, and concurrent leaf changes win. The real home's
account keys never change. Native clients do not honor aswap's store lock, so a
native write racing the final atomic config replacement remains a provider-level
limitation; ordinary concurrent aswap runs merge without lost unrelated keys.

Migration streams only new files into shared state via no-clobber atomic publish.
Existing transcripts, indexes and symlinks are untouched. Originals and collisions
move to private migration-backups, including a full pre-split global config.
Profiles used by legacy clients and other busy labels are skipped. Concurrent
managed launches of the selected account serialize its migration before launch.
Legacy auto directories with unknown owners are
migrated only when no other provider sessions use the profiles. Legacy symlinks are
left in place rather than followed. No migration runs against real stores during
development: all tests create synthetic homes and transcripts outside Git.

## Exact session identity and cwd

[Claude's CLI reference](https://code.claude.com/docs/en/cli-reference) documents
--resume/-r, --continue/-c, --session-id and --fork-session. A new auto Claude run
preallocates a UUID through --session-id; explicit resumes retain their UUID.
Claude's published CLI registers sessions/<pid>.json with pid/sessionId/cwd.
The tracker also inspects /proc descriptors in the child's own process tree,
recognizing Claude <UUID>.jsonl and Codex rollout-...-<UUID>.jsonl filenames.
Only metadata and that bounded PID registry are read for identity, never
transcript contents (limit detection, below, parses appended entries' flags).
If a picker/interactive switch or concurrent writer makes the identity ambiguous,
restart is refused; --continue/--last are never used as a fallback. Tracker
metadata observations are conservative; provider versions that move recording
outside the child process tree may require an explicit session UUID.

Commands inherit the OS working directory; no current_dir/chdir operation is
applied. Synthetic process tests invoke aswap from a separate project directory,
verify os.getcwd() inside both providers and through a forced switch, and assert
that the same transcript is visible after account changes.

## Usage errors, resets and refresh

Caches persist safe failure kind, HTTP status, Retry-After seconds, last attempt
and next poll. Diagnostic serialization uses a fixed class allowlist; arbitrary
cache strings, RPC errors, HTTP bodies and child stderr are never printed. Codex
RPC structured status fields or explicit HTTP status markers become numeric status
classes; otherwise start failure, timeout, unsupported method or RPC-unavailable
are explicit, with no invented HTTP status. A normal failure waits 60, 120, 240,
480 then at most 900 seconds. A longer Retry-After (seconds or HTTP date) wins.
Legacy unexplained multi-hour backoff is capped from its last recorded attempt.

A window with reset <= now whose reset has not yet been followed by a network
attempt bypasses TTL/backoff once. The attempt timestamp is recorded even on
failure, preventing a permanent passed reset from causing a poll storm.
`usage --refresh` explicitly bypasses that gate; missing provider means all
profiles. Stale data remains last-known utilization, dimmed and tagged stale,
never a question-mark bar or assumed empty quota. A provider token rotation
invalidates authentication backoff, while a quota endpoint Retry-After survives.

Profiles of one Claude login (same account and organization) share one
quota and one usage rate limit. An alias adopts a sibling's newer usage-endpoint
429 (Retry-After and next poll) into its own row until that lapses, and a
forced read reuses a sibling's poll from the last 30 seconds; neither replaces
an alias's own auth failure (401/403, refresh-*, invalid grant). Codex identity
is the workspace, which several members share, so Codex aliases share only an
unforced fresh reading. A Claude alias in its own 429 backoff still adopts a
sibling's newer success, without a request.

Ordinary usage polling defaults to 900 s; `[polling] interval_seconds` in
config.toml (60–86400 s) sets the monitor cadence and successful cache
deadline. The cached `fresh_until` records the successful reading's freshness
deadline; older caches retain their original 600 s freshness allowance.
Usage 429s wait at least the configured interval and never shorten Retry-After.
Explicit refreshes, passed resets and session-limit confirmation retain their
existing behavior. Settings are loaded when a store opens.

Claude cadence: a login (all its profiles in one store) is asked at most once
per CLAUDE_USAGE_FLOOR (300 s), forced reads and passed resets
included, and never during its usage 429's Retry-After. Every attempt counts,
a network error too, so a failed read also holds `usage --refresh` for the
floor. The Retry-After is kept apart from the row's error (`usage_retry_until`),
so a sticky auth failure or a failed renewal shown since never opens it. An
auth-failure row, and a login that has just changed, are not held by the
floor (a 401 earns no 429; the new login is read at once). The per-login usage
lock (an flock keyed by login identity in the store root) serializes
fetches across processes of one store; separate stores, and separate OS
users, do not share it: each polls on its own. One refresh owner with
followers (aswap sync) is how such a login is polled once.

A profile's auth failure records a short SHA-256 prefix of the login it was
answered for (`auth_digest`, never sent to followers). A later usage 429 keeps
the auth failure (taking only its Retry-After); a login whose tokens hash
differently clears it on the next read or on credentials_changed.

Selection under a forced switch: known accounts under the threshold first; then,
only if none, an account whose usage check is rate-limited (usage-endpoint 429,
never auth or token-endpoint errors, never a provider limit mark) whose last
reading is from the weekly window still running and under the threshold,
lowest first; then known accounts under 100%. For an agy row whose renewal failed,
`retry_after_seconds` is the renewal cooldown left (seconds until it may try
again), not a server's Retry-After.

The refresh-owner role must be explicit; defaults never let three newly upgraded
monitors all begin rotating copied refresh tokens. Claude's published official
npm client @anthropic-ai/claude-code 2.1.81 defines JSON POST
https://platform.claude.com/v1/oauth/token with grant_type=refresh_token, public
client_id=9d1c250a-e61b-44d9-88ed-5944d1962f5e, the saved refresh token and saved
scope list (official default scopes when absent). It computes expiresAt in epoch
milliseconds from expires_in and retains the old refresh token only if omitted
from the response. aswap preserves unrelated credential fields and saved tier
hints. No custom endpoint/client-id environment override is accepted for refresh.
The endpoint is a provider interface, not a promised stable public API.

OpenAI's [native auth manager](https://github.com/openai/codex/blob/main/codex-rs/login/src/auth/manager.rs)
and [OAuth client](https://github.com/openai/codex/blob/main/codex-rs/login/src/oauth/client.rs)
use JSON POST https://auth.openai.com/oauth/token with public client ID
app_EMoamEEZ73f0CkXaXp7hrann. Rotated access/refresh/id tokens update the private
auth record and last_refresh, preserving omitted rotation fields and account ID.
JWT exp is an expiry hint, not proof of token validity. Failed/rejected or
malformed responses do not overwrite credentials; invalid_grant requires re-login
on the owner. There is no expiry-timestamp contest between machines.

Refresh happens under a short identity lock and the store lock, with a fresh
credential read after locking. Successful rotations propagate to duplicate auth
records while preserving unrelated extensions, including when those aliases are
in use. Live views cannot restore stale tokens: all runtimes use access-only
credentials and periodically re-read canonical auth. Refresh failures share an
identity cooldown (exponential up to 15m, honoring longer Retry-After); explicit
forced refresh can bypass it. Unforced refresh starts 15 minutes before expiry
(refresh::MARGIN, formerly 5), so the cooldown has room to retry before the
token lapses; a token that lives under 30 minutes waits half its lifetime
between unforced rotations instead of rotating on every check. No grace period
is assumed: the refresh_token grant is the only one the published clients use,
and on Nov 14 the old access token failed within two seconds of a rotation.
Moving the refresh earlier does not shrink that window; the hand-out does.
Usage-only app-servers also receive access-only auth snapshots. No real credential or transcript files were used in tests.

Claude also keeps MCP server OAuth (`mcpOAuth`: dynamic client registrations,
access and refresh tokens) in .credentials.json. That state belongs to the user,
not to an account, and aswap never refreshes it, so it is not account auth.
One store-wide record (mcp/claude.json, seeded once from earlier profile copies)
feeds every launch view and survives account switches. Each sync three-way
merges the view's native mcpOAuth edits against what that view last received,
so a registration written before the browser callback, a completed login, a
rotation or a removal reaches every other view instead of being overwritten
from the profile. Views keep MCP refresh tokens, matching many native sessions
sharing one Claude home; concurrent rotations of one server resolve leaf-wise,
first writer wins. A view's auth file is rewritten only when its content
changes, and not when a native write landed after the sync read it; that edit
merges on the next pass. The record is never exported by owner sync.

## Multi-machine design: one authority, access-only followers

The simplest robust implementation is an explicit single refresh/usage owner,
not bidirectional newest-file or newest-expiry wins. That heuristic cannot prove
that a rotating refresh token is still valid. `sync --owner` enables local
background refresh; `sync SSH_ALIAS` configures a follower and pulls the owner's
profiles and persisted usage cache. The owner is reached through SSH batch mode,
no PTY, normal known-host checks, a fixed remote command and bounded private
stdin/stdout protocol. No credential is placed in argv, stderr or normal CLI JSON.
The hidden server refuses terminals and non-SSH invocations. Auth transfer is
necessarily credential-bearing inside the encrypted SSH pipe; it is never human
output, a log, or a public-repository artifact.

The owner exports no OAuth refresh token, including nested credential extensions.
Peers cannot invalidate its refresh chain. Local canonical auth is access-only;
launch views adapt to native token reload behavior: Claude gets a public
non-credential refresh sentinel plus a delayed local refresh deadline. Its
published 401 recovery first requires a nonempty refresh field, re-reads the auth
file, and retries when the access token has changed. The sentinel enables that
reload path but can never authorize a real rotation; proactive sentinel refresh
is suppressed. Codex launch views use the external chatgptAuthTokens mode and an
empty refresh token. The owner revokes the old access token as soon as it
rotates, so the handoff must be fast: the owner streams a packet to each
follower's single watcher (`sync --serve --watch`, request protocol 2,
newline-separated protocol-1 packets, same 4 MiB limit) within a tick of a profile
auth stamp change and every 20s as a heartbeat; the watcher installs each one
under the store lock, rewriting only files whose contents changed so
heartbeats leave auth stamps alone. The stream keeps its own schedule
(watch_next/watch_failures; one connect per 30s, exponential backoff, 10
minutes for an owner that sends no first packet within 30s, as an older
release does) and never touches the pull's last_attempt/failures, so the 30s
pull fallback keeps its cadence however the stream fares. Every follower run
and the monitor run a fallback poller beside the stream: it polls 30s after
the last delivery (a stream packet or a poll), 30s and then 60s after a
failure, and 60s after a claimed exchange that never finished. That cap holds
whatever failure count older releases write into the shared coordination
file, and timestamps in the future (a clock step) are ignored. A connected
but silent stream stops counting as delivery after its heartbeat goes
missing, so the poller takes over within 30s without waiting for the 60s idle
timeout. A packet older than the installed one is skipped as an overlap only
within 300s; a larger gap is the owner's clock stepping back and installs.
Each claim, connect, delivery (installed, unchanged or stale), failure (fixed
error code only) and stream end is appended as one JSON line, with the
schedule fields and the pid, to the private sync.log (0600, rotated to
sync.log.1 at 1 MiB); `status --json` shows the last ten under sync.events.
Whoever writes a rotated token into a profile (the owner's refresh, a duplicate
alias, a follower installing a packet) hands it to every live run's view in the
same pass: each liveness record names its run's view, and each view is replaced
by temporary file and rename under the view's own lock (`run-*.lock` beside it,
holding the label of the account the view carries), with no fsync. The
hand-out takes no store lock of its own: every writer already holds it, so all
views are written within that one hold instead of each run taking the lock in
turn. A view that has switched to another account is skipped. Forty views take
tens of milliseconds, where copying on each run's tick took seconds, and the
provider never reads a partial file. Live views still stat their profile auth
every 250ms and copy a changed token, for runs from older releases. If the
owner is unreachable, a stale sentinel may yield an auth error rather than any
rotation; no peer silently becomes an owner. Provider token
reload behavior is version-sensitive and synthetic process tests cannot prove
arbitrary future provider versions; explicit resume is the recovery path.

A login error whose account token changed after the provider started is a
rotation race, not an expired account: the run resumes the exact conversation
on the same account (at most three times per run) and marks the account expired
only when a provider started with the current token fails too. A restarted
provider redraws the conversation it resumes, old errors included, so its login
errors are held with their read times; those read more than 50ms after its
transcript first changes (the resume prompt being recorded) count, earlier ones
are the redraw, and after 10 seconds without a change the held ones are dropped.
This assumes `claude --resume` appends to the same transcript and redraws
before writing to it; not yet checked against a real Claude. Follow-ups:
a Codex `resume` that writes a new rollout file under the same id leaves the
tracker on the old file, so held errors wait the full 10 seconds; and
model-unsupported lines are not held.

A Claude usage limit normally arrives as a live transcript API error with
`isApiErrorMessage: true` and `error: "rate_limit"`. A structured
`prompt_too_long` error also counts when it reports the automatic compaction
failure caused by the weekly limit. A resume or resize can redraw these
errors without writing them again. Before a launch, the run notes the known transcript's length
and reads only lines appended after it (a transcript first found later is read
from its last MiB, keeping entries timestamped after launch). The tracker's
current transcript is followed when the conversation changes (a /clear), and
the conversation's subagent transcripts written since launch
(`<id>/subagents/`, and workflow agents in `subagents/workflows/wf_*/`) are
read too, since a subagent may record a limit before
the main thread does. Transcript content is neither retained nor logged. While no transcript is
known, a limit notice on screen counts if shown 10 seconds or more after
launch, when a redraw is over. The 2026-11-14 incident: a resumed conversation
that had ended on a weekly limit redrew the notice, and the run rejected and
marked its healthy account and moved to one at 91%. The choice menu can
confirm a block immediately when the current account has a fresh, unreset
window at 100%. The compaction line alone requires fresh weekly exhaustion
and the end of the startup redraw interval. Input or transcript changes
discard pending screen evidence while waiting for fresh quota.

When a Codex limit coincides with a change to the canonical access token,
the supervisor can resume the exact session on the same account if fresh
quota shows headroom. This uses the existing auth and hourly restart caps.
Set `ASWAP_TRACE_SELECTION=1` to log candidate windows, quota age,
eligibility reasons and whether the current credentials changed since launch.

Every owner request shares its existing store-locked per-profile TTL/backoff, so
three monitors do not triple quota API traffic. Peers serialize SSH pulls and
schedule them using receipt time on their own clock, not remote wall-clock order.
Clock skew is never evidence that one credential is valid. Quota resets and JWT
expiry still require normally synchronized system clocks. Unmatched local
profiles keep their private files, get an owner-profile-missing quota state and
cannot become eligible through stale cached headroom. Known label/identity
collisions are refused. Sync excludes histories, shared settings and local auto
policy. Profile administration/login is owner-side and coordinated while affected
profiles are idle; local account data is never deleted by sync.

Recommended deployment: stop all monitors and existing runs for ownership bootstrap;
choose the always-on server as owner;
re-login there if prior independent rotations invalidated its tokens; assign
owner/follower roles; pull from laptop and desktop; then start their monitors.
Use aswap launch views on peers rather than independent native refresh-capable
copies. The SSH command must find the same aswap binary/store environment as the
owner service. OAuth rotation by software outside this protocol, provider
revocation, a crash after remote rotation but before local persistence, and a
network partition cannot be solved by timestamp merging: report the safe failure
and reauthenticate on the owner. Never push an unverified copied refresh token
back from a follower. Entering or leaving follower mode requires idle profile
leases, preventing a running process from retaining an old refresh-capable view.

Home Manager refreshOwner is nullable (null preserves CLI role, true owner,
false with no syncHost disables background refresh); syncHost is an SSH alias.
Service setup applies role before threshold/prompt/on. Tests cover cache reset
fetching, HTTP/error redaction, backoff/Retry-After, forced refresh, native OAuth
request/rotation semantics, lease exclusion and aliases, managed-file preservation,
owner cache reuse, access-only packets, SSH failures and clock skew.

## Codex quota durations and credit metadata

Codex primary/secondary are transport slots, not names for session/weekly quotas.
Normalize windowDurationMins=300 to session and 10080 to weekly; other durations
remain explicit minute windows, and absent duration is simply unknown quota.
A weekly-only response must not invent a missing session allowance. The selected
codex bucket supplies both utilization and resetsAt from the same window;
resetsAt is absolute Unix seconds, passed through unchanged, not a relative
countdown or milliseconds. Terminal output uses a relative days/hours countdown
so a weekday/time cannot obscure which week is meant. Synthetic fixtures give
the compatibility bucket a conflicting short reset to prove it cannot leak into
the selected weekly bucket.

The official [RateLimitWindow schema](https://github.com/openai/codex/blob/main/codex-rs/app-server-protocol/schema/typescript/v2/RateLimitWindow.ts)
provides duration and reset fields. The [credits schema](https://github.com/openai/codex/blob/main/codex-rs/app-server-protocol/schema/typescript/v2/CreditsSnapshot.ts)
exposes decimal balance and unlimited status, but no automatic reload setting;
retain reload as null in JSON rather than inferring it from balance or hasCredits.
Terminal credit balances round to integers with thousands separators; JSON keeps
the original decimal precision. Hide unknown reload settings and zero/unknown
available reset counts in terminal output.
The [reset credits summary](https://github.com/openai/codex/blob/main/codex-rs/app-server-protocol/schema/typescript/v2/RateLimitResetCreditsSummary.ts)
provides availableCount separately from balance. Only bounded decimal balance,
boolean flags, numeric reset count and bounded reset-credit rows (below) enter
normalized usage; account IDs and backend banners are discarded. Older caches remain
readable with missing optional metadata. Live diagnostics may inspect these
field names/types and coarse numeric magnitudes only, never log the RPC payload.

Selection defaults to `prefer = weekly-reset` (soonest account-wide weekly
reset first, then headroom) for both providers when state sets none; an
explicit `headroom` is kept. Past the soft threshold the last-resort fallback
still ranks by headroom.

## Codex usage-limit resets

Codex 0.167.1 calls these rate-limit reset credits ("Redeem reset" under
`/usage`). `account/rateLimits/read` lists them under
`rateLimitResetCredits.credits` (id, resetType, status, expiresAt, title,
description). aswap keeps at most 16 rows with an id of 1-128 safe characters,
known status/type values (others become `unknown`) and title/description
stripped of control characters and cut at 200 characters.

Redeeming is the TUI's own request, `account/rateLimitResetCredit/consume`
`{idempotencyKey, creditId}`, sent through the same bounded app-server
transport as usage reads, from a temporary home holding only the account's
access token. The outcome is `reset`, `alreadyRedeemed`, `nothingToReset` or
`noCredit`. One redemption resets the account's eligible windows, 5-hour and
weekly together, and spends one earned, expiring credit.

`src/reset.rs` separates the rule from I/O. `decide` is pure: off, non-Codex,
halted or cooling down means no decision; any Codex account (reserved ones
included) with unknown, stale or failed usage, or without a future weekly
reset, means none; any with weekly usage under 100% means none. Otherwise the
candidate is the unreserved account with a positive available count and an
available, unexpired `codexRateLimits` credit whose weekly window resets
farthest away; ties go to the soonest credit expiry, then the label. Any such
credit whose text mentions money refuses the whole decision.

`step` runs one decision against a `Port` (forced usage read, redeem, save,
key). Dry-run records the decision once per account and window, uses only the
shared cached readings and never redeems. `on` re-reads the chosen account, decides again on that
reading, persists the pending redemption with a fresh UUID key before the
request, counts the attempt before sending, and records the usage before and
after. Errors and unknown outcomes keep the key for a retry after 15 and 30
minutes; the third failure, `nothingToReset` and `noCredit` skip that account
until its weekly reset. A pending key is retried only after the same checks
as a fresh decision: a forced read of its account, every account still
exhausted, the account still present and unreserved, and its credit neither
expired nor mentioning money. If one account has room again the earlier
request may have worked. A pending that fails these checks, outlives its
weekly window, loses its account, or is dropped by `codex reset off` is
recorded (`unconfirmed` once sent, which starts the cooldown and skips the
account for that window; `abandoned` if never sent). Only `codex` settings
touch this log. Anything that may have spent a credit starts
a one-hour cooldown. Money wording in a credit or a response halts redemption
until `reset off`. Followers never redeem; a second process skips the tick
while another holds `codex-reset.lock`. The log (`codex-resets.json`) keeps 50
records; status output omits keys and credit ids.

## SSH sync failure classes and role drift

A sync transport failure carries a safe class: owner-not-configured,
version-mismatch, identity-conflict, label-conflict, invalid-label, timeout,
bad-response, SSH startup/wait failure, or remote-exit with its numeric status.
Client diagnostics capture at most 4096 bytes of the remote stderr's first line
and map exact, known application messages to fixed class names. Unknown text,
extra suffixes, invalid UTF-8, paths, identities and later lines are discarded;
this is an allowlist, not regex substitution of known token formats. Both legacy
and current owner errors are recognized without logging raw remote stderr.
Separate bounded pipe readers drain stderr/stdout to avoid deadlocks. A timeout
or failed exchange kills surviving SSH descendants holding the private pipes.

The server's present store role is authoritative; an earlier service startup
message does not prove that the role has remained unchanged. Check that SSH and
the service select the same binary, user and XDG_DATA_HOME. The protocol reports
owner-not-configured before fetching/exporting anything if that store is not an
owner. Never auto-promote it from a network request. `sync HOST` now refuses to
demote a configured owner: an intentional transition requires `sync --off` first,
with idle profile leases. This prevents accidental pulls from silently disabling
the authority. A changed role is repaired explicitly on the owner, then followers
retry; the client must not turn a failed response into successful installation.

Multiple labels with the same hashed account identity are valid aliases; an
explicit sync warns with only the duplicate count and retains every label. No
account ID, email, fingerprint, token or label is included in this warning.
Background pulls avoid repeating it. Duplicate provider/label entries in a packet
are instead label-conflict, and a local label bound to a different known account
is identity-conflict. Whole-packet preflight rejects either conflict before any
credentials are replaced. Synthetic tests exercise real client/server pipes,
role drift, legacy stderr, duplicate aliases, conflicts and untrusted diagnostics.

## Concurrent sessions and lifecycle

There is no admission limit per account. Each plain/auto run creates a unique
0600 JSON liveness record under live/<provider>/<label>/ under the store lock.
It contains only the supervisor/child PID and Linux process start ticks, a
boot ID and the path of the run's launch view. Rename/remove and ownership
changes scan these records under the same lock, refuse live users, and collect
dead parents/children, reused PIDs, zombies, previous-boot records and orphan temporary writes. Corrupt published records fail
closed. A supervised child gets a Linux parent-death kill signal, closing the
fork-to-record gap; child liveness is also recorded before supervision starts.
Auto keeps its original history-label record and its current account record,
updating both child PIDs after a switch. Switching or killing one session only
targets its child/process group. Existing processes and their views are untouched.

No lifetime flock serializes new runs. Flock inodes for store, identity and legacy
locks remain on disk to prevent inode races; the kernel releases actual locks on
exit/SIGKILL, so these files cannot become stale admission barriers. Old release
run locks are checked only by mutations and refresh to avoid competing with a
still-running refresh-capable legacy process during an upgrade. Restart old
aswap sessions during deployment to migrate them to access-only views.

Auto decisions re-read cached candidates under the store lock and register their
own lease/update policy atomically. Busy candidates remain eligible; quota is the
selection criterion, without a load tie-breaker. No network operation happens in
this decision section. Shared config changes merge per view, including private
account-config changes; refresh credentials only change in the canonical identity
critical section. A local active run can refresh its own non-follower store even
when background refresh is disabled, matching the old native CLI behavior.
Across machines, configure one refresh owner and access-only SSH followers; no
number of sessions on followers obtains a refresh token or becomes an owner.
Native clients outside aswap and independent refresh-capable copies on other
machines remain outside this coordination protocol.

Session liveness guards are local to each machine's store. Owner label
administration still requires coordinating affected sessions on other machines;
an SSH pull does not grant the owner authority to terminate remote processes.

## Storage backends

`src/storage/` separates where the store is *persisted* from the local
working copy. `StorageBackend` exposes records (`state`, `coordination`,
`switch_gate`, per-profile `usage` caches, per-profile `credential` files and
`mcp_auth` records), atomic multi-record `apply`, a bounded read-modify-write
`update`, named exclusive locks, and the refresh-owner record.

`FsBackend` (the default) is the original layout byte for byte: the same
0600 files, the same paths, the same `flock`s. `Store::open(root)` always uses
it, so tests and helpers on arbitrary roots can never reach a shared
database; only `StoreView` (every CLI command) honors `[storage]`.

`PostgresBackend` uses synchronous `postgres` 0.19 with a small per-process
pool. Every connection gets a statement timeout, every lock wait is bounded,
and connection failures read "cannot ..." so the store's retry treats them as
transient. aswap speaks no TLS to Postgres, so it accepts only a unix
socket, loopback, or a Tailscale address (100.64.0.0/10, fd7a:115c:a1e0::/48,
`*.ts.net`) and refuses anything else before connecting. The schema is
versioned (`aswap_schema`), migrated in one transaction under an advisory
lock, and a newer schema than the binary understands is refused.

Credentials are sealed with AES-256-GCM (ring): a fresh random 96-bit nonce
per write, the key's public id stored beside the ciphertext, and AAD binding
the blob to `namespace`, `provider:label` and file name, so a row moved to
another account, file or namespace fails to open. The 256-bit key comes from
`--key-file`, `ASWAP_STORAGE_KEY_FILE`, `ASWAP_STORAGE_KEY` or `[storage]
key_file`, in that order; a key file must be a regular file owned by the
user with only owner read/write bits (symlinks such as sops-nix's are
followed and the target checked). Any failure is fatal: there is no
plaintext fallback. Non-secret documents carry a SHA-256 that is checked on
every read.

The working copy stays on disk because provider CLIs read credential files
and runtime views link to them. `Store::lock` takes the file lock, then the
matching `pg_advisory_lock`, then (once per process) hydrates: the remote
state replaces `state.json`, and tracked files missing locally are restored
from the database. Local files that exist are never overwritten, since a
write that crashed before its commit is newer. Dropping the store guard
commits every tracked file whose SHA-256 changed, and removes records of
accounts no longer in the state, in one transaction, then releases the
advisory lock and the file lock. Every writer already holds the store lock,
so this covers all credential writers (refresh rotation, add, rename,
follower installs) without touching them. `Store::save` writes the state to
the backend first and then to disk; `Store::load` reads the backend and
refuses (rather than starting empty) when the backend has no state while the
local store does. Refresh locks take a second advisory lock keyed like the
refresh lock file. The switch gate becomes a row updated under a
transaction-scoped advisory lock with the same 250 ms bound.

Single refresh owner: `aswap_refresh_owner` has one row per namespace. The
first host to claim it (`sync --owner`, `storage migrate` on an owner, or the
first refresh) records its name (`[storage] host`, `ASWAP_STORAGE_HOST`, else
the hostname) under a transaction advisory lock; any other host gets an
owner-conflict error and `refresh_inner` reports `refresh-owner-required`
before reading a token. `sync HOST` (becoming a follower) is refused on a
Postgres-backed store, `storage migrate` is refused on a follower, and the
Home Manager module asserts that `storage.backend = "postgres"` implies
`refreshOwner = true`. Handing ownership to another host is an explicit
operator action (`DELETE FROM aswap_refresh_owner`), never automatic.

`storage migrate` copies from the file layout under the file lock, refuses
differing destination records unless `--force`, writes everything in one
transaction, re-reads every record through the destination's decryption and
compares SHA-256, and never touches the source. `storage verify` compares
both copies record by record and also reports records only in Postgres and
rows that fail to decrypt. Reports show record names and digests of
non-secret records only.

Not covered: a store persisted in Postgres is still one machine's working
copy. Pointing two machines' stores at one namespace is refused for refresh
but would make their state race; followers use SSH sync as before.

