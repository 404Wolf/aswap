# agentswap: one tool to juggle Claude Code and Codex accounts

Project naming note: the crate, binary, CLI, data directory and module namespace are `aswap`; the checkout path and headline stay unchanged.

A Rust port of claude-swap (github.com/realiti4/claude-swap, MIT, © 2026 Onur
Cetinkol; reference checkout: /tmp/claude-1000/-home-wolf-Config-home-manager/8b14e281-91e3-493a-b0fb-70012e093b84/scratchpad/claude-swap),
extended to OpenAI Codex CLI. Tick items (`- [x]`) as they land, with tests.
Never edit the headline (line 1).

## SAFETY RULES (non-negotiable; this repo is PUBLIC)

- Never commit or push credentials, tokens, account stores, auth.json,
  .credentials.json, real usage data, real email addresses, or anything from
  the user's home directory. Tests use synthetic fixtures only.
- Account data lives outside the repo: `$XDG_DATA_HOME/agentswap/` (0700 dir,
  0600 files). Never log secrets; redact tokens in errors and debug output.
- Secret scanning must gate every commit and push: a gitleaks (or equivalent)
  pre-commit and pre-push hook in the repo (installed via the dev shell), plus a
  gitleaks job in CI. Before ANY push, run the scanner over the full history
  and over `git diff origin/main..HEAD` (or the whole tree for the first
  push), and review `git status` and `git ls-files` by eye.
- Don't push until the user's operator (Claude, in the left pane) says so.
  Prepare commits locally; report when ready.

## M0: Understand claude-swap
- [x] Read the reference implementation. Write DESIGN.md: features, where it
  stores data, how it reads 5-hour and weekly usage (endpoints/headers),
  how switching works (credential file swap vs. CLAUDE_CONFIG_DIR), how
  sessions are resumed, the autoswitch thresholds and pacing, parallel sessions.
  Note anything platform-specific (macOS keychain vs. Linux files).

## M1: Core (Rust)
- [x] A provider-agnostic account store with an `Account { provider, label, ... }`
  model, atomic writes, file locking, and 0600 perms.
- [x] Claude provider at feature parity with claude-swap on Linux: add the
  current login, list, switch, remove, usage (5h/weekly) with caching and
  backoff, and autoswitch to the account with the most headroom at a
  threshold (default 90%), resuming the session where claude-swap does.
- [x] Codex provider: profiles via CODEX_HOME (auth.json per account), the same
  commands, and usage from what Codex exposes (rate-limit headers or its
  status/usage output; document what's available). Autoswitch on usage or
  on 429/limit errors.
- [x] Parallel sessions: run `agentswap run claude|codex [--account X] -- args`,
  which launches with that account's isolated config dir, so two accounts
  can be used at once.

## M2: CLI and UX
- [x] `agentswap` with subcommands: add, list, switch, remove, usage, auto
  (on/off/threshold), run, status. Pretty and --json output.
- [x] `agentswap waybar`: a streaming JSON line for a waybar custom module
  (active account per provider plus remaining quota), with no tight polling;
  respect the usage cache and backoff.

## M3: Nix
- [x] Flake: package (crane or buildRustPackage), devShell (with gitleaks and
  hooks installed), checks (cargo test, clippy -D warnings, fmt, gitleaks),
  and homeManagerModules.default (enable, package, autoswitch settings, waybar
  module option). The module must not write into ~/.claude or ~/.codex files
  that Home Manager manages.

## M4: Docs and release
- [x] README with attribution to claude-swap (MIT notice kept), install, usage,
  a security notes section, and a ToS note: using multiple accounts to avoid
  usage limits may be against provider terms; users are responsible.
- [x] LICENSE (MIT) plus a NOTICE crediting claude-swap.

## M5: Per-profile quota visibility
- [x] Verify profile credential/cache isolation and percentage-point parsing with synthetic tests.
- [x] Warn on duplicate captured identity and flag duplicates in list without exposing tokens.
- [x] Show local email/tier, active profile and separate session/weekly/model windows with bars, reset times, NO_COLOR and narrow-terminal support.
- [x] Refresh status through cache/backoff; distinguish cached, stale, unknown and unavailable observations.
- [x] Add synthetic identity, CLI and rendering snapshot coverage.

## M6: Profile rename and automatic continuation
- [x] Rename labels under the store lock with recoverable directory/metadata moves, active selection, cache and history retention; preserve provider-wide auto policy.
- [x] Refuse running profiles, collisions and invalid labels; identify duplicates on remove; support JSON and synthetic rename/recovery tests.
- [x] Send a configurable follow-up only after forced auto switches, with CLI/off and nullable Home Manager settings; test literal argv, off and clean exits.

## M7: One shared provider installation
- [x] Share provider state and histories with per-account auth, protect managed symlinks and merge non-account Claude config under a lock.
- [x] Migrate isolated histories as new files only, retaining originals/collisions privately.
- [x] Forward auto-mode provider arguments, retain options across switches, drop one-shot input and resume the exact tracked session UUID.
- [x] Verify shared layout, migrations, managed files, exact resume argv and cwd with synthetic tests.

## M8: Usage freshness and one refresh owner
- [x] Expose redacted HTTP/RPC/network reasons, cap ordinary backoff at 15m, honor Retry-After and add usage --refresh.
- [x] Fetch after window resets and render stale last-known bars dimmed.
- [x] Refresh OAuth profiles using native provider flows under identity critical sections; persist rotations atomically and feed running aliases access-only credentials.
- [x] Add explicit refresh ownership, access-only SSH sync/cache followers, Home Manager roles and the recommended three-machine setup.
- [x] Cover errors, resets, rotation, alias locking, owner/follower transport and rendering with synthetic tests.

## Questions

## M9: Codex weekly-only plans
- [x] Name Codex windows by duration, preserve their own absolute reset epochs and omit invented session windows.
- [x] Expose RPC credit balance and available reset count; retain unknown automatic reload in JSON when absent.
- [x] Add synthetic weekly-only parsing and terminal snapshots, including conflicting compatibility-window resets.

- [x] Polish terminal credits with rounded, grouped integers and hide unknown reload/zero reset details; preserve JSON precision and update snapshots.

## M10: Diagnosable owner rollout
- [x] Classify SSH/protocol/store failures and safely filter the remote stderr first line, including legacy owners.
- [x] Prevent implicit owner demotion; keep duplicate identities as warned aliases and reject actual label/identity conflicts.
- [x] Test real synthetic transport round trips, role drift, redaction, bounded pipes, timeouts and conflict preflight.


## M11: Concurrent sessions on each account
- [x] Replace exclusive run locks with independent PID/start-time/boot leases, preserving mutation protection and stale-record cleanup.
- [x] Give every run access-only auth and centralize serialized refresh, rotation propagation, cooldowns and stale-write protection.
- [x] Keep busy accounts eligible for atomic auto decisions and isolate each session's switches/process lifecycle.
- [x] Test many concurrent plain/auto runs, busy-target failover, killed supervisors, PID/boot cleanup and concurrent refresh attempts; retain credits polish.

## M12: Prefer the soonest weekly reset
- [x] Add a persisted `prefer` policy (`headroom` default, `weekly-reset`) with `aswap auto <p> prefer` and a Home Manager option.
- [x] Rank eligible accounts by soonest account-wide weekly reset; launches and the monitor move to a strictly sooner reset without interrupting running sessions.
- [x] Test ranking, threshold eligibility, launch moves, unknown and passed resets with synthetic fixtures.
- [x] Honor `ASWAP_CLAUDE_BIN`/`ASWAP_CODEX_BIN` for the real provider binary so PATH wrappers can call `aswap run --auto`.

## M13: Readable status
- [x] Group status/list by provider under its auto policy; aligned window bars, whole percents, human ages and "not started" sessions.
- [x] Explain failures in plain words with the exact re-add command for expired logins; collapse long-broken logins to a last-known line.
- [x] Word-wrap with indents at any width; list rows lead with quota and move identity below when it does not fit.
- [x] Share a fresh alias observation instead of polling the provider once per duplicate label.
- [x] Refresh snapshots and assertions for the new layout.

## M14: Unambiguous quota status
- [x] Label percentages as used, show check freshness, and mark expired or stale observations as unknown availability.
- [x] Explain that the selected default does not identify the account of every running agent; verify narrow layouts and expired-window rendering.
- [x] Show each account's next future quota reset with countdown and UTC timestamp; sort each provider by that reset with unknown times last, and test session-versus-weekly and expired windows.

## M15: Expired login failover and session identity
- [x] Recognize explicit expired-login errors separately from quota exhaustion, exclude rejected auth and preserve exact conversation resume.
- [x] Show actual account labels at launch/switch and expose local terminal/PID/account mappings with `aswap sessions`.
- [x] Document owner-side interactive login renewal and verify expired-login switching with synthetic provider processes.

## M16: Consistent SQLite state migration
- [x] Use validated, bounded SQLite online backups for live database copies; omit transient sidecars and preserve originals on failure.
- [x] Test committed WAL content, managed snapshots, sidecar exclusion and rejection of corrupt databases before publication.

## M17: Model-compatible Codex account selection
- [x] Resolve the requested model from CLI/config and preserve it across exact-session resumes.
- [x] Verify each switch target using its account-scoped paginated catalog, skipping unknown/unsupported targets and explaining when none fit.
- [x] Handle explicit model rejection without marking quota exhausted; test incompatible/unknown catalogs, config/profiles, CLI flags and exact-session preservation.

## M18: Durable session recovery and strict sync imports
- [x] Preserve known Claude session identity across shared history writes, and verify exact resume arguments before stopping a running provider.
- [x] Keep active tools running through quota polling; recognize explicit provider failures and bound failover by excluding rejected accounts and identity aliases for the run.
- [x] Add a per-machine declarative sync import allowlist and denylist with exact provider/label keys, deny precedence, strict validation and packet-by-packet reload for polling and streaming.
- [x] Refuse imports when excluded local profiles already exist; preserve their credentials, metadata and running sessions for explicit guarded cleanup, and document that busy excluded profiles leave machine compliance unmet.
- [x] Verify combined recovery and policy behavior with synthetic tests, formatting, Clippy, Home Manager checks and secret scans.
- [ ] Deploy the combined build and verify each machine's declared policy and existing-profile cleanup through the coordinated rollout.

## M19: Opt-in Codex usage-limit resets and reset-aware selection
- [x] Establish from the codex-cli 0.167.1 source how "Redeem reset" works (earned, expiring credits; one redemption resets the 5-hour and weekly windows together) and redeem with the same app-server request, never by driving the TUI.
- [x] Add `aswap auto codex reset off|dry-run|on` (default off) with a Home Manager option, shown in `list`/`status` text and JSON; old state loads as off.
- [x] Decide in a pure core: redeem only when every Codex account is out of weekly usage, on the account whose weekly window resets farthest away (then soonest credit expiry, then label); unknown usage, no credit, money wording, cooldown or a halt mean no reset.
- [x] Redeem behind a port: persist the idempotency key first, re-read usage before and after, retry with backoff then give up until the next window, refuse and halt on payment wording, never on followers; record a capped log.
- [x] Verify every selection path ranks by the soonest weekly reset for both providers, and expose `limit_blocked`/`blocked_until` in `aswap sessions --json`.

## M20: aswapd hub, fleet switching, TUI usage reading, hot updates and a modular core (docs/ASWAPD-DESIGN.md)
- [x] Write the target design (rev 2): crates, per-module port/rewrite, manifests and traits, TokenStore + Postgres schema with per-host roles and sealing, aswapd, Postgres data plane + Unix-socket control plane, hot handoff, tests incl. real TUIs, cutover and phased plan.
- [x] Revision 3: fleet switch orchestration by aswapd, Noise hub link with private Postgres, feature-parity inventory.
- [x] P0: Cargo workspace skeleton with the current crate moved unchanged.
- [x] P1: Delete OAuth refresh, reqwest and the self-updater; add the no-HTTP guard; rewrite the AGENTS/CLAUDE rule.
- [ ] P2: aswap-core: pure types, Screen, manifest schema, single-run selection, reset and keeper rules.
- [ ] P3: aswap-pty: PTY, process hygiene, vt100 screens, step driver and harness kinds.
- [ ] P4: aswap-testkit: scripted fake provider TUI, temp homes/stores/Postgres, structure guards.
- [ ] P5: Claude, Codex and agy account kinds: manifests, screen parsers, access-only transforms, synthetic golden screens.
- [ ] P6: TokenStore with FileStore and a private unix-socket PgStore: encryption at rest, migrations, NixOS Postgres.
- [ ] P7: aswap-proto: agent-owned local Unix socket (peer uid checks) and the agent-to-aswapd hub link over TCP + Noise_IK with per-host keys; one frame codec, exact protocol.
- [ ] P8: Real-harness tier R0: pinned claude/codex/agy TUIs without login in isolated homes.
- [ ] P9: aswapd: singleton, persistent TUI harnesses, usage and refresh-driven polls, token harvesting, hub listener with host keys and policies, login/hosts/import.
- [ ] P10: `aswap agent` and `aswap enroll`: hub link to aswapd, mirror, view rewrites, outbox; status/list/waybar from the mirror.
- [ ] P11: Rewrite the run supervisor as a single-thread event loop on kind traits that executes switch orders, with a degraded local mode; delete headless/RPC usage, agy renewal and per-store polling.
- [ ] P12: Hot handoff: supervisor re-exec in place with serialized state, probe, dry decode and fallback; two-upgrade and downgrade-refusal tests.
- [ ] P13: Handoff for the agent and aswapd, `aswap upgrade`, Home Manager activation and NixOS reload triggers.
- [ ] P14: Remove SSH sync and its Home Manager options; ship client and hub Nix modules.
- [ ] P15: aswapd actions: Codex reset via the TUI, agy keeper, Codex model cache harvest.
- [ ] P16: Real-harness tier R1 on the hub with real logins, and the shadow cross-check; every manifest and parser passes.
- [ ] P17: End-to-end multi-host suite, cutover runbook, DESIGN/README/AGENTS rewrite.
- [ ] P18: Cut over on instantfill-vm from the SSH owner to aswapd and decommission the old owner.
- [ ] P19: Delete `aswapd import` and the shadow cross-check after the rollback window.
- [ ] P20: Orchestration core: fleet `assign` with load spreading and the gate queue with per-kind spacing.
- [ ] P21: aswapd orchestrator: session registry, evidence confirmation, account blocks, paced fan-out through the fleet gate, proactive moves, degraded-mode reconciliation; two-host orchestration tests.
