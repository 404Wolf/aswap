# M20 implementation handoff

For the agent swarm implementing aswapd. **The spec is
[ASWAPD-DESIGN.md](ASWAPD-DESIGN.md)**: authoritative for every rule,
decision, interface and test. This file gives the order to build it in, what
"done" means per phase, and the working rules. If the two disagree, the
spec wins; report the mismatch.

State on 2026-12-19: design merged (#60, #63; containers and D17–D19 in
this PR). P0 (Cargo workspace skeleton) is open as #62 with the crates
`aswap-core`, `aswap-kinds`, `aswap-pty`, `aswap-proto`, `aswap-store`,
`aswap-testkit`, `aswap`, `aswapd`. Nothing else is started. No open design
questions.

## Read first

| file | why |
|---|---|
| `CLAUDE.md`, `AGENTS.md` | repo rules. Their HTTP rule ("only `src/refresh.rs` may use reqwest") is outdated until P1 rewrites it: spec rule 1 applies now, no provider request of any kind |
| `docs/ASWAPD-DESIGN.md` §1–2 | hard rules and decisions D1–D19 |
| `docs/ASWAPD-DESIGN.md` §3 | crate layout and, per current module, port or rewrite |
| `docs/ASWAPD-DESIGN.md` §12 | feature-parity inventory: every feature's new home; nothing else may disappear |
| `docs/ASWAPD-DESIGN.md` §14, §16 | tests per tier and the phase table |
| `DESIGN.md`, `README.md` | the current system: the behaviour being ported (exact rules for limit evidence, redraw guards, selection, resume) |
| `GOALS.md` M20 | checklist; tick a phase in the PR that completes it; never edit line 1 |
| `docs/agy-deferred-designs.md` | deferred agy ideas; not in M20 scope |

## Working rules

- One PR per phase (split a phase into several PRs freely; never merge two
  phases into one). Branch `m20/p<N>-<slug>` off `origin/main`. Gitea:
  `tea pr create --repo instant-fill/aswap`. Workers never merge; the PM
  merges after review.
- Before pushing: `cargo fmt --check`, `cargo clippy --workspace
  --all-targets -- -D warnings`, `scripts/isolated cargo test --workspace
  --locked`, `nix flake check` (or the checks you can run), gitleaks (the
  commit hook needs it on PATH: work inside `nix develop`).
- Public repo: synthetic fixtures only; never commit or log tokens, emails,
  real screens, real usage or anything from a home directory.
- No provider request from aswap code or tests, ever. Real provider TUIs
  run only in the real-harness tiers (R0 anywhere without login, R1 on the
  hub as `aswapd`).
- No legacy code (rule 6): no old-format readers, shims or dual paths. The
  current `src/` stays working until the phase that replaces it deletes it.
- Deploy freeze: no machine runs the new code until cutover (P18).
- Questions about the design go to the PM (t16tr), who routes them to the
  design reviewer (t16vq) or to Wolf. Only Wolf makes decisions.

## Order

Waves run in sequence; phases inside a wave run in parallel. A phase may
start as soon as its own dependencies (spec §16) are merged.

| wave | phases |
|---|---|
| 0 | P0 workspace skeleton (#62) |
| 1 | P1 delete refresh/reqwest/update.rs + no-HTTP guard · P2 aswap-core · P4 testkit |
| 2 | P3 aswap-pty · P5a/b/c kinds · P6a TokenStore + FileStore · P7a local socket · P20 assign + gate core |
| 3 | P7b Noise hub link · P6b private PgStore · P8 real-harness R0 · P9a aswapd core · P11a supervisor rewrite |
| 4 | P9b aswapd listener/harvest/hosts · P10 agent + enroll + mirror · P12 supervisor handoff |
| 5 | P11b client orders + degraded mode · P21 orchestrator · P13 agent/aswapd handoff · P14 Nix modules, SSH sync removed · P15 aswapd actions · P16 real-harness R1 |
| 6 | P17 end-to-end suite, runbook, docs rewrite |
| 7 | P18 cutover (ops, with Wolf) |
| 8 | P19 delete `aswapd import` (7 days after P18) |

Critical path: P0 → P2 → P3 → P11a → P12 → P13 → P17 → P18.

## Done when

| phase | acceptance (in addition to the spec's text for that phase) |
|---|---|
| P1 | `refresh.rs`, `update.rs`, `reqwest` gone; no-HTTP guard (spec §14) runs in `cargo test` and `nix flake check`; AGENTS.md/CLAUDE.md rule text rewritten to spec rules 1–3 |
| P2 | `select`, `reset::decide`, `keeper::decide` ported with their current tests passing against core types; manifest schema validates; no I/O in the crate |
| P4 | `fake-tui` plays scenarios (screens, input transitions, timers, credential rotation, limit notice, transcript entries, idle, numbered output); `TempHome`/`TempStore`/`TempPg`; structure guards (provider names, 1000-line files) report |
| P3 | harness lifecycle tests against fake-tui: dialogs, wedge timeout, pgroup kill, no zombies, PDEATHSIG and the fork/exec same-thread invariant |
| P5a–c | manifest + `AccountKind` + screen parser + `access_only` per kind; goldens for every parser outcome; `access_only` property test; nothing provider-specific outside `aswap-kinds` |
| P6a | `TokenStore` + `FileStore` pass the shared conformance suite; crypto from #59 with AAD binding |
| P7a | agent-owned `agent.sock`, peer-uid check, exact-protocol `Hello`, push and routed requests, reconnect |
| P20 | `assign` load debit (10, per kind), prefer, threshold, reserved, rejected, model, host policy; gate priority classes and per-kind spacing; property tests from spec §14 tier 1 |
| P7b | Noise_IK via `snow`, enrolled keys only, `Hello`/`Welcome`, keepalive, reconnect + `Resync`; handshake rejection tests |
| P6b | private unix-socket Postgres; schema v1 migrations; `PgStore` passes the conformance suite on `TempPg` |
| P8 | R0 passes for claude, codex, agy at the pinned Nix versions |
| P9a | singleton; one harness per identity; scheduler (interval, floor, refresh-driven); usage stored |
| P11a | event-loop supervisor at fake-tui parity with today's `run --auto` behaviour (limits, resume, redraw guards) |
| P9b | listener on the Tailscale address; host keys and policy (incl. declarative `services.aswapd.hosts`); harvest → `Access` push; `login`, `hosts`, `accounts`, `capture`, `import` |
| P10 | `aswap agent`, `aswap enroll` (key generation on first start or `keyFile`), mirror, view rewrites, outbox; `status`/`list --json` schema 1/`waybar`/`sessions` from the mirror |
| P12 | handoff tests from spec §14 tier 7: two consecutive upgrades, downgrade refusal, exec failure, fallback |
| P11b | launch via `AssignRequest`, `Evidence`/`RunState`, order execution, degraded mode with the flock gate; old headless/RPC/renewal/polling code deleted; structure guards hard-fail |
| P21 | orchestration tier with two `SimHost`s (spec §14 tier 6), including degraded mode and handoff mid-fan-out |
| P13 | agent and aswapd hand off (aswapd keeps its TCP listen fd); HM activation and NixOS reload triggers |
| P14 | SSH sync and its HM options deleted; client HM module (`programs.aswap.hub`) and `nixos-aswapd.nix` |
| P15 | Codex reset (D3), agy keeper (D5), Codex model cache (D4) as aswapd actions, off by default |
| P16 | R1 passes for every manifest and parser on the hub; shadow cross-check script |
| P17 | end-to-end suite green; cutover runbook; DESIGN.md, README.md, AGENTS.md describe the new system only |
| P18 | spec §15 steps 0–6 done with Wolf; rollback window open |
| P19 | `aswapd import` and the cross-check removed |

## Invariants that are easy to break

- Provider names only in `aswap-kinds`; no source file over 1000 lines.
- `access_only` output never carries a refresh-capable field; refresh
  tokens exist only on the hub (store + harness homes).
- Never log or print screens, tokens, emails or raw provider output; error
  classes are fixed codes.
- Exact protocol match on every link and in handoff state; a protocol
  change bumps the number and its schema-fingerprint test.
- The supervisor forks the provider and execs on the same thread.
- Postgres on the hub is unix-socket only; clients never touch it.
- Name the hub `instantfill-vm` (or its address), never the stale tailnet
  node `server`.
- `aswap list --json` schema 1 keeps its fields (the Herdr Usage view reads it).
