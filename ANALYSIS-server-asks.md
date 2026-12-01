# Five server asks, checked against 0.2.2-preview.agy.12 (2c2b8ec)

Line numbers in the analysis refer to 2c2b8ec.

Status after t2kg's go: 5a, 1 and 4+5b are implemented on `factory/aswap-next`
(red test first, then the fix, for each). 3 and 2 are held as designs only;
their designs are at the end of this file.

Every server problem below gets worse because the server runs 86a77d7. That
build has none of #10 (e971008), #13 (renewal), usage-failures or the keeper.
Deploying agy.12 fixes part of each problem. The gaps listed here remain after
that deploy.

## Summary

| # | Ask | Covered by agy.12 | Size |
|---|-----|-------------------|------|
| 1 | Owner refreshes idle agy logins | Partly | S–M |
| 2 | Share agy accounts with followers | Not covered | L |
| 3 | `aswap add agy` with sign-in built in | Not covered | M (needs the real CLI checked first) |
| 4 | `run agy --auto` when stdin/stdout aren't TTYs | Not covered | M |
| 5 | `--auto` picks an exhausted account; `-p` doesn't fail over | Partly; bug reproduced | S (5a), M (5b, shared with #4) |

## 1. Owner refresh of idle agy logins: partly covered

### What renews a stale agy login today

| Who | Where | When it renews |
|-----|-------|----------------|
| A usage fetch | `refresh.rs:209` calls `agy::renew_held` | Whenever a read is due: `status`, `usage agy --refresh`, Waybar. Waybar renews at most 1 per call; `status` renews several, one at a time (`main.rs:348-356`). |
| A running `--auto` session | `runner.rs:1715` (`renew_one_agy`) | Only during a recovery pass, at most one per pass. |
| The keeper | `agy_keeper.rs:533` | Only for an account it is about to prompt (no weekly window), on one host, once a day. |
| usage-failures (a34fd47) | (retry timing) | A failed renewal's next check is the renewal's retry. This fixes when it retries, not whether anything polls. |

### Who polls idle accounts

Nobody does on a headless server:
- The monitor's `runner::tick` returns at once for agy (`runner.rs:2147`).
- Home Manager has monitors only for claude and codex (`nix/home-manager.nix:133-136`).
- There is no Waybar on a server.
- The keeper skips any account that already has a weekly window.

### The gap

An idle agy account that has a weekly window ahead is renewed only when someone runs `status` or `usage`. Selection, Waybar and followers all see "stale / availability unknown" until then. This also causes #5a.

### Proposed fix

Add an owner-only agy renewal pass on a timer. Two ways to do it:
- `runner::tick` for agy renews the stale or soon-stale logins (no session using them), one at a time. Gated by `renewal_may_ask` (10-minute cooldown, `agy.rs:488`), the store-wide renewal lock, and the refresh-owner check (followers skip).
- Or `aswap usage agy --refresh --renew-all`.

Then add a Home Manager unit for agy: `autoswitch.agy` (watch, no switching), or a small `aswap-agy-renew` timer every 15 minutes. An access token lasts about 1 h, so one pass every 15 minutes, renewing every login that expires within 20 minutes, keeps them all live.

Tests: a fake agy and a fake clock. An idle, stale account is renewed by the tick. A follower doesn't renew. An in-use account is skipped. The cooldown holds.

Size: S–M, about 80 lines of code, about 150 lines of tests, plus the Home Manager unit and a flake assert.

## 2. Share agy accounts with followers through `aswap sync`: not covered

### Why agy is filtered out

Three places exclude agy:
- `coordination.rs:465-467`: "agy logins are refresh-capable (agy refreshes them itself), so they never leave this machine; older followers couldn't parse them anyway."
- `coordination.rs:613`: agy is never marked as missing on the owner.
- `coordination.rs:954`: a forced read answer is never sent for agy.

Two more places treat agy as local everywhere:
- `usage.rs` `cached_renewing`: a follower reads agy usage itself.
- `refresh.rs:733`: `may_be_due` is false for agy.

### What sharing would need

1. **Protocol.** A capability or version flag in `Request`, so older followers that can't parse `Provider::Agy` never receive agy entries.
2. **Access-only logins.** The owner sends `refresh::access_only` (`refresh.rs:754`). It already strips `refresh_token` in any nesting, so agy's `token.refresh_token` is covered. It must keep `id_token_email` and `expiry`.
3. **Owner-only renewal.**
   - Followers must never run `agy::renew`. Today it has no owner check: there is none in `agy.rs:516-530`, and `cached_renewing` lets followers renew. Followers would also skip the keeper.
   - The owner must keep every shared login's access token renewed before it expires, including accounts that are idle on the owner but running on a follower. That needs #1.
   - Rotated tokens reach the follower through the push stream (about 1 s), and its running views sync from the profile.
4. **Write-back.** On a follower, `newer_view_login` (`agy.rs:179`) adoption must be off. A follower's agy that tries to refresh with no refresh token, or signs in again, must never push a login back to the owner.
5. **Layout.** A follower installs the agy profile under its own agy store (`[stores.agy]` root). `private_root` holds only the sync policy and the legacy home now, so it is not a blocker. The per-account `--gemini_dir` is the profile's view, as it is today.
6. **Unknown.** What real agy does when its access token expires mid-session and it has no refresh token: an error, a login prompt, or a hang. aswap's 401 path should then wait for the owner's push. This needs checking against the real CLI.

Size: L, about 300–400 lines including tests, all in `coordination.rs`, `usage.rs`, `agy.rs` and `shared.rs`. It depends on #1.

## 3. `aswap add agy` with Google sign-in built in: not covered

### Today

`add agy` only captures `~/.gemini/antigravity-cli/antigravity-oauth-token` (`provider.rs:197-271`, `agy.rs:30,150,155`), so plain `agy` has to be signed in first. `reauth` refuses agy (`provider.rs:843`), and `tests/reauth.rs:260` pins that refusal.

### Non-interactive or scriptable sign-in

The repo has none: no flag, no environment variable, no device-code flow. The only CLI text captured is "Please sign in to view available models." (`agy.rs:1436`).

Unverified notes outside the repo (agy 1.5.14):
- `agy acp --login` exists.
- Sign-in is PKCE with paste-back: agy prints a URL and you paste back the code or the landing URL. It uses paste-back when `SSH_*` variables are set.
- Without D-Bus the login goes to the token file.

So the best case is one URL and one pasted code, not a fully scriptable sign-in.

### Design

1. Factor reauth's private directory, lock, sweep, Ctrl-C and run steps (`provider.rs:795-926`) into `fresh_login()`.
2. For agy, run its sign-in with `--gemini_dir=<private>/.gemini` through `command_with_bin` (no D-Bus, so the login goes to the file). Use `acp --login` if it really logs in and exits. Otherwise start the TUI, poll `read_settled` until a valid login with an email appears, then `killpg`.
3. Require a TTY ("use ssh -t"). Never log stdio, because the URL and the code pass through it.
4. Add `aswap add agy <label> --sign-in`. Capturing from `~/.gemini` stays the default.
5. Allow `reauth agy`, with identity taken from `identity::read`'s email hash (`identity.rs:117`) instead of `account_key`. A different account is refused unless `--allow-different`. Aliases follow. Back up first, then `forget_backoff`, then clear `agy-renewal.json`, then `install_login`.

Size: M, about 150–200 lines of code and about 300 lines of tests, with a fake agy that writes a synthetic login.

Before coding, check these on the real CLI (no real login is needed to read `--help`):
- What `acp --login` does.
- Whether `--gemini_dir` is honoured.
- That the token file is written without D-Bus.
- Whether `id_token_email` is always present.
- How the paste-back is forced.

Risk: a running view of the old login that refreshes later can be adopted back by `newer_view_login`.

## 4. `run agy --auto` without a TTY: not covered

### Root cause

- Every `--auto` run uses a PTY (`runner.rs:204-212`). `Terminal::open` (`terminal.rs:109-168`) creates it with default termios, so piped input is echoed and `\n` becomes `\r\n`.
- `ESC[>c` is agy's own terminal query: it writes it because its stdout is a TTY. aswap never writes it.
- stderr is merged into stdout.
- When piped stdin ends, the child is never told (`terminal.rs:370` only clears `input_open`).
- On a restart, a one-shot run drops its prompt (`runner.rs:1570` `omit_one_shot`: "piped stdin is not replayed").

### What switching still has without a PTY

Most of it:
- Notice scanning (`Diagnostics::feed`, `terminal.rs:467,643`) is line-based.
- The conversation id comes from `/proc` and transcripts (`session.rs:558`).
- The model follow, from the transcript, still works.
- The exit status still works.

Only the PTY-only features are lost: input activity, Ctrl-C bytes and the final-screen check. A one-shot call needs none of them.

### Design (recommended)

Use a pass-through mode with `--auto` when stdin or stdout isn't a TTY, or when `one_shot` is set (`session.rs:122-125`):
- Buffer piped stdin, with a size cap. Spawn the child on pipes, write the buffer, then close its stdin.
- Copy stdout and stderr raw to our own stdout and stderr, and scan both.
- Don't switch while the child runs.
- If the child exits with a failure after a limit notice and has written no stdout yet, reject the account and re-run the original arguments (not a `--conversation` resume) with the same stdin on the next account. Otherwise exit with the child's status.

A non-auto run is already pass-through (`runner.rs:286-292`).

Size: M, about 300–400 lines including tests:
- A new `Passthrough` in `terminal.rs`.
- The mode choice and one-shot re-run in `runner.rs`.
- Fake agy modes in `tests/agy.rs`:
  - `print-quota`: the second account gets the same `-p` and stdin, stdout is byte-exact with no CR, ESC or echo, and the exit status is 0.
  - `print-partial`: no re-run.

Unverified: real agy's `-p` quota wording, and which stream it goes to.

## 5. `--auto` picks an exhausted agy account; `-p` doesn't fail over: partly covered, bug reproduced

### #10 (e971008) at agy.12

An agy `--auto` launch runs `usage::choose` (`runner.rs:147-152`), using cached readings only. It moves off a default whose fresh reading is over the threshold. agy never takes `prefer_at_launch`, so a sooner weekly reset alone never moves it. This is not on the server.

### The remaining bug, 5a

`choose` (`usage.rs:1708`) keeps the current account whenever its `used()` is None:
- the reading is older than `STALE_AFTER`, which is 600 s (`usage.rs:195,359`);
- or the access token aged out (`agy-usage-access-stale`).

So a default whose last reading shows gemini-weekly at 100%, with the reset still ahead, is launched on once that reading is about 10 minutes old. On an idle server that is almost always the case. Targets with stale readings are never considered at launch either: `untested_agy` (`runner.rs:1646`) is used only in recovery (`runner.rs:1616`).

Reproduced with a fake. The scratch test calls `usage::choose` with synthetic agy caches and was not committed:

| Default ("one", gemini-weekly 100%) | Target ("two", 10%) | `choose` returns |
|---|---|---|
| Fresh | Fresh | "two" (correct) |
| Read 11 minutes ago | Fresh | None: launches on the exhausted default |
| Access-stale | Fresh | None: launches on the exhausted default |
| Fresh | Access-stale | None: no stale target is ever tried |

On "soonest weekly reset preferred even when exhausted": `rank` only orders eligible accounts, and eligible ones are below the threshold with a fresh reading. On 86a77d7 an agy launch never consulted quota at all. What looks like "soonest reset first" is most likely the default being kept, plus `status` listing accounts by reset. Please confirm whether the server's default was set by hand.

Fix (S, about 40 lines plus tests):
- For agy, treat the current account as exhausted when its reading is unusable but its last-known windows show ≥100% with a reset still ahead (the same `last_known` as `untested_agy`).
- When the current account is exhausted and no eligible account is left, fall back to `untested_agy` at launch, as recovery does.
- Optionally, renew and read the chosen stale account once before the launch, within `RENEWAL_BUDGET`.

Tests: the four cases above, as lib tests in `usage.rs` or `runner.rs`.

### 5b: `-p` on a 429

A one-shot agy call that hits its limit is detected (`limit_notice` matches `error: … resource_exhausted`, `agy.rs:964`, provided that text appears). But the restart drops the prompt (`omit_one_shot`, `runner.rs:1570`) and resumes the conversation interactively, so the call never really fails over. The fix is #4's one-shot re-run on the next account. Real agy's `-p` 429 wording is unverified; if it is something like "429 Too Many Requests" without RESOURCE_EXHAUSTED, `limit_notice` needs that form, from a capture.

## Suggested order

1. 5a: small, and a real wrong pick.
2. #1: an owner renewal timer. It also feeds 5a and #2.
3. #4 with 5b: one change.
4. #3: after a look at the real CLI's `--help` and sign-in.
5. #2: last, since it depends on #1.

## Held design: #3, `aswap add agy` / `aswap reauth agy` with sign-in

### What the local agy 1.5.13 says

Read with `agy help <subcommand>` under a temporary HOME. There was no
sign-in and no network use.
- `agy acp --login`: "Log in with Google interactively, then exit (ACP terminal auth)".
- `acp` also takes `--gemini_dir` / `--gemini-dir` ("Path where Gemini files are stored") and `--app_data_dir`.
- The top-level help has no login subcommand, no device-code flow, and no flag or environment variable that takes a token.
- `agy acp --help` itself tries to read the private credential file and fails without one. `agy help acp` works.

So the only scriptable step is to start the login. The user still has to complete it in a browser and paste the result back. That needs a terminal.

### Design

1. **A shared `fresh_login(store, provider)`**, factored out of reauth (`provider.rs:795-926`). It does the following:
   - make a private directory `store.root/reauth/<provider>-*` and lock it;
   - sweep leftovers;
   - hand Ctrl-C to the login;
   - return the login it read and the TempDir.

   For agy:
   - run `agy acp --login --gemini_dir=<dir>/.gemini` through `command_with_bin`, so there is no D-Bus and the login lands in the token file, not the keyring;
   - inherit stdio and never log it, because the URL and the pasted code pass through it;
   - afterwards read `<dir>/.gemini/antigravity-cli/antigravity-oauth-token` with `read_settled`.
2. **No terminal: refuse**, with "needs a terminal (ssh -t)".
3. **`aswap add agy <label> --sign-in`**:
   - require `auth_valid` and an email;
   - keep the older-build guard;
   - the duplicate-account warning covers aliases;
   - never touch `~/.gemini`;
   - capturing from `~/.gemini` stays the default.
4. **`aswap reauth agy <label> [--allow-different]`**:
   - drop the refusal at `provider.rs:843`;
   - compare accounts by `identity::read`'s email hash, not `account_key`, which is None for agy;
   - then, in order: back up (`before-reauth-`), `forget_backoff`, remove `agy-renewal.json` (the revocation memory and cooldown), `install_login` (aliases and running views);
   - a profile marked `FROM_OWNER` is refused: only its owner signs it in.
5. **Tests**, with a fake agy whose `acp --login` writes a synthetic login into `--gemini_dir`:
   - same account and a different account (with and without `--allow-different`);
   - aliases;
   - a billed login;
   - a failed login;
   - no TTY;
   - `~/.gemini` untouched;
   - a revoked login cleared by reauth;
   - the old refusal test (`tests/reauth.rs:260`) rewritten.

Size: M, about 200 lines of code and 300 of tests.

To verify on a real login before coding:
- `acp --login` really runs the browser flow in the terminal and exits 0;
- it honours `--gemini_dir`;
- it writes the file without D-Bus;
- `id_token_email` is present;
- how paste-back behaves over ssh and in a local terminal with no browser.

Risk: a running view of the old login that refreshes later could be adopted back by `newer_view_login`. Mitigation: reauth bumps a per-profile login generation that `newer_view_login` respects.

## Held design: #2, sharing agy accounts with followers

It depends on #1, now implemented, and on agy behaviour without a refresh token, which is unverified.

1. **Provenance, as #1 already uses it.**
   - A follower installs an owner's agy login into its profile together with the `FROM_OWNER` marker file (`agy.rs`, written by nothing today).
   - `renew_with`'s `due()` and `renewal_may_ask` already skip such a profile (`Skip::FromOwner`). So does the idle pass.
   - A follower's own local agy logins keep renewing. This is keyed on provenance, not on the store's follower role, so one login is never renewed by two hosts and no follower regresses.
2. **Protocol.**
   - `Request` gains a capability (`agy: true`), or protocol 2.
   - The owner includes agy profiles only for followers that ask, so an older follower never receives `Provider::Agy`.
   - This replaces the blanket filters at `coordination.rs:465-467` and `:613`.
   - A forced answer (`:954`) may then include agy.
3. **What is sent.** `refresh::access_only` already strips any nested `refresh_token`. The follower gets the access token, `expiry`, `id_token_email` and `auth_method`.
4. **The owner keeps shared logins live.**
   - With #1's timer on the owner (`agyRenewIdle.enable`), every idle login is renewed within 20 minutes of expiry.
   - A login a follower is running is idle on the owner, so it is renewed too, and the push stream delivers it within about 1 s.
   - The owner must keep the timer at 15 minutes or less. Home Manager should assert `agyRenewIdle.enable` when sharing agy.
5. **No write-back from a follower.** A view's newer login (`newer_view_login`, `shared.rs:1157-1175`) is never adopted into a `FROM_OWNER` profile, and nothing is sent back.
6. **Usage reads.**
   - A follower reads a shared agy account's usage through the owner (`cached_renewing`'s follower path), not locally. Today agy is exempt from that path.
   - Its own agy accounts are still read locally.
7. **Unverified.** What agy does when its access token expires mid-session without a refresh token: an error, a login prompt, or a hang. aswap's 401 handling must then wait for the owner's push (`AUTH_SETTLE`), not mark the login expired.

Size: L, about 300-400 lines with tests:
- an owner and follower store pair, with a synthetic agy login;
- the marker is written;
- no renewal on the follower;
- no write-back;
- an old follower is never sent agy;
- the owner's pass renews a login a follower runs.
