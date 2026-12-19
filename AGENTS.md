# aswap — Repository Agent Instructions

## PERMANENT RULE: NO DIRECT PROVIDER HTTP USAGE API CALLS

**`aswap` is PERMANENTLY BANNED from directly calling any provider HTTP usage, quota, account, or billing API endpoint.**

Specifically, `aswap` MUST NEVER make direct HTTP requests (via `reqwest`, `ureq`, `hyper`, `curl`, `wget`, raw TCP/TLS sockets, or any other HTTP client) to provider usage/account endpoints, including but not limited to:

- `https://api.anthropic.com/api/oauth/usage` (or any `/api/oauth/usage` or `api.anthropic.com` endpoint)
- `https://chatgpt.com/backend-api/wham/usage` (or any `chatgpt.com/backend-api/...` endpoint)
- `https://claude.ai/api/...`
- Any undocumented or private provider quota/usage HTTP endpoint

**All provider usage polling MUST go through the official provider CLI instead:**

- **Claude (`Provider::Claude`)**: invoke the official `claude` CLI (`claude --safe-mode -p /usage --output-format stream-json --verbose --no-session-persistence --strict-mcp-config --no-chrome`) inside an isolated per-account access-only sandbox (`crates/aswap/src/claude_usage.rs`).
- **Codex (`Provider::Codex`)**: invoke the official `codex` CLI (`codex app-server --listen stdio://`) JSON-RPC `account/rateLimits/read` inside an isolated per-account access-only home (`crates/aswap/src/usage.rs`).
- **Agy (`Provider::Agy`)**: invoke the official `agy` CLI (`agy -p /usage --output-format json`) inside an isolated per-account access-only sandbox (`crates/aswap/src/agy.rs`).

### Scope of Permitted HTTP Calls in `crates/aswap/src/`

The **ONLY** permitted HTTP client usage in `crates/aswap/src/` is OAuth token refresh in `crates/aswap/src/refresh.rs`, which posts strictly to the two documented OAuth token endpoints (`https://platform.claude.com/v1/oauth/token` and `https://auth.openai.com/oauth/token`) under single-owner refresh locks with pending-sidecar crash recovery. Do **NOT** add `reqwest`, `ureq`, `curl`, `wget`, or any other HTTP client call anywhere else in `crates/aswap/src/`.

### Automated Enforcement

`crates/aswap/tests/no_direct_http_usage.rs` (wired into `cargo test` and `nix flake check`) scans all `.rs` files under `crates/aswap/src/` and fails the build if:

1. Any forbidden provider usage HTTP URL/path appears anywhere in `crates/aswap/src/`.
2. Any HTTP client (`reqwest`, `ureq`, `hyper`, `curl`, `wget`, `TcpStream::connect`) appears outside `crates/aswap/src/refresh.rs`.
3. Any `http://` or `https://` URL appears in `crates/aswap/src/usage.rs` or `crates/aswap/src/claude_usage.rs`, or any unallowlisted URL appears in `crates/aswap/src/refresh.rs`.
4. Any forbidden provider usage URL/path or HTTP client appears in another workspace crate's `src/` (`crates/aswap-*`, `crates/aswapd`).

Never weaken, skip, or bypass this guard.

## Public Repository Safety Rules

This repository is **PUBLIC**:

- Never commit or push credentials, OAuth tokens, cookies, account stores, `auth.json`, `.credentials.json`, real usage captures, real email addresses, or anything from a user's home directory.
- All tests MUST use synthetic fixtures in temporary directories.
- Never leak tokens, cookies, raw provider response bodies, or raw CLI debug logs in errors, logs, JSON output, or tests.
- Run `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `scripts/isolated cargo test --workspace`, and `gitleaks` (or `nix flake check`) before pushing.
