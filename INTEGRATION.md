# Integration: 0.2.2-preview.agy.12

Local integration on `factory/aswap-next`. Nothing pushed.

Base: `factory/gitea-main-candidate` at f804500 (0.2.2-preview.agy.11).

## Sources, in merge order

| # | Source | Head | Base | How |
|---|--------|------|------|-----|
| 1 | `scratch/keeper-on-renewal` (agy weekly-window keeper) | bcff4e5 | f804500 | squashed into one commit, with a new message that uses synthetic names only |
| 2 | `wolf/codex-auto-reset-on` (Codex automatic resets) | 0212912 | 707f897 | `--no-ff` merge, then one commit with the review's four fold-ins |
| 3 | `factory/usage-failures` | d2c3056 | f804500 | `--no-ff` merge |
| 4 | `factory/aswap-reauth` (re-login) | c5a499c | f804500 | `--no-ff` merge |
| - | version bump | | | 0.2.2-preview.agy.11 -> 0.2.2-preview.agy.12 (Cargo.toml, Cargo.lock, flake.nix, CHANGELOG heading) |

Each reviewed branch's own commits stay as they are under its merge, except
the keeper's, which were squashed.

## Conflict resolutions

### 2. Codex automatic resets (0212912)

- `src/store.rs`: the reset branch now stores `Auto` through `AutoDisk`
  (`#[serde(from, into)]`, so the reset mode is written twice for older
  builds). The keeper's four settings (`keep_weekly`, `keep_weekly_host`,
  `keep_weekly_machine_id`, `keep_weekly_model`) are now plain fields on
  `Auto`, next to `reset_session_windows`. On `AutoDisk` they keep their
  serde attributes (`default`, and skipped when off or none) and pass
  through both `From` impls. Without this they would have landed in
  `extra` (kept on disk, never read), so the keeper would always be off
  (corrected after t57j's review).
- `src/main.rs`:
  - The `auto` value's help text and the missing-value error keep both
    sides' wording.
  - The `KeepWeekly*` and `ResetSessionWindows` actions are all listed in
    the value check and the settings arm.
  - The keeper's agy-only check runs first. Then the reset branch's reset
    lock and its `retry`/`dismiss` early return run, then the store lock.
- `nix/home-manager.nix`: uses the reset branch's message for the
  `autoReset` assertion and adds the keeper's three assertions.
- Version: Cargo.toml, Cargo.lock and flake.nix stay at the base's
  version (the reset branch had `0.2.2-preview.reset.1`). Its changelog
  heading becomes `Unreleased`, and its notes join that section.
- No other file conflicted. `src/runner.rs`, `src/usage.rs`, `README.md`,
  `flake.nix` and `CHANGELOG.md` merged automatically.

### 2b. The review's fold-ins (commit 05c5566)

From the final review of 0212912 (two LOW test gaps and two INFO items):

1. A fresh reading is reused before a spend.
   - The lib test pins the confirming read's `since` at `at - 10`.
   - `the_read_right_before_a_spend_is_fresh` (e2e) also runs with a
     reading a few seconds old and asserts there is no extra read.
   - Checked: the `refresh_since(.., u64::MAX)` mutant fails that e2e
     case.
2. clock+1 / since=done. With the redeem taking 3 s on the fake clock,
   the test asserts that verify's first read uses `since = done`
   (`AT + 3`), not `at`. The fake now records each `refresh_since`.
3. The `wait_past` cap.
   - `Port::wait_past` stops after `WAIT_PAST_CAP` (3 s), on a monotonic
     deadline (`wait_until_past`), so a wall clock stepped back can't hold
     the reset lock.
   - It is tested with a clock that never advances.
4. The reconcile stamp.
   - `Pending.last_attempt_at` is set on every attempt and rebuilt from
     the journal's `Attempt` events.
   - A lost reply that is reconciled later is stamped with that time
     (capped at the tick), in both the journal's `Outcome` and the
     `Record`.
   - A pending saved before this change has no `last_attempt_at`. It
     keeps the old stamp (the tick).

### 3. Usage failures (d2c3056)

- `CHANGELOG.md` only. The Unreleased section has the keeper's `Added`
  section, then the branch's `Known` section, then `Fixed` with both
  sides' entries.

### 4. Re-login (c5a499c)

- `CHANGELOG.md` only. The reauth entry goes into `Added` after the
  keeper's. The branch's two `Fixed` entries (logins made inside a run)
  come first under `Fixed`.

### Version bump

- 0.2.2-preview.agy.12. Changelog heading and summary line.
- The keeper's changelog entry said "a stale login is skipped, never
  probed". That predates bcff4e5, which renews it first. The entry now
  says so; the README already did.

## Gates (final tree, in `nix develop`)

- `cargo fmt --check`: clean
- `cargo clippy --all-targets --locked -- -D warnings`: clean
- `cargo test --locked`: 615 passed, 0 failed (37 suites)
- `gitleaks git` over f804500..HEAD (53 commits), and the pre-commit hook on every
  commit: no leaks

## After t57j's review of 2c2b8ec (PASS, with fixes)

Each fix landed red first, then green.

| Finding | Red | Fix |
|---------|-----|-----|
| 1, 2: a usage Retry-After compared as a time (`reset_read_due`, `login_replaced`) | 97e9104 | bd81d7a (`usage_retry_until`) |
| 3: a reconciled ending, stamped early, was dropped by `load()` after a lost save | 71e2177 | dac15cf (the snapshot's own pending is always rebuilt) |
| 4: flaky `a_second_tick_skips_while_another_holds_the_reset_lock` (a forked child shares the lock's open file) | 841e5a6 | e380007 (`ResetLock` and `KeeperLock` unlock explicitly) |

Finding 5 (surviving mutants) is covered by tests in beee9a9. The 13 mutants
below were re-run, and every one is now killed:
- M1, M4b, M4c, M5, M6, M6b, M10, M11 and M14 (from the review);
- the reverts of fixes 1–4.

## After t57j's delta review of a4b11b0 (FAIL on one MED in 4+5b)

Each finding below landed as a red test, then the fix.

| Finding | Red | Fix |
|---------|-----|-----|
| MED: pass-through read all of stdin before launch, so with a silent stdin agy never started and TERM/INT were ignored. LOW: no process group. LOW: the post-exit drain was unbounded. INFO: document that a re-run repeats side effects. | 1754970 | f7a0f1f (stdin streamed to the first launch, up to 16 MiB kept for a re-run; own process group with TERM, then KILL after 2 s; drain capped at 5 s; README) |
| 5a rulings: a default with its own provider-limit mark is out until its next read is due; an aged login with no refresh token reads as expired. Also pinned: N6 (reset==at) and N9 (only agy goes through agy_out). | a9452f0 | ddfe1ae |
| Item 1: a failing renewal backs off exponentially (×2 per failure, at most 4 h). Also pinned: R2 (FROM_OWNER in renewal_may_ask). | 49eecbd | 5185b1e |
| INFO #5: `reauth --allow-different` is refused while that Codex label has a pending or verifying reset. | afb0585 | c692ce3 |
| INFO #6: a pre-spend reading older than PRE_SPEND_MAX_AGE holds the reset (UsageUnknown). | 6b286d7 | bbb4561 |

02fb02a adds diagnostics to a reset_e2e test that failed once in one
full-suite run under machine load. It passed in every rerun.

## After t57j's review of 4f8f9e8 (PASS, with one cleanup round)

| Finding | Red | Fix |
|---------|-----|-----|
| LOW-1: when stdin is a terminal and only stdout is piped, agy's own process group stopped it on a terminal read (SIGTTIN) | 00a152c | 5c78fe7 (agy gets its own group only when stdin is piped) |
| LOW-2: the "verifying" refusal had no way out | 00a152c | 5c78fe7 (`reset dismiss` ends a verifying reset and journals it as Unverified) |

These mutants were untested and are now pinned:
- 00a152c pins Q1, Q2, Q7 and Q5 (the re-run guards and the group KILL).
- c35cdf3 pins S4, S6 and B2.

The reset_e2e flake t57j reproduced (a tick held on UsageUnknown while the
usage lock is busy) is handled in the test: it re-ticks up to 5 times
(c35cdf3).

A mutation check of S4, S6, B2 and the reverts of LOW-1 and LOW-2: all are
now killed.
