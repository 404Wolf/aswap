# agy usage and auth: windows, states, and the server symptoms

The server runs the 86a77d7 line (0.2.2-preview.agy.11). This branch is
factory/aswap-next. References are `file:line` at this head, and at
86a77d7 where the code differs or is missing ("86a: none"). Fakes and the
code only: no provider calls, no server store.

## 1. Which windows apply to a requested model

agy's `/usage` answer lists buckets in groups. Each bucket becomes one
`Window` (`usage.rs` `parse_agy`). Its id is the window name
(`gemini-5h`, `gemini-weekly`, `3p-5h`, `3p-weekly`, ...), and its
`window` gives a duration of 300 or 10080 minutes. An unstarted bucket
(a reset at the Unix epoch) has no reset, and an empty unstarted bucket
is left out.

- **Family of a bucket:** `gemini-*` buckets are Gemini, `3p-*` buckets
  are third-party (Claude, GPT). See `agy.rs:92` `bucket_family`.
- **Family of a model:** `gemini*` models are Gemini, `claude*` and
  `gpt*` models are third-party, and anything else is unknown. See
  `agy.rs:81` `model_family`.
- **Family of a run:** it comes from `--model`. With no `--model`, it
  comes from the conversation the run resumes (`--conversation <id>`,
  the model its transcript last ran). This is new in this delta, in
  `agy.rs:117` `launch_family`, used by `models.rs` `Gate::new`. During a
  session, the family follows `/model` through the transcript at every
  switch (`runner.rs:566` and the two later copies).
- **Projection:** when the family is known, readings are projected to
  it. The other family's buckets are dropped, and buckets of no known
  family stay. See `agy.rs:155` `for_family` and `models.rs:375`
  `Gate::project`.
  - Selection then sees only the run's own family.
  - **Gemini has room, 3p is at 100%:** a Gemini run is fresh and has
    room. A 3p run on the same account is exhausted until the 3p reset.
    The reverse case is symmetric.
- **Family unknown** (no `--model`, a new conversation): every bucket
  judges the account, as before. A default spent in one family moves at
  launch; e971008's incident pin, a default at 99% of its Gemini week with
  no `--model`, still moves. But when the default still has room in the
  other family, the move goes only to an account with verified fresh room,
  never to an untested (stale, unknown or aged-login) one
  (`runner.rs` `launch_choice`, `agy_room_in`). With no such account, it
  stays, and the run's own limit notice decides. t2kg chose this (option
  A) over keeping such a default outright, because keeping it would have
  undone e971008's pin. Recovery after a notice re-reads the family from
  the transcript first.
- **86a: none of this exists.** `model_family`, `bucket_family` and the
  projection came in 91ba54f, 83795d0 and a7a30fd, after 86a77d7. On
  86a77d7, every bucket always judges every account, at launch and in a
  session. So a 3p weekly at 100% makes an account "exhausted" for a
  Gemini run too.
- **Status display:** status shows every bucket, unprojected, because
  status has no model. A 3p bucket at 100% shows "limit reached" there,
  even when the next run is Gemini. That is correct per bucket, but it
  is not a verdict on the account.

## 2. The four states

### Expired login
The access token has expired, or refreshing it fails.

- **Detection, from local files only:**
  - The token is expired and a refresh token is present. The read fails
    with `agy-usage-access-stale` (`agy.rs:224` `quota_response_with`;
    86a: 133).
  - There is no refresh token, so the read fails with
    `agy-usage-access-expired`. `agy::judged` (`agy.rs:683`, 86a: none)
    also marks an aged login like this, without reading.
  - A failed renewal gives `agy-refresh-unavailable` (no verdict, which
    goes to backoff below).
  - Google refused the grant, seen from agy's own `invalid_grant` log
    line (`agy.rs:450`). This gives `agy-refresh-invalid-grant`. It
    stays sticky until the login file changes (`RenewState.revoked_login`).
- **Recovery:** `renew_within` (`agy.rs:576`, 86a: none) runs agy's own
  refresh in a sandbox and writes the login back only if it is newer.
  - A usage check renews first: `usage.rs:1658` `fetch_refreshing`
    calls `refresh.rs:208` and then `agy::renew_held`. On 86a77d7 the
    same branch (`refresh.rs:208`) returns `Ok(false)`, so an agy login
    is never renewed by aswap.
  - So an expired access token with a valid refresh token recovers with
    no reauth and no profile change.
  - Only a missing refresh token or `invalid_grant` needs a sign-in.
- **Display:**
  - Stale: "Agy access token stale; renews on the next usage check or
    run".
  - Expired or revoked: "Agy access token expired" or "Agy login revoked
    (invalid_grant)", with the hint *sign in to agy again inside: aswap
    run agy --account L (same Google account)*. This hint is new in this
    delta; before, it said remove/add, which deletes the profile.
- **Selection:**
  - Stale or renewal-failed rows can still be picked as untested
    candidates (last resort, by lowest last-known use).
  - Expired, revoked or auth-unavailable rows are never picked, and a
    default in that state counts as out at launch (`runner.rs:1778`
    `agy_out`).

### Quota exhaustion
- **Detection:** a fresh reading has a window at 100% with its reset
  ahead. Or the run's own limit notice marks the account
  `provider-limit`, which holds until its next read is due.
- **Storage:** `usage-cache.json` windows, or `error = provider-limit`.
- **Display:** "limit reached" on the window, and `limit_block` in JSON.
- **Selection:** excluded, or a launch moves off it.
- **Monotone rule:** a window's use only rises until its own reset. So a
  last-known 100% with the reset still ahead stays out even after the
  reading ages. That is `agy_out` and `agy_last_known`, `runner.rs:1800`.
  The launch moving off an account at 100% (the earlier ask 5 incident)
  depends on this.

### Stale data
The reading is too old, or a window's reset has passed.

- **Detection:** `Cached::reason` (`usage.rs:379`) gives `stale` when
  the reading is older than STALE_AFTER = 600 s, and `reset-passed` when
  any window's reset is at or before now.
- **Value:** `used()` returns None for both (`usage.rs:218`), so the
  value is unknown: neither exhausted nor available.
- **Refresh:** a passed reset makes a read due at once, even inside the
  ordinary poll wait (`usage.rs:1341` `reset_due`). It is single-flight
  per login through the usage lock. If that read fails, the failure's
  backoff holds, 60 s doubling to 900 s.
- **Display:** a reset-passed window says "reset passed, refreshing" and
  is dimmed. The row says "last known quota; availability unknown".
- **Selection:** ranked below every fresh reading with room. A stale
  account is only an untested last resort, and never counts as fresh.
  - With an unstarted bucket at the epoch, 86a77d7 computed "reset
    passed" for the whole account, permanently: every agy account with
    an unused bucket read as unknown. Fixed by d98c664 and 1383e8e.

### Backoff
A Retry-After, or an error backoff.

- **Detection:** any failed read sets `next_poll_at` to now plus
  60·2^(n−1) s, capped at 900 s, or the Retry-After if that is longer
  (`usage.rs:967` `updated`).
  - A usage 429 is also held by `usage_retry_until` (`usage.rs:1157`).
    The agy CLI never reports a 429, so for agy this is the error
    backoff.
  - A failing renewal waits RENEW_INTERVAL·2^(n−1), capped at 4 h
    (`agy.rs:471` `retry_at`, 5185b1e). The next usage check is aligned
    to that retry.
- **Display:** "usage check failed (`<kind>`) · retrying in Xm" or "Agy
  login renewal failed · retrying in Xm". Since this delta, `<kind>`
  names the agy failure, such as `agy-usage-timeout` or
  `agy-usage-command-failed`, instead of `usage-unavailable`.
- **Single flight:**
  - One usage fetch per login at a time, across the store: the usage
    lock.
  - One renewal per store at a time: `agy_renew_lock`. Renewal checks
    again under that lock, and counts the attempt before asking.

### Where the states are conflated
1. **`Cached.error` is one field** for auth, backoff and limit. The
   class decides how each is read.
2. **`status --json` `usage_status`** (`main.rs:243`) is `"backoff"` for
   any error, including an expired login that needs a sign-in. Use
   `usage_error.class` together with `usage_reason` and `next_poll_at`.
   This is left as is: a new field would be new surface.
3. **Before this delta:**
   - The quota command's own failures fell through to class
     `usage-unavailable` (`usage.rs:315` `diagnostic`; 86a: 273), so
     their cause was hidden.
   - An unknown family judged by every bucket, which conflated "3p
     spent" with "account spent".
4. **On 86a77d7 only:**
   - An aged access token was shown as "renews on the next usage check
     or run", but nothing renewed it except a run, so stale readings
     persisted indefinitely.
   - An unstarted bucket at the epoch read as a passed reset.

## 3. Wolf's symptoms

### Symptom 1
**The selected profile shows stale usage and "usage-unavailable". Gemini
weekly is at 73% and 5h at 28%, with resets already passed. Third-party
weekly is at 100%.**

**Most likely cause on 86a77d7:** two things together.
1. **The read itself failed** with an agy quota-command failure (a
   non-zero exit, a timeout, a start or setup failure).
   - Every such kind shows as the catch-all `usage-unavailable`
     (86a `usage.rs:273`).
   - `updated` keeps the old windows, so the 5h and weekly numbers stay
     on screen past their resets.
   - It backs off up to 15 min between retries.
   - I can't tell which failure it is from here; this head names it.
2. **3p weekly at 100%:** on 86a77d7 it makes the account "exhausted"
   for every run, Gemini runs included, because there is no family
   judging.

**On this head:**
- Family judging comes from 91ba54f, 83795d0 and a7a30fd.
- A launch that resumes a conversation takes that conversation's family
  (this delta). With no family known, a default with Gemini room but 3p
  spent still moves, but only to an account with verified fresh room. It
  never moves to an untested or expired one; with no such account it
  stays (this delta).
- The failure kind is named (this delta).
- If the real failure is an aged access token in the profile, the usage
  check now renews it (bb2fbaa, a34fd47).
- If agy's quota command itself keeps failing (for example a CLI change),
  that is outside aswap. The status line now says which failure it is.

### Symptom 2
**Five other agy profiles show expired access tokens and stale or
reset-passed windows, some with apparently unused Gemini quota.**

**Cause on 86a77d7:**
- aswap never renews agy logins (86a `refresh.rs:208` returns
  `Ok(false)`). An idle profile's access token ages out after about 1 h,
  every read then fails with `agy-usage-access-stale`, and the last
  numbers stay "reset passed, refreshing" indefinitely.
- An unused bucket's epoch reset also read as passed, so the account was
  never fresh. This explains "unused Gemini quota" shown as unknown.

**This head fixes it:**
- bb2fbaa, a34fd47, 42dcd39, e386612 and 1fcc7b3 renew from the refresh
  grant on a usage check, on a recovery pass, and on Waybar (f804500).
- 40e4aa2 adds the idle pass. Set `programs.aswap.agyRenewIdle.enable =
  true` on the owner host: it is off by default.
- 5185b1e adds backoff, d98c664 and 1383e8e handle the epoch reset, and
  ddfe1ae makes an unrenewable login count as out.

### Which of the six profiles recover by themselves
This is decided by state only, because the server store isn't visible
here.

- **Recovers with no sign-in.** The login file has a refresh token and
  no `invalid_grant` has been recorded. Status shows "Agy access token
  stale; renews on the next usage check or run", or "Agy login renewal
  failed · retrying in …".
  - `aswap status agy` renews them one at a time. So does the idle pass
    every 15 minutes, or a run.
  - Afterwards the row is fresh, with current windows.
- **Needs Wolf to sign in.**
  - "Agy access token expired": no refresh token.
  - "Agy login revoked (invalid_grant)": Google refused the grant.
  - The hint for both is: sign in inside `aswap run agy --account <label>`
    with the same Google account. That login is saved to the profile.
  - "Agy quota access unavailable" means no usable personal login file.
    Only that one still says remove/add.
- **Neither:** "usage check failed (agy-usage-…)" is a quota-command
  failure, in backoff and retried. If it persists, the named kind says
  where to look.

## 4. Owner, follower and sharing

- agy accounts are never synced. `coordination.rs` filters out
  `Provider::Agy`, and a follower reads its own agy accounts locally
  (`usage.rs:1624` `cached_renewing`).
- So an agy refresh token never leaves the host it was added on. Every
  store renews only its own logins.
- The `FROM_OWNER` marker (`agy.rs:712`) makes renewal skip a login
  received from an owner. Nothing writes it yet. Sharing (ask 2) stays a
  design, in ANALYSIS-server-asks.md.
- Nothing in aswap deletes a profile or forces a reauth to clear a
  status. A revoked mark clears when the login file changes.

## 5. Remaining gaps

- A run with no `--model` that starts a new conversation has an unknown
  family until its first model step, which is read at its first switch.
  At launch every bucket judges it, so a default spent only in the other
  family than the one the run will use still moves (to verified room
  only). Follow-up idea, not code: take an unknown family from agy's
  configured default model, if agy exposes it in a readable setting
  (nothing local shows where; agy's help has no default).
- `status --json` `usage_status` stays `"backoff"` for every error (see
  conflation 2 above).
- If the selected profile's real failure is agy's quota command failing
  for a reason outside aswap, the server's next status will show the
  named kind. That needs a look then.

## 6. This delta (on 2320f86), red test first each

| Item | Red test | Fix |
|---|---|---|
| D2 name agy read failures | a480019 `agy_read_failures_are_named_not_usage_unavailable` (tests/display.rs) | 08faeec |
| D3 sign in inside a run, never remove/add | d082124 `agy_revoked_login_asks_for_sign_in_in_a_run_not_remove_add`, `agy_display_keeps_bucket_ids_and_explains_expired_access` | ed4b59d |
| D1 launch family from the resumed conversation | 8761212 `a_launch_takes_its_family_from_model_else_the_resumed_conversation` (agy) | ebd6395 |
| D1 option A: unknown family, a partly spent default moves only to fresh room | `an_agy_launch_of_unknown_family_moves_a_partly_spent_default_only_to_fresh_room` (runner; fails with the guard removed) | see head |
| Build stamp in `--version` | fbac028 cli `version_names_the_source_revision` | 6542bf0 |
| Push-prep INFO: dismiss wording | 27cdd71 reauth `another_account_waits_for_a_codex_profiles_unresolved_reset` | a29ec8c |

None of these changes a CLI flag, config key, store file or Home Manager
option. `aswap --version` output gains ` (rev <rev>)`, and the flake
package sets `ASWAP_SOURCE_REV` at build time. The other two push-prep
INFOs (a re-run timing test, a 2 s grace when stdin is the terminal) are
not trivial and stay open.
