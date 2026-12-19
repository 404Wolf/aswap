# aswap — Repository Agent Instructions

## PERMANENT RULES: ASWAP NEVER TALKS TO AN AI PROVIDER

These are rules 1–3 of [docs/ASWAPD-DESIGN.md](./docs/ASWAPD-DESIGN.md); the spec wins on any detail.

1. **aswap never talks to an AI provider.** No HTTP, no OAuth refresh, no `codex app-server` JSON-RPC (usage, `model/list`, reset redemption), no custom request of any kind, from any crate or test. Provider CLIs make every provider request, including their own token refresh. `src/refresh.rs`, `src/update.rs` and `reqwest` are deleted; no crate may add an HTTP client (`reqwest`, `hyper`, `h2`, `ureq`, `isahc`, `curl`, `attohttpc`, `surf`, `tonic`, ...), shell out to `curl`/`wget`, or open raw TCP/TLS sockets to a provider.
2. **Usage comes from the real TUI.** `aswapd` runs each account's provider TUI (`claude`, `codex`, `agy`) in a PTY, types `/usage` (or the kind's equivalent) and parses the rendered screen. Headless `-p /usage` is out.
3. **One hub.** `aswapd` runs on instantfill-vm. Canonical credentials live there, behind a `TokenStore` trait (Postgres deployed; files for tests). Other machines never refresh and never poll. SSH `aswap sync` goes.

### Until replaced

The current `crates/aswap` still reads usage through headless CLI helpers (`claude_usage.rs`, `agy.rs`) and the Codex app-server (`usage.rs`, `models.rs`, `reset.rs`), and still has SSH sync (`coordination.rs`). They keep working until the phase that replaces them deletes them (docs/ASWAPD-HANDOFF.md). Add no new use of any of them. Tests never run a real provider CLI logged in; real TUIs run only in the real-harness tiers (R0 without login, R1 on the hub).

### Automated Enforcement

The no-HTTP guard, `crates/aswap-testkit/tests/no_http.rs` (in `cargo test`, and so in the Nix `tests` check), fails the build if:

1. `cargo metadata` shows any HTTP-client crate among the normal or build dependencies of `aswap` or `aswapd`, transitively.
2. A shipped source under `crates/*/src` (not `#[cfg(test)]` code) contains an `http(s)://` URL to anthropic.com, claude.ai, claude.com, openai.com, chatgpt.com, google.com or googleapis.com (or a subdomain), or a provider API path.
3. Any source under `crates/*/src` calls `TcpStream::connect` (allowed later only in `aswap-proto`'s hub link) or runs `curl`/`wget`.
4. The built `aswap`/`aswapd` binaries contain `reqwest` or `hyper::`.

The `no-http` Nix check (in `nix flake check`) scans the installed binaries the same way. Never weaken, skip, or bypass this guard.

## Public Repository Safety Rules

This repository is **PUBLIC**:

- Never commit or push credentials, OAuth tokens, cookies, account stores, `auth.json`, `.credentials.json`, real usage captures, real email addresses, or anything from a user's home directory.
- All tests MUST use synthetic fixtures in temporary directories.
- Never leak tokens, cookies, raw provider response bodies, or raw CLI debug logs in errors, logs, JSON output, or tests.
- Run `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `scripts/isolated cargo test --workspace`, and `gitleaks` (or `nix flake check`) before pushing.
