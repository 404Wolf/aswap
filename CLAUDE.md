# aswap — Claude Code Instructions

Read [AGENTS.md](./AGENTS.md) and [DESIGN.md](./DESIGN.md) before making changes.

## PERMANENT RULE: NO DIRECT PROVIDER HTTP USAGE API CALLS

**`aswap` is PERMANENTLY BANNED from directly calling any provider HTTP usage, quota, account, or billing API endpoint** (such as `api.anthropic.com/api/oauth/usage`, `chatgpt.com/backend-api/wham/usage`, or `claude.ai/api/...`).

- **Always query usage through the official provider CLI**:
  - **Claude**: `claude --safe-mode -p /usage --output-format stream-json --verbose --no-session-persistence --strict-mcp-config --no-chrome` in an isolated per-account access-only sandbox (`crates/aswap/src/claude_usage.rs`).
  - **Codex**: `codex app-server --listen stdio://` JSON-RPC `account/rateLimits/read` in an isolated per-account access-only home (`crates/aswap/src/usage.rs`).
  - **Agy**: `agy -p /usage --output-format json` in an isolated per-account access-only sandbox (`crates/aswap/src/agy.rs`).
- **Only `crates/aswap/src/refresh.rs`** may use `reqwest` (strictly for OAuth token refresh to `https://platform.claude.com/v1/oauth/token` and `https://auth.openai.com/oauth/token`).
- **Automated guard**: `crates/aswap/tests/no_direct_http_usage.rs` enforces this rule in `cargo test` and `nix flake check`. Never disable or weaken it.
- **Process hygiene**: every spawned CLI helper must run in an isolated per-account access-only sandbox (never touching the user's live config or refresh tokens), with strict timeouts, `PR_SET_PDEATHSIG`, its own process group, and process-group cleanup on timeout/drop.
- **Public repo safety**: synthetic fixtures only; never log or expose OAuth tokens, cookies, raw provider bodies, or raw CLI debug logs.
