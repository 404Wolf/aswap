# aswap

aswap keeps several Claude Code and Codex CLI logins on one Linux machine and
picks which one each session uses. It can switch a running session to another
account when the current one hits its usage limit, resuming the same
conversation. It also shows quota per account in the terminal and in Waybar.

## Where the source lives

The source lives on Wolf's private Gitea, as `instant-fill/aswap`. Push only
there. `github.com/404Wolf/aswap` is a read-only mirror: Gitea pushes to it
automatically on every commit, so don't push to GitHub directly.

## Setup

### Home Manager

Add the flake as an input and import its module:

```nix
{
  inputs.aswap.url = "git+https://github.com/404Wolf/aswap";

  # In your Home Manager configuration:
  imports = [ inputs.aswap.homeManagerModules.default ];
  programs.aswap = {
    enable = true;
    autoswitch.claude = { enable = true; threshold = 90; };
    autoswitch.codex.enable = true;
    waybar.enable = true;           # adds custom/aswap under mainBar
  };
}
```

### Nix, without Home Manager

```sh
nix profile add git+https://github.com/404Wolf/aswap
# or, from a checkout:
nix build        # result/bin/aswap
```

The official `claude` and/or `codex` CLI must be on `PATH`. aswap does not
install them.

### Log in and add accounts

Log in with the provider's own CLI, then save that login under a label. Repeat
for each account:

```sh
claude auth login        # or: codex login
aswap add claude work
aswap add codex personal
aswap list               # saved accounts
aswap status             # accounts with quota
```

### Sign a saved account in again

When a saved login stops working (signed out, revoked, expired), sign that
profile in again with:

```sh
aswap reauth claude work        # or: aswap reauth codex personal
```

It runs the provider's own login (`claude auth login`, `codex login`) in a
fresh private directory and saves the new login to that profile only. The
label, its settings and its history stay, its usage errors clear, and running
sessions on it pick the new login up. The replaced login is backed up first,
in `live-backups/`. The new login must be the same account; aswap shows both
accounts as short hashes and refuses another unless `--allow-different`.
agy accounts sign in again inside `aswap run agy`.

A `claude auth login` or `codex login` done inside an `aswap run` is saved
the same way, when it is the same account as the run's profile, once it has
stayed unchanged for about ten seconds. If the run ends first, it is backed up
and aswap prints how to restore it. A login of
another account is not saved: aswap backs it up and prints where. Codex can
keep a login only in its file store for this; a login it puts in the keyring
can't be saved, and aswap says so.

### Switch and run

```sh
aswap switch claude work                # account for future runs
aswap run claude                        # run with the selected account
aswap run claude --account work         # or name one
aswap run claude --auto -- --resume     # switch accounts at the usage limit
aswap auto claude threshold 90          # when --auto switches
```

Arguments after `--` go to the provider unchanged.

`aswap switch <provider> <label> --activate-live` also puts that login in the
provider's own default files. The outgoing live login is backed up first, in
`live-backups/<provider>/` under aswap's data directory (the newest 20 are
kept). When it is the same account as a profile and the provider's CLI has
rotated it, it is saved to that profile. Otherwise aswap prints where the
backup is. `aswap restore <provider> <label> --from <backup>` installs it as
that account's login (same account only; use `aswap add` for another). It
refuses when the account's login changed since the backup or a rotation is
pending, unless `--force`; what it replaces is backed up first.

When a shared limit or reset hits many `--auto` sessions at once, they switch
one at a time: across all providers and sessions using the same aswap data
directory, at most one switch starts every `switch_interval_seconds` (default
4), first come first served. A delayed session prints its place in line. Set it with
`aswap auto switch-interval 4` (0 turns it off), or the Home Manager option
`programs.aswap.switchIntervalSeconds`. `aswap list` and `aswap status` show
it. First launches are not delayed.

Use `aswap auto claude reserve work` to keep that account out of automatic
selection. A run started with `aswap run claude --account work --auto` can
use it and fall back to other accounts when it runs out of quota. Reservations
appear in `aswap list` and `aswap status`. Use `aswap auto claude unreserve work`
to return it to the automatic pool.

### Use the quota that expires first

By default (`weekly-reset`), when several accounts have room, aswap uses the
one whose weekly window resets soonest, so quota that would expire unused goes
first. New launches and the monitor also move to such an account. This is the
default for Claude and Codex whenever the state sets no preference; a
preference you set explicitly is kept. To rank by the most headroom instead:

```sh
aswap auto codex prefer headroom        # or: aswap auto claude prefer headroom
```

The 5-hour session window does not affect this ranking: it renews every 5
hours whatever you do.
Past the switch threshold, aswap's last-resort fallback ranks by the most
headroom instead, to keep the session running as long as possible.

## Antigravity CLI (agy) accounts

aswap pools personal Google sign-ins of Google's Antigravity CLI (`agy`).
After signing in, use `aswap add agy <label>` and
`aswap run agy --account <label>`.

### Reuse an isolated store alongside older Claude and Codex supervisors

Set the absolute paths in `$XDG_CONFIG_HOME/aswap/config.toml` (normally
`~/.config/aswap/config.toml`). Point `root` at the existing Agy account
store itself and `private_root` at the existing private state directory.
Pin the native Agy executable with `program` only when a PATH wrapper
doesn't hand aswap its real binary through `ASWAP_AGY_BIN`.

```toml
[stores.agy]
root = "/home/alice/.local/share/aswap-agy/aswap"
private_root = "/home/alice/.local/state/agy-private"
program = "/opt/antigravity/bin/agy"
```

`private_root` defaults to `~/.local/state/agy-private`.
`ASWAP_AGY_HOME` and `ASWAP_AGY_PRIVATE_ROOT` override the two paths.
Use the same configuration for interactive launches, Herdr revival, and
noninteractive services that need Agy. Only the accounts live in the
separate store. agy runs in your own home and environment, with the
conversations, config, plugins and skills of your `~/.gemini`, as plain
`agy` does. `aswap add agy` captures the login from `~/.gemini`. Earlier
versions kept conversations in `home/.gemini` under `private_root`. The first
`aswap run agy -- --conversation <id>` for one of those copies it into
`~/.gemini` and leaves the original in place. A conversation still open in
an agy that uses the old location is refused.

Before starting a candidate binary on a shared Claude/Codex root, use that
binary with the separate Agy configuration and run `aswap list claude --json`.
It checks for pending rotations and validates the legacy state before
persisting the `legacy-compatibility` marker in the account root. If a
candidate refresh is in progress, admission refuses until it finishes.
Stop any preview builds that predate the admission lock before marking the
root. Keep the marker for as long as older supervisors share that root. Every current
invocation on that root honors the fence, including invocations with
missing or different configuration. Agy commands require a separate
configured store on a fenced root. The new binary disables direct
Claude/Codex credential refresh, live activation, and credential restore
there. Existing legacy supervisors can continue using their original
Claude/Codex state. Stores without the marker or a separate Agy
configuration keep the standalone behavior.

- **Only personal sign-ins.** An API key, application-default credentials
  or a Cloud project login is refused: those are billed. A launch also
  refuses settings with `useG1Credits` on (paid credits once quota runs
  out).
- **Stale logins are renewed with agy's own refresh flow.** agy renews a
  login only while it runs, so an account no session ran for an hour
  holds an expired access token (shown as "stale"). aswap never calls
  Google itself. When a usage check of such an account is due (`aswap
  status`, `aswap usage agy --refresh`, Waybar, or a running `--auto`
  session choosing where to move), aswap runs `agy models` in a private
  sandbox under the store with the whole login. That is one refresh-token
  request and no model prompt. aswap keeps the renewed login only if it is
  newer than the saved one. Limits: one renewal at a time per store, at
  most one attempt per account every 10 minutes (doubling after each failure
  in a row, up to 4 hours), never for an account a
  session is running, at most one per recovery pass of a running session
  (live and exit recovery may each renew one), and at most one per Waybar
  refresh. An explicit `aswap status` may renew several, one at a time.
  A launch never renews: it chooses from the readings already
  cached. A login Google refused (`invalid_grant`), or one with no refresh
  token, shows as revoked or expired: sign in again inside
  `aswap run agy --account <label>` with the same Google account, which
  saves the new login to that profile (never remove/add it); any other
  failure shows as "renewal failed" and is retried.
- **Idle logins on a machine nobody watches (opt-in).** Nothing above runs
  by itself on a headless server, so its idle agy logins stay stale until
  someone runs `status`. `aswap auto agy renew-idle` renews every agy login
  that expires within 20 minutes and that no session runs, one at a time
  under the same limits, then reads its usage. Home Manager runs it every
  15 minutes with `programs.aswap.agyRenewIdle.enable = true` (off by
  default). A login received from a refresh owner is renewed only by that
  owner, never here; a machine's own agy logins renew wherever they are,
  on a sync follower too.
- **Isolated per account: the login only.** Each run gets its own
  `--gemini_dir` and no D-Bus session bus, so the login is that
  directory's file, never the shared keyring.
- **What's shared.** Conversations (`brain/`, `conversations/`,
  `presence/`, `cache/`, `history.jsonl`) and `config/` (plugins, hooks,
  MCP servers, skills) are linked from `~/.gemini`.
- **Tools agy runs** see your own `HOME`, XDG directories and runtime
  directory (gh, git, `hc`, ...), and agy's plugin secrets in
  `$XDG_CONFIG_HOME/antigravity` are shared by all accounts, as with plain
  agy. They don't see a D-Bus session bus, so a tool that keeps its secrets
  in the Secret Service (libsecret) can't reach them from inside agy. That
  is the price of agy's login staying a per-account file.
- **Refused options.** `--gemini_dir` and `--app_data_dir` would leave the
  view. Saved and session settings must leave credits off and use the
  personal sign-in. Pass `--settings` as inline JSON or a regular JSON
  file, which aswap checks and copies privately for the run.
  Flags a wrapper on PATH adds are not seen by aswap.
- **Refreshing.** agy refreshes its own login; aswap never contacts
  Google's token endpoint. A view's newer login is written back to its
  profile, and the view's copy is removed when the run ends.
  `aswap add agy` reads the login from the configured provider home.
- **Quota and resuming.** Under `aswap run agy --auto`, agy's own quota
  notice ("⚠ Individual quota reached ..." in Antigravity CLI 1.5) moves the
  session to another account, which resumes the same conversation with
  `--conversation <id>`. Agy reports quota by model family, and those
  readings can't confirm that the session's model ran out, so the notice
  decides. A redraw doesn't count: agy redraws the conversation it resumes,
  including the error that ended it, with the same "Error ID". A notice in
  the first 15 seconds after a launch counts only if agy then exits with a
  failure or does no work. aswap prefers an account with known room. An
  account that no session ran for an hour has an aged-out access token, so
  its quota is unknown until it runs. When no account has known room, the
  session may move to such an account unless it was last seen out. If it is
  out too, its notice rejects it for the run. A new `--auto` launch reads no
  quota: from cached readings (judged by the session model's family: its
  `--model`, else the model the conversation it resumes last ran; with
  neither, by every bucket, but a default with room left in one family
  moves only to an account with known room) it
  moves off a default over the threshold or known to be out, and otherwise
  starts on the default. A default is known to be out when its last reading
  showed a bucket spent until a reset still ahead, even after that reading
  aged or its access token did, while its own session's limit notice is
  still awaiting a fresh read, or when its login can't be renewed. Then,
  with no account of known room left, the launch may start on an account
  whose quota is unknown, as above.
- **One-shot calls from scripts.** `aswap run agy --auto -- -p ...` whose
  input or output isn't a terminal runs agy without a PTY: its stdout and
  stderr reach yours byte for byte (nothing echoed, no `\r\n`, no terminal
  queries, the streams kept apart). Piped input reaches agy as it arrives,
  and up to 16 MiB of it is kept. If the call hits its limit before writing
  any answer, aswap runs the same call, with the same input, on the next
  account; once an answer has begun, or when the input never ended or was
  larger than that, the call ends as agy ended it, so a caller never gets
  two answers. A re-run starts the call over: anything agy already did
  before the limit without printing (a tool that edited a file, say) is
  done again. Stopping the call (TERM, or Ctrl-C) stops agy and its
  children: TERM first, then, after 2 seconds, KILL. A one-shot call in a
  terminal, and every interactive session, keep the PTY.
- **Usage.** Antigravity CLI 1.1.11 and later versions in the 1.x series
  report model quota buckets through their headless `/usage` command,
  without starting a model turn. aswap uses the profile's current access
  token in a temporary directory with AI credits off. If that token has
  expired, quota is unavailable and any previously measured windows are
  last known. Run `aswap run agy --account <label>` to let agy renew the login, or
  sign in again and re-add the profile if the login can no longer refresh.
  Then use `aswap usage agy --account <label> --refresh` to check quota again.
- **Local profiles.** Agy credentials stay local. `aswap add agy` refuses
  when it detects another aswap build using the same store.

## Agy weekly-window keeper (opt-in)

An agy account's Gemini **weekly window starts only on its first request**
after the previous one ended, and then runs a fixed seven days. Until then
`/usage` shows no reset time (Antigravity reports the Unix epoch), and a
request made while a window runs doesn't move its reset. So an account nobody
used this week has no countdown at all.

The keeper starts it: once a day, on one machine, it sends one minimal agy
turn (the prompt `hi` to a Gemini Flash model; agy may retry it internally) to
each agy account whose `gemini-weekly` window isn't running, and to no other
account.

- **Off by default.** Nothing else in aswap sends model prompts: `status`,
  `list`, selection and the monitor only read quota with agy's zero-turn
  `/usage`.
- **One designated machine.** The keeper sends only where both the host name
  set with `keep-weekly-host` (as `/proc/sys/kernel/hostname` reports it) and
  that machine's `/etc/machine-id` match. `keep-weekly-host`, run on that
  host, records its machine id; `keep-weekly-machine-id` sets it explicitly. A
  second machine with the same host name never sends. Everywhere else the
  keeper reads and sends nothing. (Only a machine without `/etc/machine-id` can
  name itself with `ASWAP_MACHINE_ID`, and only with a valid 32-digit id.)
- **One check per account per day.** Aliases of one Google account count
  once. A check needs a new UTC day and at least 20 hours since the account's
  last check. It is recorded before the prompt goes out, so a failure, a
  timeout or a crash is not retried until then. One keeper runs at a time (a
  lock); prompts go one after another, 30 s apart.
- **Only when no window runs.** An account a session is running on, one held
  by a usage limit or backing off, or one whose stored reading already shows
  the window running, is left alone without a read. Otherwise the keeper reads
  `/usage` first and sends only if `gemini-weekly` has no reset ahead.
- **It gives up on an account a prompt didn't help.** If a prompt went
  through and a good read right after it shows no weekly reset, the account
  gets no more prompts (`no-window-after-send`) until
  `aswap auto agy keep-weekly off`. If that read fails, the result is
  `unverified` and the account is checked again on its next eligible day.
- **Settings are re-read before every read and every prompt.** Turning the
  keeper off, or changing its mode, host, machine or model, during a run
  stops it before the next read or prompt (`settings-changed`).
- **Live logins only.** An account no session ran for an hour has an
  aged-out access token. The keeper first renews it with aswap's prompt-free
  agy renewal (with that renewal's own locks and cooldown); if the login still
  isn't live, the keeper skips it (`access-stale`) rather than read or prompt
  with it.
- **Paid use is prevented by `useG1Credits=false`.** The prompt runs in a
  throwaway root, never a session's runtime: the account's access token only
  (no refresh token), `useG1Credits` off in its settings and in `--settings`,
  a scrubbed environment, a Gemini Flash model (anything else is refused),
  agy's `--print-timeout=60s` and a 90 s hard deadline that kills agy's whole
  process group. Money detection comes after the fact: output that mentions
  AI credits, or a failed run's output that mentions money, halts the keeper
  until `aswap auto agy keep-weekly off`.
- **A killed keeper can leave a temporary directory behind.** If aswap itself
  is killed mid-prompt (a systemd timeout, the OOM killer), the 0700 temporary
  directory holding the short-lived, access-only token stays in `$TMPDIR`
  until the system's tmp cleanup, as with the usage probe. No refresh token is
  ever copied.

```sh
aswap auto agy keep-weekly-host host-a   # on host-a: the one machine that may send
aswap auto agy keep-weekly dry-run       # check and log only
aswap auto agy keep-weekly-run           # run today's check now
aswap status agy                         # last result and next check per account
aswap auto agy keep-weekly on            # send for real
aswap auto agy keep-weekly off           # the default; clears a halt and give-ups
```

`aswap auto agy keep-weekly-model gemini-3.8-flash-low` picks the model (the
default). Each check is recorded in `agy-keeper.json` in the agy store: the
outcome and, for a prompt, the model, agy's exit status, the output's length
(never its text), and the weekly reset before and after. `aswap status --json`
shows it as `agy_weekly_keeper`.

With Home Manager, on the designated host only:

```nix
programs.aswap.agyKeepWeekly = {
  mode = "dry-run";        # then "on"; default "off" creates no unit
  host = "host-a";
  machineId = "0123456789abcdef0123456789abcdef";  # host-a's /etc/machine-id
};
```

This adds the `aswap-agy-keep-weekly` service and a daily timer
(`onCalendar`, default 06:00 UTC, plus up to an hour's random delay). Like
every agy command, the keeper opens the agy store that `[stores.agy]` in
`~/.config/aswap/config.toml` names (or `ASWAP_AGY_HOME`); it needs no
environment of its own.

## Codex usage-limit resets (opt-in)

Codex accounts can hold a few **usage-limit reset credits** (in Codex, `/usage`
→ Redeem reset). aswap can redeem one for you when every Codex account is out
of weekly usage, so supervised sessions don't sit blocked for days.

Read this before you enable it:

- **A redemption resets the account's eligible windows** (Codex's contract
  says "eligible", not which ones) and **spends one earned credit**. Credits
  are limited and expire; a spent credit can't be returned.
- **When.** aswap redeems only when every *usable* Codex account has no
  usable quota now: its weekly window used up and not yet reset. (A backend
  denial, `ordinaryUsageAllowed: false`, with weekly room left is a hold, not
  a spend, unless the session-window opt-in below is on.) Reserved and
  signed-out accounts are not usable, so they neither block a reset nor get
  one. Unknown usage on a usable account means no redemption; aswap reads it
  first. *(This reading of "exhausted" is a policy choice.)*
- **Weekly only, by default.** A used-up 5-hour window alone never spends a
  reset: every usable account must be out of weekly usage. To also redeem
  when accounts are only 5-hour-limited, opt in with
  `aswap auto codex reset-session-windows on` (Home Manager
  `programs.aswap.autoswitch.codex.resetSessionWindows = true`).
- **Which account.** The usable account whose quota would come back by itself
  the latest, i.e. the latest reset among its used-up windows. For accounts
  out of weekly usage that is the weekly reset, so 7 days outranks 3 days.
  Ties go to the soonest-expiring credit, then to the label.
- **Unknown is not "none".** If an account's credits aren't known (only a
  count, or no count) and it could be the right one, aswap waits rather than
  spend on another.
- **Once only.**
  - Each redemption gets an idempotency key, journaled (fsynced,
    append-only `codex-resets.journal`) before anything is sent.
  - Retries and a restart after a crash resend the same key, so Codex
    answers `alreadyRedeemed` instead of spending again.
  - At most one credit per decision, then an hour's cooldown.
  - Mode changes wait for a running decision, and the mode is rechecked
    right before sending.
- **Never forgotten.** A request that got no answer (three tries, a mode
  change, quota coming back) may have spent its credit. It is paused, with
  its key, never replaced by a new one. `aswap auto codex reset retry`
  settles it: if the account reads usable again, the request evidently
  worked and is recorded as redeemed, with nothing sent; if it is still out
  of usage and the pool still qualifies (the same checks as a new spend),
  the same key is resent; otherwise it stays paused. `aswap auto codex reset
  dismiss` drops it.
- **Resuming.** Once a reset is redeemed and a fresh read shows the account
  usable, aswap journals that (`recovered`) and waiting `run --auto` sessions
  check at once (not at their next scheduled check); a session held on that
  very account is released. A failed or still-full post-reset read is
  retried on a short backoff (the monitor wakes for it; a crash before it
  resumes it), never with a new spend, for about half an hour. Where Codex reports `ordinaryUsageAllowed`, only
  a grant counts as recovery.
- **Money.** It uses only credits Codex lists as available. If a credit's
  title or description, or Codex's answer, mentions payment, purchase,
  billing, upgrades, credits or extra usage, aswap refuses and stops
  redeeming until you run `aswap auto codex reset off`. The halt is
  journaled first, so it survives a crash.
- **Who.** On the refresh owner, the monitor (`aswap auto codex watch`, the
  `aswap-codex` service) redeems, and so does a `run --auto` supervisor
  while it waits with no account to go to, so a reset doesn't depend on the
  monitor running. Both make the same reset step, under one reset lock and
  journal, so together they spend at most one reset per decision. Sync
  followers never redeem. The guarantees hold within that one data
  directory; nothing coordinates across machines beyond the single refresh
  owner. With Home Manager, `autoReset` needs `autoswitch.codex.enable =
  true`.
- **Older aswap builds never redeem.** In `state.json` the mode is stored as
  `auto_reset_mode`; `auto_reset`, the field builds before the reset journal
  read, says `dry-run` when the mode is `on`, so an older monitor or
  supervisor only logs. From an older aswap, use `reset off`: it turns
  resets off for every build. Its `reset on` counts only as `dry-run` here.
  So `on` sticks only once every older aswap process on the refresh owner
  is replaced: an older unit that runs `reset off` as it starts (the Home
  Manager monitor does) turns it off again.
- **A reset that doesn't bring quota back is not repeated.** After a
  redemption, aswap re-reads the account until it shows usable quota, and
  makes no other redemption meanwhile. Until then the account is skipped
  until its weekly window ends; if the re-reads give up, it stays skipped.
  Two redemptions in a row that never restored quota halt resets until
  `reset off`.
- **Reads.** The reset step reads usage the ordinary way: the cached
  reading while it's fresh, honouring a failure's backoff and Codex's
  Retry-After. It reads again early only a reading taken before a
  redemption, one aswap marked limited, or, in the few seconds after a
  redemption, a reading older than the pause before the next re-read.
  The read that confirms a spend right before it is always fresh.

Try the dry run first. It logs `would reset codex:LABEL (weekly resets in …)`
to the monitor's output and to the reset log, and spends nothing:

```sh
aswap auto codex reset dry-run   # log what it would redeem
aswap list --json | jq .codex_usage_resets
aswap auto codex reset on        # redeem for real
aswap auto codex reset off       # the default; also clears a halt
aswap auto codex reset retry     # resend a paused request (same key)
aswap auto codex reset dismiss   # drop a paused request
```

With the Home Manager module, set
`programs.aswap.autoswitch.codex.autoReset = "dry-run";` (or `"on"`; default
`"off"`).

aswap redeems with the same `account/rateLimitResetCredit/consume` request the
Codex TUI sends through `codex app-server`, using the account's own login. It
records each attempt, with the account's usage before and after, in
`codex-resets.json` in the aswap data directory (the last 50 entries), and
every intent, attempt and outcome in the append-only `codex-resets.journal`,
which is the authority after a crash.

`aswap sessions --json` shows, for each running session, whether its account
is held by a usage limit (`limit_blocked`) and, when Codex or Claude said,
when it frees up (`blocked_until`, Unix seconds).

## Reading usage from another program

`aswap list --json` is the stable, cache-only interface: it makes no network
request and is safe to poll (the Herdr Usage view polls it every minute;
over hc: `hc exec --on <machine> aswap list --json`). Fields are only ever
added under `schema_version` 1. For each account:

- `usage.windows[]`: `name`, `used_percent` (0–100), `resets_at` and
  `duration_minutes`. Times are Unix seconds.
- `remaining_percent`: 100 minus the highest window, or null when the
  reading isn't usable.
- `usage_status`: `ok`, `backoff` (see `usage_error`) or `unknown`.
- `usage_reason`: why: `fresh`, `never-fetched`, `error`, `unverified-limit`,
  `stale` (older than 10 minutes), `reset-passed` or `no-windows`.
- `age_seconds`: seconds since the reading, by this machine's clock; null if
  never fetched.

`aswap usage --json` returns the same shape after a read that respects backoff.
The JSON never carries tokens, emails or paths; the plain-text output shows
identity hints, so don't parse it.

## Updating policy in running sessions (Linux and macOS)

Opt in **before** starting `aswap run` or `aswap auto PROVIDER watch`.
Set the same absolute installation path and data home for the owner and
the update command. For example, in each shell or service environment:

```sh
export ASWAP_UPDATE_BIN="$HOME/.local/bin/aswap"
"$ASWAP_UPDATE_BIN" hot-update --status
```

Launch the supervisor or monitor through that path. After installing a
compatible new build there, preview and apply the update:

```sh
"$ASWAP_UPDATE_BIN" hot-update --dry-run
"$ASWAP_UPDATE_BIN" hot-update --json
"$ASWAP_UPDATE_BIN" hot-update --status
```

**The original process stays on its original build.** A persistent child
from the new build makes future automatic account choices, including
weekly-reset ranking, threshold and cooldown decisions, quota fallback and
recovery ranking. It also schedules supervisor sync, retry and quota wakes
and the next monitor tick. A tick already in progress finishes first.
The owner enforces eligibility and timing bounds, applies changes and keeps
the PTY, provider child, conversation tracker, leases and sync threads.
Changes to those parts, provider polling, reset execution, authentication
or the worker protocol require a fresh launch. Older or unregistered
processes cannot be retrofitted.

Use a trusted installation. Prefer switching a symlink atomically between
immutable versioned executables, such as Nix store paths. Atomic replacement
of a regular file also works. Never modify a running binary in place.
The executable and its path must be owned by the current user or root and
protected from other writers. A private directory under a sticky system
temporary directory is supported. Root and processes running as your user
are trusted. Workers start with an empty environment and private standard
I/O. Their versioned protocol carries only numeric observations, flags and
policy enums. No terminal, credentials or account labels cross it.

The command targets all live registrations for the same pin under
`$XDG_DATA_HOME/aswap-hot-update-v1` (default `~/.local/share/aswap-hot-update-v1`).
Status and dry-run are read-only. Apply requests a specific executable
digest and waits up to five seconds for acknowledgments. It exits nonzero
for zero targets or any unconfirmed update. Each owner updates independently.
`embedded` means the original policy is running. `active` identifies the
worker PID and revision alongside the original owner. `failed` retains
the previous policy on a rejected update or reverts to embedded policy if
a worker dies or gives an invalid response. `pending` means acknowledgment
was missing at timeout, for example during a long tick. Check status and
retry after the owner is idle. Expired requests cannot activate a worker.
Linux requires support for `close_range` with `CLOSE_RANGE_CLOEXEC` to
isolate the worker. If descriptor isolation fails, the owner keeps its
existing policy.

## How it works

- Each account's login is stored privately under `~/.local/share/aswap/`
  (0700 directory, 0600 files). Nothing is stored in the repository.
- A run gets its own provider home with that account's credentials. Everything
  else (conversations, settings, MCP servers, skills) is symlinked to your
  normal `~/.claude` or `~/.codex`, so every account sees the same history.
- aswap reads each account's quota from the provider (Claude's OAuth usage
  endpoint, Codex's app-server) and caches it.
- With `--auto`, aswap runs the provider in a PTY. When it sees a usage limit
  or an expired login, it stops the provider and resumes the same session on
  the account with the most quota left.
- With several machines, one machine (`aswap sync --owner`) refreshes the
  OAuth tokens and pushes them to the others, so they never refresh the same
  token at once.

[DESIGN.md](DESIGN.md) has the details.

## Usage polling

Ordinary usage checks default to once every **15 minutes per account**. Every
provider is polled exclusively through its official CLI inside an isolated
per-account access-only sandbox (`claude --safe-mode -p /usage`,
`codex app-server`, `agy -p /usage`); direct provider HTTP usage API calls are
permanently banned. The monitor, Waybar and running sessions share the same
on-disk cache. Configure the interval in `$XDG_CONFIG_HOME/aswap/config.toml`
(usually `~/.config/aswap/config.toml`):

```toml
[polling]
interval_seconds = 900
```

The accepted range is 60–86400 seconds. Home Manager users can set
`programs.aswap.pollIntervalSeconds = 900;`. Restart monitors and start new
sessions to load a changed setting; existing processes retain their setting.
An already cached deadline remains in effect until the next successful read.

Usage-endpoint 429s wait at least this interval, or longer if backoff or
`Retry-After` requires it. A successful observation remains usable until its
next scheduled poll (with the existing ten-minute freshness allowance for
shorter intervals); an error or a passed quota reset still invalidates it.
Explicit `usage --refresh`, passed quota resets and session-limit confirmation
can request an earlier reading. Claude still enforces its five-minute minimum
between ordinary/forced usage requests and its usage-429 cooldown across aliases.
Credential renewal and session-limit detection keep their existing cadence.
`aswap list` only reads the cache and never polls providers.

## Runtime retention

Runtime retention is off by default. Enable it in
`$XDG_CONFIG_HOME/aswap/config.toml` (usually `~/.config/aswap/config.toml`):

```toml
[retention]
enabled = true
min_age = 172800          # seconds, two days
dry_run = true
io_pressure_limit = 30    # Linux /proc/pressure/io some avg10, in percent
# archive_dir = "/absolute/path/to/private/archive"
```

With the Home Manager module, set `programs.aswap.retention.enable = true`.
Its `minAge`, `dryRun`, `ioPressureLimit`, `archiveDir`, and `legacyHomes` options configure
the same settings. The default archive is `archive/` inside the aswap data
directory (`~/.local/share/aswap/` by default).

```sh
aswap gc --dry-run
aswap gc --apply
aswap gc --dry-run --json
```

The report goes to standard output with a verdict, reason, and byte counts
for each view, followed by totals. Preview estimates count logical file bytes
and exclude bytes to move or archive. Apply counts net logical bytes after
files moved to the shared home and newly written compressed archives. An apply
that stops early or leaves an operation incomplete exits with a nonzero status.
Actual filesystem space varies with compression, sparse files, and hard links.

GC processes one view at a time at idle I/O priority and nice 19. It stops if
I/O pressure exceeds the configured limit or the pressure reading is unavailable.
It keeps young views, views with a held lock, and views referenced by a live
aswap supervisor or a local process under the store's Unix user. The process
check uses open file descriptors, provider home variables, and working directories.
GC takes a fresh descriptor scan after hiding each view's original name.
If Linux denies a read, GC checks the process command line. It keeps the
view if the command line is unavailable, empty, or mentions the view, Claude,
Codex, aswap, or Node. The report counts unreadable non-provider processes it
skipped, once per PID. GC rechecks ambiguous descriptor snapshots against the
current process state. It also retries failed working-directory and environment
reads. When a process still makes liveness uncertain, the reason includes its PID
and a redacted command-line excerpt. Views containing mount points stay in place.

GC compares the size and SHA-256 of duplicate transcripts. Unique transcripts
move to the same relative path in the shared provider home. GC keeps unmarked
legacy views until you confirm the original home for that label. Supply the
same mapping in preview and apply, using repeatable `--legacy-home` flags or
the `[retention.legacy_homes]` TOML table. Only map a label whose original home
you have verified.

```sh
aswap gc --dry-run --legacy-home 'codex:old-label=/absolute/path/to/codex'
```

Codex rollouts remain under `sessions/YYYY/MM/DD/rollout-*.jsonl` or
`archived_sessions/` and can be opened with `codex resume <id>`. Claude
transcripts remain at `projects/<slug>/<id>.jsonl` and can be opened with
`claude --resume <id>` from the matching project. If both paths had different
data, GC leaves the shared file in place. Conflicting transcripts and any
view-local private files without a verified identical shared copy go into an
owner-only archive at `archive/<provider>/<label>/<run>/`. GC always snapshots
private SQLite databases, including committed WAL data, even when the main file
matches the shared copy. The snapshot checks I/O pressure between batches of
pages and times out after a sustained lack of progress. GC prunes
`logs_*.sqlite` groups as regenerable. GC unlinks all-symlink SQLite groups without opening
their targets. It also discards regenerable SQLite shared-memory files and
empty regular `*.lock` files. A linked or unrecognized sidecar that could
affect private SQLite state keeps the view. The report names the sidecar
relative to the view. With the main file missing, GC preserves the raw WAL or
journal under `orphan-sidecars/<sha256>/` in the view's archive. The checksum
manifest covers those payloads too. If a concurrent restore changes the
archive displaced during publication, GC keeps both generations and the view.
GC publishes the verified archive before retiring the source. If a later check
keeps the view, the archive remains available for retry and the report lists
its path. GC checks every sealed payload's identity and hash again before removal.
From the archive, run `sha256sum --check SHA256SUMS` to check the compressed
files before restoring the one you want.

When Codex's shared thread index points into a view, GC verifies the shared
rollout and updates the index before removing the view. An ambiguous index
reference keeps the view. Apply reports the verified SQLite backup path when
it first rewrites a shared index. Before deletion, GC renames the view and takes
a Codex index write transaction to check for references to both names. A native
Codex process holding an old path in memory can still republish it after that
transaction. Replacing the shared Codex home directory while GC is updating
the index can also race with opening that database. Apply restores an
interrupted retirement to its original path when it can do so safely. If I/O
pressure interrupts SQLite cleanup after the WAL has been removed, a retry can
keep the partial view because its remaining main file differs from the archived
snapshot. The verified archive retains the committed data. Reclaim counts
include newly written index backups.

## Development

```sh
nix develop                          # also installs the secret-scanning git hooks
scripts/isolated cargo test --locked
nix flake check
```

Tests use synthetic fixtures only. Never point them at real logins.

Using several accounts to avoid usage limits may break the providers' terms.
aswap is not affiliated with Anthropic or OpenAI.
