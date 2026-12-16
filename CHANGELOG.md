# Changelog

## Unreleased

- **Claude usage polling migrated off direct HTTP to the official `claude` CLI**
  (`claude --safe-mode -p /usage --output-format stream-json --verbose
  --no-session-persistence --strict-mcp-config --no-chrome` in an isolated
  per-account access-only sandbox). Direct provider HTTP usage API calls are
  permanently banned in `AGENTS.md`, `CLAUDE.md`, `DESIGN.md`, and enforced by
  `tests/no_direct_http_usage.rs`. Codex (`codex app-server`) and Agy
  (`agy -p /usage`) retain their CLI transports, with process-group cleanup
  (`setsid` + `PR_SET_PDEATHSIG`) on both Claude and Codex pollers.
- Usage polling defaults to 15 minutes and is configurable with
  `[polling] interval_seconds` in `config.toml`, or Home Manager's
  `programs.aswap.pollIntervalSeconds` (60–86400 seconds). Monitors and
  usage-cache writes use the setting; successful readings remain usable for
  that interval and usage 429s wait at least that long. Longer Retry-After
  deadlines, Claude's five-minute request floor, credential renewal and
  session-limit confirmation are preserved.

### Added
- **A separate Agy store no longer has to fence Claude/Codex refresh off** (`[stores.agy] legacy_fence = false`, or `ASWAP_AGY_LEGACY_FENCE=off`). Configuring a separate Agy store always fenced the shared Claude/Codex root for pre-Agy binaries, which disables native token refresh there and assumes an older supervisor refreshes instead. A host where every aswap is the native build (no older supervisor) then had no refresher at all: the launch copies' 24-hour expiry sentinel kept sessions going until the real access tokens expired, then every Claude session failed with 401 at once, every eight hours. With `legacy_fence = false` the root opens unfenced beside the Agy store: the refresh owner refreshes each login once (refresh and identity locks unchanged) and hands the new access token to every running session's view, live activation and restore work again, and Agy accounts stay in their own store. A `legacy-compatibility` marker left by earlier fenced runs is kept and ignored, so any process still running a fenced view stays fenced and never rotates beside the new one. Only declare it once no pre-Agy aswap uses the root. The default is unchanged. As on any standalone root, `switch --activate-live` and `restore` then put a full login (with its refresh token) in the provider's own home again, which makes a plain `claude` there a refresher too; leave them off where that matters. A value other than on/off (1/0, true/false) is refused, and so is `legacy_fence` in config.toml without a separate Agy store root; the environment variable without `ASWAP_AGY_HOME` (a child that dropped the routing) is ignored.
- **`aswap health [claude|codex]` says whether logins are being kept usable**, from local files only (no network, no refresh), and exits 1 when not: a login its provider refused (HTTP 401/403, a revoked refresh token, an expired Claude login), an access token already expired (on the refresh owner refresh has stalled; on a follower, sync has), token refresh failing twice in a row (or once with the token within 15 minutes of expiry), an owner profile without a refresh token, or a refresh owner whose root is fenced so nothing refreshes. Accounts are named by provider and label only, never a token; `--json` gives the same report for alerting.
- **A one-shot agy call from a script fails over cleanly** (`aswap run agy --auto -- -p ...` with piped input or output). It used to run in a PTY, which echoed piped input into the output, turned `\n` into `\r\n`, merged stderr into stdout and passed agy's own terminal query (`ESC[>c`) to the caller; and on a 429 the restart dropped the prompt and resumed the conversation interactively, so the call never failed over. Such a call now runs agy on plain pipes, in its own process group, copying stdout and stderr through unchanged and scanning both for agy's quota notices; piped input reaches agy as it arrives (an open, silent stdin never holds it back), and up to 16 MiB is kept. A limit hit before any answer runs the same call, with the same input, on the next account (repeating whatever agy did silently before the limit); once the answer has begun, or if the input didn't end or was larger, the call ends with agy's own failure. Stopping the call TERMs agy and its children, then KILLs what is left after 2 s. Interactive sessions, and one-shot calls in a terminal, keep the PTY.
- **An opt-in idle renewal pass for agy logins** (`aswap auto agy renew-idle`; Home Manager `programs.aswap.agyRenewIdle.enable`, every 15 minutes, off by default). On a machine with no Waybar and no one running `status`, an idle agy login went stale after an hour and its quota stayed unknown. The pass renews every agy login that expires within 20 minutes and that no session runs, with agy's prompt-free refresh, one at a time under the usual locks and the 10-minute per-account cooldown, then reads its usage. A renewal that keeps failing waits twice as long after each failure in a row (up to 4 hours), whoever asks. A login received from a refresh owner is never renewed by a usage check or the pass (only its owner renews it, so one login never renews on two hosts); nothing is received yet, since agy logins aren't shared. A follower's own agy logins keep renewing.

- **`aswap --version` names the source revision**: `aswap 0.2.2-preview.agy.12 (rev 1a2b3c4)`. Two different builds both printed `preview.agy.11`, which hid a regression. The nix package passes the flake's revision (`-dirty` for an uncommitted tree, `dirty` when nix has none); a cargo build in a git checkout uses git's, and anything else says `unknown`.

### Fixed
- **An agy `--auto` launch no longer starts on a default known to be out.** A launch kept its default whenever the default's reading couldn't be used: older than 10 minutes, or unreadable because its access token aged out, which is an idle machine's usual state. So a default whose last reading showed its weekly bucket spent, with the reset still ahead, was launched on and waited for agy's own notice to move. Such a default, and one whose login can't be renewed (revoked, or no refresh token), now counts as out: the launch moves to an account with known room, or, with none left, to the account of unknown quota with the lowest last-known use (never a revoked or spent one), as a running session already does. Still from cached readings only; a default with room left, or whose spent window has since reset, is kept.
- **An agy quota read that failed says why.** When agy's quota command itself failed (exited non-zero, timed out, couldn't start or set up its sandbox), `status` showed only "usage check failed (usage-unavailable)" over the old windows, and `status --json` had class `usage-unavailable`. Each failure now has its own class (`agy-usage-command-failed`, `agy-usage-timeout`, `agy-usage-start-failed`, `agy-usage-process-failed`, `agy-usage-output-failed`, `agy-usage-setup-failed`); the backoff is unchanged.
- **An expired or revoked agy login no longer asks for remove/add.** The hint said `aswap remove agy <label> && aswap add agy <label>`, which deletes the profile. It now asks to sign in again inside `aswap run agy --account <label>` with the same Google account; that login is saved to the profile.
- **An agy `--auto` launch takes its model family from the conversation it resumes, and never trades a partly spent default for an account of unknown quota.** With no `--model`, every bucket judged the default even when it resumed a conversation whose model is known; it now takes the family from that conversation (`--conversation <id>`). With the family still unknown, every bucket still judges it (a default spent in one family moves), but when the default has room left in the other family, it moves only to an account with known room, never to an untested one whose login may not even run (incident: Gemini room, third-party weekly spent).

## 0.2.2-preview.agy.12

Local integration of the reviewed branches on agy.11 (f804500): the agy weekly-window keeper, automatic Codex usage-limit resets, usage failures and re-login. Not a release.

### Added
- **An opt-in keeper for agy weekly windows** (`aswap auto agy keep-weekly off|dry-run|on`, default off; Home Manager `programs.aswap.agyKeepWeekly`). An agy account's Gemini weekly window starts only on its first request, so an idle account has no countdown. Once a day, on the one host set with `keep-weekly-host`, the keeper sends a single minimal Gemini Flash prompt to each account (aliases once) whose `gemini-weekly` window has no reset ahead, and to no other. At most one attempt per account per UTC day, recorded before sending and never retried that day; one keeper at a time; a throwaway root with the access token only and paid credits off; a stale login is first renewed with the prompt-free renewal, and skipped (never probed) if it is still stale. `aswap status` shows the last result and the next check. The designation names a host and its `/etc/machine-id`, so two machines with one host name never both send; checks are 20 hours or more apart; settings are re-read before every prompt; an account a successful prompt didn't give a window is given up on until `keep-weekly off`; a deadline kills agy's whole process group. Nothing else sends prompts.
- **`aswap reauth <provider> <label>` signs a saved account in again.** It runs the provider's own login (`claude auth login`, or `codex login` kept to its file store) in a fresh private directory and saves the new login to that profile only, atomically and private, keeping the label, its settings and history. The replaced login is backed up first. A login of a different account is refused unless `--allow-different`; both accounts show as short hashes, never an email or a token. The account's usage errors, usage backoff and token-refresh backoff clear (another account's usage reading is dropped), and running sessions get the new login at their next sync. agy isn't supported: it signs in inside `aswap run agy`, whose newer login is already saved.

### Known
- Codex aliases are keyed on the workspace (`account_id`), not the member, so two members of one Team workspace count as one login: an unforced read reuses the other member's fresh reading. A rekey on the member id is planned separately.
- Profiles of one login in two separate stores, or under two OS users, each poll usage on their own (each up to once per 5 minutes for Claude): the per-login lock and caches live in one store. Use one refresh owner with followers (`aswap sync`) to poll a login once.

### Fixed
- **A login done inside `aswap run` is no longer lost.** A run's sync rewrote its private view from the profile, so `claude auth login` or `codex login` inside the run was undone at the next sync. Now a login of the profile's own account is saved to the profile once it and its account have stayed the same for ten seconds (and handed to its other running sessions). aswap's own launch copy is never taken for a login. A login of another account, or of an account aswap can't identify, is never saved: it is backed up once and its path printed. One that a token refresh holds up stays in the run until it can be saved, and is backed up first so a run that ends meanwhile doesn't lose it (`aswap restore`). A Codex login kept in the keyring can't be read, and is reported.
- **A login of another account inside a run no longer rewrites the profile's recorded account.** The run's sync merged the Claude config's account fields back into the profile, so the profile named the other account while keeping its own login. They now merge back only while they name the profile's own account.
- **Two profiles of one Claude login no longer double its usage requests during a 429.** Aliases already shared a successful reading, but not a failure: after a 429 the other profile asked again at once and earned another, and `usage --refresh` asked once per profile. A Claude alias now waits out the usage endpoint's 429 and Retry-After (shown in its own row), takes its sibling's newer reading even while it waits, and a forced read uses an alias's poll from the last 30 seconds. An alias's own auth failure is never replaced. Codex (whose identity is the workspace, shared by its members) is unchanged.
- **Claude's usage endpoint is asked at most once per login per 5 minutes.** Whichever profile asks, and whether or not the read is forced (`usage --refresh`) or follows a passed reset, a Claude login is asked at most once per `CLAUDE_USAGE_FLOOR` (300 s) and never during its 429's Retry-After, whatever the row shows since; meanwhile reads are served from the cache or a sibling's newer reading. Any attempt counts, a network error too. A row with its own 401, or a login that just changed, is read without waiting for the floor. Codex keeps its own cadence.
- **A profile's own 401 stays until its login changes.** A later usage 429 used to replace it (the row read "rate-limited" though the login was the trouble). The 401 now stays, with the 429's Retry-After, until the login file's tokens differ from the ones it was answered for (a short hash is kept, never the tokens); a re-login or rotation by any path then clears it, and the login's Retry-After still holds.
- **A cached usage 429 no longer hides an expired Claude login.** A login whose access token expired while its usage check waited out a long Retry-After was never renewed (an idle login renews only inside a usage fetch, which the backoff skipped), and status and selection still judged it by the 429. aswap now renews it anyway on the refresh owner (the token endpoint, with its own backoff, never the usage endpoint); a renewal failure shows as that failure; a login with nothing to renew from shows "Claude login expired" and is never chosen; a renewable one shows "Claude access token expired; renews on the next refresh or run".
- **A spent session can move to an account whose usage check is rate-limited.** When every account with a known reading is at or over the threshold, `--auto` may pick one whose usage endpoint answers 429 if its last reading, from the weekly window still running, was under the threshold (lowest first) and its login is valid or renewable. Never over a known account with room, and never for an auth failure; if it is spent after all, its limit notice takes the usual path. Its row reads "last known N%, usage check rate-limited".
- **A failed agy renewal's next usage check is its retry.** After a renewal failed, the row checked again after 60 s ("retrying in 1m") though the renewal can retry only 10 minutes after its attempt; the next check now comes then.
- **A stale agy login renews without a run, and no longer says "expired, remove/add".** An agy account no session ran for an hour showed "Agy access token expired" with a remove/add hint, though its saved refresh grant still worked. aswap now renews it through agy's own refresh flow when its usage check is due (`status`, `usage agy --refresh`, Waybar, or a running `--auto` session choosing an account). It runs `agy models` in a private sandbox under the store: one refresh-token request, no model prompt. The renewed login is kept only if it is newer than the saved one. Limits: one renewal at a time per store, one attempt per account per 10 minutes, none for an account a session is running, at most one per recovery pass (live and exit recovery may each renew one) and at most one per Waybar refresh; an explicit `status` may renew several, one at a time. Launches never renew. A refused grant (`invalid_grant`) shows "login revoked" with remove/add; any other failure shows "renewal failed" and retries.
- **Conversations an earlier separate store kept still resume.** The first `aswap run agy -- --conversation <id>` for a conversation under `<private_root>/home/.gemini` copies it into `~/.gemini`: its database through SQLite, its annotations and its brain directory (links left out). It is copied only when `~/.gemini` lacks it, and the original is never changed. A conversation that an agy still has open there is refused, since the copy would fork it.
- **A separately stored agy runs in your own environment, like Claude and Codex.** With `[stores.agy]`, agy and every tool it ran had a private HOME, `XDG_CONFIG_HOME`, cache, state, data and runtime directory under `private_root`. `hc` couldn't find herdr-core and a tool could start a second, empty one; ssh, git, gh and others saw a shadow home and config; agents wrote into that shadow `~`; and agy missed the config, MCP servers, plugins and skills of `~/.gemini`. Now only the accounts are separate. agy gets the user's own environment, `~/.gemini`'s shared state and conversations (so plain `agy` and aswap's agy see the same ones), and a per-account `--gemini_dir` for the login. `aswap add agy` captures from `~/.gemini`.
- **An agy session at its quota fails over again.** `aswap run agy --auto` had stopped switching accounts on a quota notice (since agy.11 it only refreshed status), and it did not know Antigravity CLI 1.5's notice, "⚠ Individual quota reached ... Resets in ..." with its "Error ID" row. Now that notice, and agy's older ones, move the session to another account and resume the same conversation with `--conversation <id>`. agy's per-family quota still cannot confirm the session's model ran out, so the notice decides, guarded against redraws: a notice whose error id this run already showed (the resumed conversation redraws it on the next account, or a resize does) never counts; one in the first 15 seconds after a launch counts only if agy then exits with a failure or makes no progress. An account no session ran for an hour can't have its quota read (its access token aged out; agy renews it when it runs), so when no account has known room the session may move to such an account, unless its last reading showed a bucket out until a reset still ahead or it was found at its limit. If that account is out too, its own notice rejects it for the run.
- **A Codex session switched to another account keeps the model it was running.** On an automatic switch, the resume now passes the model the session itself last ran: the newest `turn_context` model in its own rollout, which follows an in-session `/model`. That wins over the launch's `--model` and over the model resolved from config at launch; the target account's own config never decides. With no readable model in the rollout, the launch model is kept. Healthy sessions are untouched: this only acts at a switch. Before, a session started without `--model` could resume on the model of whatever the next account's config named, and an in-session `/model` change was lost on a switch.
- **Codex usage-limit resets, per an independent audit (F1-F6).**
  - F1: an unknown reset-credit count or detail list is unknown, not "none", and defers a redemption that account could outrank.
  - F2: a request with no answer is paused with its key, never dropped or re-keyed; it ends only with `aswap auto codex reset retry` (same key) or `aswap auto codex reset dismiss`.
  - F3: every intent, attempt and outcome goes to an fsynced, append-only `codex-resets.journal`, replayed on load. Mode changes wait for a running decision, and the mode is rechecked right before sending.
  - F4: "exhausted" means every usable account (not reserved or signed out) has no usable quota now. Ranking uses the boundary that brings quota back.
  - F5: a redeemed reset wakes waiting sessions at once and releases a hold on that account.
  - F6: Codex's `ordinaryUsageAllowed` is honoured: null or false never counts as recovery.
  - Review rounds: weekly-only by default (a 5-hour-only or denied-with-weekly-room pool never spends; `reset-session-windows on` opts in); the journal rebuilds every ended request, the money halt and a retry even with a lost or missing snapshot; `reset retry` reconciles a lost reply without sending, and resends only under the new-spend checks; waiting sessions wake on a fresh post-reset reading (`recovered`); `reset retry|dismiss` are Codex-only.
  - A waiting `run --auto` supervisor makes the reset step itself when no account has room, through the monitor's own step (same mode, refresh-owner check, reset lock and journal), so a reset no longer needs a monitor running. Monitors and supervisors together send one request per decision.
  - Builds before the journal never redeem: `state.json` keeps the real mode in `auto_reset_mode`, and `auto_reset` (all an older build reads) says `dry-run` instead of `on`. An older build's `reset off` still wins.
  - A reset that doesn't bring the account's quota back is never followed by another: no other redemption while its account is re-read, the account is skipped until its weekly window ends, and two such resets in a row halt resets until `reset off`. All of it is rebuilt from the journal.
  - The reset step reads usage the ordinary way (cache, failure backoff, Retry-After); only a reading from before a redemption, an account aswap marked limited, or (in the re-reads right after a redemption) a reading older than the pause before it is read again early. The read that confirms a spend is always fresh (at most seconds old), and a redemption is timed from when its request returned, so a reading taken before it never counts as taken after it.
  - The wait for the clock to pass a redemption's second is capped at 3 seconds, so a wall clock stepped back during the request can't hold the reset lock. A lost reply reconciled by `reset retry` is stamped when its last attempt was sent, not when it was noticed.
  - End-to-end tests against a fake app-server; no real reset is ever used.

## 0.2.2-preview.agy.10 (2026-11-23)

agy.9 with its review's changes (t4j5; t2kg). Not a release.

### Fixed
- **Switching to the account that is already live, after its CLI rotated the login,** keeps the rotation live. Before, the rotation was saved, but the revoked login was written back live.
- **`aswap restore`'s safety backups (`before-restore-*`)** are never pruned; the 20-backup cap applies to switch backups only.
- **`aswap restore` messages:** a backup that already equals the account's login is a no-op ("already holds that login"). A backup made before agy.9 says why `--force` is needed.

## 0.2.2-preview.agy.9 (2026-11-23)

agy.8 with its review's changes (t4j5; t2kg's rulings). Not a release.

### Fixed
- **The activation record belongs to one live slot** (the live auth file under `CODEX_HOME`, `CLAUDE_CONFIG_DIR` or the home default), not to the provider. Another slot's record never makes a revoked login look like a CLI rotation. The record is written last, once the activation stands, so a rolled-back activation leaves the old record.
- **A CLI rotation is saved to the account that was put live,** even when it is a later alias. It is installed the way a refresh would install it: its aliases, running views and usage backoff too.
- **`aswap restore` refuses, unless `--force`,** when the account's login changed since the backup (it may be newer) or a rotation is pending. Before replacing anything, it backs up the current login and any pending copy, and prints where.
- **A same-account live login that isn't saved is reported,** with the backup path and the restore command.
- `vt100` updated to 0.18.1.

## 0.2.2-preview.agy.8 (2026-11-23)

agy.7 with its review's changes (t4j5; t2kg's rulings). Not a release.

### Fixed
- **`switch --activate-live` keeps the provider CLI's own rotations.** When the outgoing live login is the same account as a profile (its authoritative account key), aswap put that profile's login live, the profile still holds it, and the live slot now holds another login, the CLI rotated it, so it is saved to that profile. Without that activation record (a store from an older version, a login made elsewhere), with a profile changed since, or with a pending rotation, nothing is saved. A different or unknown account is only backed up, and aswap says where.
- **An ordinary usage fetch never writes over a newer reading** that a confirming read stored while it ran.
- **The exit fallback judges the final screen from the rendered screen,** what the user sees: a notice that was erased, scrolled more than 12 rows up, or is on the other screen buffer counts nothing.
- **The owner's answer to a follower's request** carries its committed bookkeeping (a provider-limit mark, retry-after, backoff) with the provider's own usage.

### Added
- `aswap restore <provider> <label> --from <backup>` installs a backed-up live login as that account's login (same account only).
- Live-login backups are pruned to the newest 20 per provider.

## 0.2.2-preview.agy.7 (2026-11-23)

agy.6 with its review's changes (t4hf; t2kg's rulings). Not a release.

### Fixed
- **The owner sends the provider's own answer for a follower's request,** labelled with that request's id, never a second, cached reading. A read whose cache commit fails confirms nothing.
- **A confirming read never replaces a newer reading,** and doesn't confirm anything when a newer one landed while it ran.
- **`switch --activate-live` never saves the outgoing live login over a profile's login.** Nothing can prove it newer (an old cached 401 isn't bound to the current login), so this fails closed. The live login stays in live-backups. The generation history from agy.5 and agy.6 is gone.

## 0.2.2-preview.agy.6 (2026-11-23)

agy.5 with its review's changes (t4hf; t2kg's rulings). Not a release.

### Fixed
- **No lock-order deadlock between a token refresh and an activation.** Everywhere, an account's refresh lock comes before the store lock. Holders of the store lock only try the refresh lock (`switch` and `rename` let go and retry). The refresh takes its locks first.
- **A follower takes only its owner's answer to its own request.** The follower sends a request id with its forced sync. The owner echoes it on that account only when it read the provider for that request, and the follower accepts nothing else. An older owner never echoes, so it confirms nothing.
- **Credentials are told apart by their token identity, never their bytes.** If the generation history can't be written, a rotation's install fails closed: the new login stays in its pending copies. Alias propagation records generations too. The outgoing live login is saved into its profile only when provably newer: a different credential, not one the profile replaced, while the profile's own login was rejected. Otherwise it is kept only in live-backups.
- **An answer with no usage in it** counts as no answer, never as room.
- **A confirming read takes no per-login fetch lock,** so an abandoned read can't block the next one.
- **The exit fallback** (a notice, then no read answering at all, at a failed exit) applies only when the notice is in the session's final screen, its last 12 rows of output. A quote further up, or an unrelated exit, counts nothing.

## 0.2.2-preview.agy.5 (2026-11-23)

agy.4 with its review's changes (t4hf; t2kg's rulings). Not a release.

### Fixed
- **A follower confirms a limit from its refresh owner.** It asks the owner for a forced read and accepts only an observation newer, on the owner's clock, than the one it held. An owner that can't be reached confirms nothing.
- **Which login is newer is decided by generation, not by expiry or file times.** A profile remembers the logins it replaced. An outgoing default that is one of them is older and never saved over the current one, even when the rotated token expires sooner. Any other default login is newer, such as a provider refresh in place or a new sign-in.
- **A pending login that can't be read is kept,** and the account isn't refreshed or activated until it can be.
- **Claude's screen-only notices** (no transcript known) go through the same fresh-read confirmation as Codex's. Claude's transcript decides as before.
- **The token request never holds the store lock,** so no supervisor's terminal waits on another's network call. The refresh and identity locks still exclude other refreshers.
- **A Ctrl-C typed during the exit check** ends it at once and counts nothing, like a signal.
- **A trigger whose latest read failed is kept** past the 5-minute window. Only a latest answer showing room retires it. A read hung for 60 s is replaced.
- **An account denied ordinary usage** (`ordinaryUsageAllowed: false`) reads as used up everywhere, so it's never a recovery target.

## 0.2.2-preview.agy.4 (2026-11-23)

agy.3 with the review's changes (t4hf; t2kg's rulings). Not a release.

### Fixed
- **A Codex notice counts only with a fresh confirming read, while running.**
  - Reads that fail or don't answer are retried and never make a live session switch.
  - A failed exit re-reads for the whole 30 s, every 5 s. Only if none of those reads answered does the notice count, after the full window. A signal during that wait stops it, and nothing counts.
  - A confirming read is the provider's own answer to a read started after the notice (`usage::fresh_read`), never a cached reading, even one from the same second.
  - `ordinaryUsageAllowed: false` counts as exhaustion.
  - A trigger is kept until an answer resolves it. One read runs at a time, kept until it answers.
  - A rotated login no longer counts as a limit. It only lets the supervisor reload the same account.
- **Activation never writes an older login over a newer one.** Under the refresh lock, the outgoing default is saved into its profile only when it is newer. Newer means a later expiry, or, without one, the file written last. A rotation that completed while the activation waited is kept. An incoming account's pending rotation is installed before it goes live.

## 0.2.2-preview.agy.3 (2026-11-23)

0.2.2-preview.agy.2 (#44 plus the wake fixture fix) with fixes for two bugs it inherited from main. Server-ops found both in their review of agy.2. Not a release.

### Fixed
- **A Codex session no longer switches accounts on text that looks like a limit notice.** A marked "■ You've hit your usage limit" row followed by any text counted as a limit, and 15 s after launch it was believed without a quota check. A healthy session that showed such text, a redraw or a model-specific bucket therefore failed over. A Codex notice is now only a trigger. It counts once a fresh quota read taken after it shows the account exhausted. The read runs off the terminal thread and is retried for up to 5 minutes, because a reading can lag the limit. The trigger is lenient: any marked row with the phrase, wrapped or split anywhere, with any promo copy, so no real limit is missed. Codex's wording no longer counts on a Claude terminal at all. After a failed exit the account is re-read for up to 30 s. A failed read then counts the limit, so a session is never left on an account that can't be checked.
- **`switch --activate-live` no longer loses a rotated login.** It deleted a pending rotated-login copy and wrote stale bytes over the outgoing profile. It now leaves both for normal rotation recovery. This is server-ops' option-B fix, reviewed as correct in all four of its review rounds.
- Tests: every fixture from option B's four independent reviews is replayed one byte at a time on Codex and Claude terminals. The confirmation gate covers a lagging read, a failed read, a stale cache and a failed exit. The pending-login test is option B's.

## 0.2.2-preview.agy.2 (2026-11-22)

The same product as 0.2.2-preview.agy.1 (#44 at 1c627b8). Only a test fixture changed: each fake provider in the wake tests writes its own temp file (from #45), so a shared-path race no longer fails them. Not a release.

## 0.2.2-preview.agy.1 (2026-11-22)

A preview of #44 (agy) for the VM, on main c0ff893. Not a release.

### Added
- **Antigravity CLI (agy) accounts.** `aswap add agy <label>` and `aswap run agy --auto` pool personal Google sign-ins of Google's agy. Each run gets its own `--gemini_dir`, config home and no D-Bus, so logins never share a keyring. Conversations, plugins, hooks and MCP servers are shared. agy refreshes its own login and aswap writes the newer one back; aswap never calls Google's token endpoint. A failover resumes the conversation by id, and quota notices are agy's own. Billed sign-ins and paid credits are refused. agy accounts are never synced, and adding one refuses while an older aswap build runs. See README, "Antigravity CLI (agy) accounts".

### Fixed
- **A newer owner no longer breaks an older follower's sync.** A sync packet with a profile of a provider the follower doesn't know now skips that profile instead of failing the whole packet. And settings only a newer aswap knows stay out of `--json` output.
- **A rotated login survives a failed write.** When a token refresh succeeded but writing the new login failed (a full disk, EIO), the provider had already invalidated the old refresh token, and the new one was only in memory: the account needed a new login. The new login is now written first to two private pending copies: one beside the login, and one under `$XDG_RUNTIME_DIR` (a tmpfs, so a full or failing data disk keeps one). Each records which login file it replaces. The next refresh installs a copy only over that same file, so a stale copy never rolls back a newer login. `add` and a preserved live login drop any copies. (Audit asw-0ti P2-5.)
- **state.json written by a newer aswap is kept whole.** Unknown top-level fields, unknown per-provider settings, and the accounts, active labels and settings of providers this version doesn't know were dropped on save, or (an unknown provider) made state.json unreadable. A long-running older supervisor could then undo a newer one's `reserved` accounts or switch interval, and a future provider's account would stop every older aswap. They are now read past and written back unchanged. A known provider's malformed settings are still an error. (Audit asw-0ti P2-3.)
- **Codex usage failures no longer rotate the login.** A failed Codex usage read forced a token refresh for nearly any failure: a changed response shape, an app-server that exited early, too many notifications. Each refresh revoked the access token of every running Codex session and restarted them, on every poll. Now only an explicit 401, or an app-server failure while the stored access token has expired, forces one. (Audit asw-0ti P2-2.)
- **A slow usage poll no longer freezes every session's typing.** Usage fetches (a Claude HTTP call or a Codex app-server request, up to 10–20 s) ran under the store lock that every supervisor takes on its terminal thread. They now run outside it, one at a time per account under a per-account usage lock. A second reader returns the cache at once; an explicit `--refresh` waits up to 20 s for it. A supervisor's 30-second refresh check also no longer takes the store lock unless the login is close to expiry. (Audit asw-0ti P2-1.)
- **A Codex session no longer fails over on someone else's 429.** On a Codex terminal, Claude's limit wording also matched: `error: ... 429`, `rate limit reached`, `you've hit your weekly limit`, and Claude's compaction and limit dialog. So tool output Codex draws, such as `└ Error: 429 Too Many Requests` from curl, switched a healthy account away. Codex terminals now count only Codex's own notices (`■ You've hit your usage limit ...` and the bare `usage_limit_reached` / `rate_limit_exceeded`). Claude terminals are unchanged. A Codex notice in the first 15 s after a launch or resume counts only when the account's quota reads exhausted (the cached reading, or one fresh read if that predates the launch), when the login rotated since launch (aswap then reloads the same account with it), or when Codex then exits with a failure. A redrawn old notice on resume no longer switches accounts. (Audit asw-0ti P2-4.)

## 0.2.1 (2026-11-21)

### Added
- **Why a reading isn't usable.** Each account in `list`/`usage`/`status` JSON now carries `usage_reason` (`fresh`, `never-fetched`, `error`, `unverified-limit`, `stale`, `reset-passed` or `no-windows`) and `age_seconds` (seconds since the reading, by the machine's clock). `remaining_percent` is set exactly when the reason is `fresh`.
- **`list --json` is a pinned interface.** A test fixes its keys and the `usage_status` values, and the README documents it as the stable, cache-only way for other programs (the Herdr Usage view) to read usage. Fields are only ever added under `schema_version` 1.

## 0.2.0 (2026-11-21)

### Added
- **Opt-in Codex usage-limit resets** (`aswap auto codex reset off|dry-run|on`; Home Manager `programs.aswap.autoswitch.codex.autoReset`). Off by default.
  - When every Codex account is out of weekly usage, the Codex monitor on the refresh owner redeems one earned usage-limit reset credit. It picks the account whose weekly window resets farthest away.
  - A redemption resets that account's 5-hour and weekly windows together.
  - Credits are limited and expire, and a spent credit can't be returned.
  - `dry-run` only logs what it would redeem and spends nothing.
  - Redemptions are limited to one per decision, then an hour's cooldown. Retries reuse their idempotency key, and anything that mentions payment is refused.
  - `aswap list --json` shows the reset log under `codex_usage_resets`.
- **Machine-wide switch gate.** Across every provider and every `run --auto` session sharing the aswap data directory, at most one account switch starts every `switch_interval_seconds`, first come first served. The default is 4 s; 0 turns it off.
  - This stops a shared limit or reset from relaunching every session at once.
  - Set it with `aswap auto switch-interval N` or Home Manager `programs.aswap.switchIntervalSeconds`; `aswap list` and `aswap status` show it.
  - Lock waits and writes are bounded, a busy lock is waited out for up to 30 s, and a gate that can't be used lets the switch through with a warning.
- **macOS build.** aswap now compiles on macOS, and the switch gate's tests pass on `macos-latest`. It doesn't run there yet; the gaps are listed below.

### Changed
- **Soonest weekly reset** (`prefer weekly-reset`) is now the default preference for both Claude and Codex. Quota that would expire unused goes first. Set `prefer headroom` for the old behaviour.

### Fixed
- Test fixture races: quota revocation, the sync stream, and the refusing watch owner.
- A retried Codex reset that was refused for mentioning money is recorded as unconfirmed.

### Known gaps on macOS
- `aswap run` fails at startup: session leases read the boot ID and process start times from `/proc`.
- Process liveness and the follower environment check use `/proc/<pid>`.
- Session tracking (`aswap sessions`, and exact-session resume after a switch) reads `/proc/<pid>/fd` and the process's children.
- Runtime retention (`aswap gc`) needs `/proc` (processes, mounts, I/O pressure, fd paths) and Linux `openat2`; on macOS it refuses rather than misbehaves.
- Without Linux's parent-death signal, a SIGKILLed supervisor leaves its provider running.
- Claude Code keeps its macOS login in the Keychain, which aswap doesn't read.
- The Home Manager module defines systemd user services only (no launchd).

## 0.1.0

Initial version: account profiles for Claude Code and Codex, supervised `run --auto` switching, usage status, sync, Home Manager module and retention.
