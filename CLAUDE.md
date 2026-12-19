# aswap — Claude Code Instructions

Read [AGENTS.md](./AGENTS.md) and [DESIGN.md](./DESIGN.md) before making changes.

## PERMANENT RULES: ASWAP NEVER TALKS TO AN AI PROVIDER

These are rules 1–3 of [docs/ASWAPD-DESIGN.md](./docs/ASWAPD-DESIGN.md) (the spec wins on any detail).

1. **aswap never talks to an AI provider.** No HTTP, no OAuth refresh, no `codex app-server` JSON-RPC (usage, `model/list`, reset redemption), no custom request of any kind, from any crate or test. Provider CLIs make every provider request, including their own token refresh. There is no HTTP client in the workspace (`reqwest` and `src/refresh.rs` are gone).
2. **Usage comes from the real TUI.** `aswapd` runs each account's provider TUI (`claude`, `codex`, `agy`) in a PTY, types `/usage` (or the kind's equivalent) and parses the rendered screen. Headless `-p /usage` is out.
3. **One hub.** `aswapd` runs on instantfill-vm. Canonical credentials live there, behind a `TokenStore`. Other machines never refresh and never poll. SSH `aswap sync` goes.

- **Until replaced**: the current `crates/aswap` still reads usage through headless CLI helpers and the Codex app-server, and still has SSH sync; those are deleted by the phases that replace them (docs/ASWAPD-HANDOFF.md). Add no new use of any of them.
- **Automated guard**: `crates/aswap-testkit/tests/no_http.rs` (in `cargo test`) and the `no-http` Nix check (in `nix flake check`): no HTTP-client crate in the `aswap`/`aswapd` dependency graph, no provider URL in shipped `crates/*/src`, no `TcpStream::connect` outside `aswap-proto`'s hub link, no `reqwest`/`hyper::` in the binaries. Never disable or weaken it.
- **Process hygiene**: every spawned provider process runs in an isolated per-account home (never the user's live config), with strict timeouts, `PR_SET_PDEATHSIG`, its own process group, and process-group cleanup on timeout/drop. Never run a real provider CLI logged in from tests.
- **Public repo safety**: synthetic fixtures only; never log or expose OAuth tokens, cookies, screens, raw provider output, or raw CLI debug logs.
