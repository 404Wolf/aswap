# Historical design note for Agy sign-in and account sharing

These two proposals were deferred in commit `2320f86` during work on
`0.2.2-preview.agy.12`. The commands, estimates, source locations and
verification plans below reflect that review. See the [README](../README.md)
for supported behavior.

The original proposal numbers are retained. Item #1 was the owner's idle
renewal pass, which had already been implemented when these notes were written.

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
