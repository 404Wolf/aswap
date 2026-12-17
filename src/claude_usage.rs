//! Claude Code CLI usage polling (`/usage` in an isolated per-account sandbox).
//!
//! `aswap` never calls Anthropic's usage HTTP API directly. Every Claude usage
//! read invokes the official `claude` CLI in zero-turn print mode inside a
//! disposable, access-only sandbox directory and parses either the CLI's
//! structured `usage_report.rate_limits.limits` twin or its rendered `/usage`
//! text output.

use crate::{
    provider::Provider,
    store,
    usage::{Failure, Usage, Window},
};
use chrono::{Datelike, NaiveDate, NaiveDateTime, TimeZone, Utc};
use serde_json::{Value, json};
use std::{
    io::{Read, Seek, SeekFrom},
    os::unix::{fs::OpenOptionsExt, process::CommandExt},
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

/// Maximum wall-clock wait for a single `claude -p /usage` invocation.
const CLAUDE_CLI_TIMEOUT: Duration = Duration::from_secs(15);
/// Maximum bytes accepted from the CLI's stdout or sandbox debug log.
const MAX_CAPTURE_BYTES: u64 = 1024 * 1024;
/// Threshold above which numeric Unix timestamps are treated as milliseconds.
const EPOCH_MILLIS_THRESHOLD: u64 = 10_000_000_000;
/// Upper bound for plausible epoch timestamps (year 2100 in seconds).
const MAX_PLAUSIBLE_EPOCH_SECS: u64 = 4_102_444_800;

/// Isolated XDG and temporary directories created inside the disposable sandbox.
const SANDBOX_DIRS: [(&str, &str); 6] = [
    ("XDG_CONFIG_HOME", ".config"),
    ("XDG_DATA_HOME", ".local/share"),
    ("XDG_CACHE_HOME", ".cache"),
    ("XDG_STATE_HOME", ".local/state"),
    ("XDG_RUNTIME_DIR", "run"),
    ("TMPDIR", "tmp"),
];

/// Owns a spawned child placed in its own session/process group (`pgid == pid`).
///
/// Uses non-reaping `waitid(..., WNOHANG | WNOWAIT)` so that even after the
/// leader exits normally, its zombie PID/PGID remains pinned while we send
/// `SIGKILL` to `-pgid` (reaping any lingering background grandchildren without
/// a PID-reuse race), and only then reaps the leader with `child.wait()`.
struct ProcessGroup {
    child: Child,
    reaped: bool,
}

impl ProcessGroup {
    fn new(child: Child) -> Self {
        Self {
            child,
            reaped: false,
        }
    }

    fn kill_pgid(&self) {
        if self.reaped {
            return;
        }
        let pid = self.child.id();
        if let Ok(pgid) = libc::pid_t::try_from(pid)
            && pgid > 0
        {
            // SAFETY: `self.child` has not been reaped yet, so its PID/PGID
            // (created by `setsid()` in `pre_exec`) cannot have been recycled.
            unsafe {
                let _ = libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }

    /// Check whether the leader has exited without reaping it first. If it has
    /// exited, sweep the rest of its process group with `SIGKILL` while the
    /// zombie still pins `pgid`, then reap the leader and return its status.
    fn poll_exited(&mut self) -> std::io::Result<Option<ExitStatus>> {
        if self.reaped {
            return Ok(None);
        }
        let pid = libc::id_t::from(self.child.id());
        // SAFETY: `siginfo_t` is POD and zero-initialized before `waitid`.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `pid` is our unreaped child; `WNOWAIT` inspects exit state
        // without reaping so `pgid` cannot be recycled before `kill_pgid()`.
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                pid,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                return Ok(None);
            }
            return Err(err);
        }
        // SAFETY: `si_pid()` is valid after `waitid` succeeds; 0 means still running.
        let exited_pid = unsafe { info.si_pid() };
        if exited_pid == 0 {
            return Ok(None);
        }
        // Leader is a zombie (PGID pinned): terminate any surviving grandchildren
        // in the process group before reaping the leader.
        self.kill_pgid();
        let status = self.child.wait()?;
        self.reaped = true;
        Ok(Some(status))
    }

    fn kill_and_reap(&mut self) {
        if self.reaped {
            return;
        }
        self.kill_pgid();
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.reaped = true;
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

/// Fetch Claude usage for `profile` by invoking the official `claude` CLI in an
/// isolated access-only sandbox. Never leaks tokens, stdout, or debug logs.
pub(crate) fn fetch_claude(profile: &Path) -> std::result::Result<Usage, Failure> {
    fetch_claude_with_options(profile, None, CLAUDE_CLI_TIMEOUT, crate::now())
}

/// Internal entry point with injectable CLI binary, timeout, and clock (for tests).
pub(crate) fn fetch_claude_with_options(
    profile: &Path,
    program: Option<&Path>,
    timeout: Duration,
    at: u64,
) -> std::result::Result<Usage, Failure> {
    let auth: Value = store::json_read(&profile.join(Provider::Claude.auth_file()))
        .map_err(|_| Failure::unavailable())?;
    let has_token = auth
        .pointer("/claudeAiOauth/accessToken")
        .and_then(Value::as_str)
        .is_some_and(|t| !t.is_empty());
    if !has_token {
        return Err(Failure::unavailable());
    }

    fn setup_failed<E>(_: E) -> Failure {
        Failure::new("claude-usage-setup-failed")
    }
    let temporary = tempfile::tempdir().map_err(setup_failed)?;
    let root = temporary.path();
    let claude_dir = root.join(".claude");
    store::private_dir(&claude_dir).map_err(setup_failed)?;
    for (_, subdir) in SANDBOX_DIRS {
        store::private_dir(&root.join(subdir)).map_err(setup_failed)?;
    }

    // Write strictly the access-only `claudeAiOauth` object (excluding refresh
    // tokens and any unrelated top-level credentials such as `mcpOAuth`).
    let stripped = crate::refresh::access_only(Provider::Claude, &auth);
    let access_only = json!({
        "claudeAiOauth": stripped["claudeAiOauth"].clone()
    });
    store::json_write(&claude_dir.join(Provider::Claude.auth_file()), &access_only)
        .map_err(setup_failed)?;

    // Minimal config skipping onboarding/trust prompts; copy only `oauthAccount`
    // metadata if present in the profile so subscription/org tier is known.
    let mut cfg = json!({
        "hasCompletedOnboarding": true,
        "projects": {
            root.to_string_lossy().as_ref(): {
                "hasTrustDialogAccepted": true
            }
        }
    });
    let profile_cfg_path = profile.join(".claude.json");
    if profile_cfg_path.is_file()
        && let Ok(profile_cfg) = store::json_read::<Value>(&profile_cfg_path)
        && let Some(oauth_account) = profile_cfg.get("oauthAccount")
    {
        cfg["oauthAccount"] = oauth_account.clone();
    }
    store::json_write(&claude_dir.join(".claude.json"), &cfg).map_err(setup_failed)?;

    let debug_path = root.join("tmp").join("claude-usage-debug.log");
    let mut command = sandboxed_command(root, &claude_dir, &debug_path, program);
    let (stdout, exit_ok) = run_bounded(&mut command, root, timeout)?;
    let debug_bytes = read_bounded_tail(&debug_path, MAX_CAPTURE_BYTES).unwrap_or_default();

    match parse_claude_cli_output(&stdout, at) {
        Ok(usage) => Ok(usage),
        Err(parse_err) => Err(classify_claude_failure(
            &stdout,
            &debug_bytes,
            exit_ok,
            parse_err,
        )),
    }
}

fn sandboxed_command(
    root: &Path,
    claude_dir: &Path,
    debug_path: &Path,
    pinned: Option<&Path>,
) -> Command {
    let mut command = Provider::Claude.command_with_bin(claude_dir, pinned);
    let program = command.get_program().to_owned();

    // Start from an empty environment so user shell overrides (API keys,
    // custom base URLs, CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC, etc.) cannot
    // affect account isolation or suppress `/usage`.
    command
        .env_clear()
        .current_dir(root)
        .env("HOME", root)
        .env("CLAUDE_CONFIG_DIR", claude_dir)
        .env("ASWAP_CLAUDE_BIN", &program)
        .env("CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG", "1")
        .env("CLAUDE_SYSTEMD_SCOPE", "1")
        .env("AGENT_MCP", "lean")
        .env("TZ", "UTC");

    for key in ["PATH", "SSL_CERT_FILE", "SSL_CERT_DIR", "NIX_SSL_CERT_FILE"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    for (key, subdir) in SANDBOX_DIRS {
        command.env(key, root.join(subdir));
    }

    command.args([
        "--safe-mode",
        "-p",
        "/usage",
        "--output-format",
        "stream-json",
        "--verbose",
        "--no-session-persistence",
        "--strict-mcp-config",
        "--no-chrome",
        "--debug-file",
    ]);
    command.arg(debug_path);

    let parent = unsafe { libc::getpid() };
    // SAFETY: `setsid`, `prctl`, `getppid`, `umask`, and `_exit` are all
    // async-signal-safe; no heap allocations happen inside `pre_exec`.
    unsafe {
        command.pre_exec(move || {
            libc::umask(0o077);
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            // On macOS, abrupt parent death after this hook can leave the CLI running.
            #[cfg(target_os = "linux")]
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                libc::_exit(1);
            }
            Ok(())
        });
    }

    command
}

fn run_bounded(
    command: &mut Command,
    root: &Path,
    timeout: Duration,
) -> std::result::Result<(Vec<u8>, bool), Failure> {
    let output_failed = |_| Failure::new("claude-usage-output-failed");
    let mut output = tempfile::tempfile_in(root).map_err(output_failed)?;
    let stdout_file = output.try_clone().map_err(output_failed)?;

    let mut group = ProcessGroup::new(
        command
            .stdin(Stdio::null())
            .stdout(stdout_file)
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| Failure::new("claude-cli-start-failed"))?,
    );

    let deadline = Instant::now() + timeout;
    let status = loop {
        match group.poll_exited() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() >= deadline => {
                group.kill_and_reap();
                break Err(Failure::new("claude-cli-timeout"));
            }
            Ok(None) => {}
            Err(_) => {
                group.kill_and_reap();
                break Err(Failure::new("claude-cli-failed"));
            }
        }
        match output.metadata() {
            Ok(meta) if meta.len() <= MAX_CAPTURE_BYTES => {}
            _ => {
                group.kill_and_reap();
                break Err(Failure::new("claude-usage-output-failed"));
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    let exit_ok = status?.success();
    output.rewind().map_err(output_failed)?;
    let mut bytes = Vec::new();
    output
        .take(MAX_CAPTURE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(output_failed)?;
    if bytes.len() as u64 > MAX_CAPTURE_BYTES {
        return Err(Failure::new("claude-usage-output-failed"));
    }
    Ok((bytes, exit_ok))
}

/// Read up to the last `limit` bytes of a regular file without following
/// symlinks or blocking on a FIFO.
fn read_bounded_tail(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    if meta.len() > limit {
        file.seek(SeekFrom::Start(meta.len() - limit)).ok()?;
    }
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// Parse stdout from `claude -p /usage` (NDJSON `stream-json` with structured
/// `usage_report`, single-object `--output-format json`, or plain/ANSI text).
pub fn parse_claude_cli_output(stdout: &[u8], now: u64) -> std::result::Result<Usage, Failure> {
    let text =
        std::str::from_utf8(stdout).map_err(|_| Failure::new("claude-usage-invalid-response"))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(Failure::new("claude-usage-invalid-response"));
    }

    let mut saw_json = false;
    let mut saw_nonzero_turns = false;
    let mut saw_explicit_empty_limits = false;
    let mut saw_rate_limits_null = false;
    let mut structured_result: Option<std::result::Result<Usage, Failure>> = None;
    let mut fallback_texts: Vec<String> = Vec::new();

    for line in trimmed.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if !value.is_object() {
            continue;
        }
        saw_json = true;

        if value.get("type").and_then(Value::as_str) == Some("result") {
            if value
                .get("num_turns")
                .and_then(Value::as_u64)
                .is_some_and(|n| n > 0)
            {
                saw_nonzero_turns = true;
            }
            if let Some(res) = value.get("result").and_then(Value::as_str) {
                fallback_texts.push(res.to_owned());
            }
        }

        if let Some(report) = value.get("usage_report").filter(|v| v.is_object()) {
            match report.get("rate_limits") {
                Some(Value::Null) => saw_rate_limits_null = true,
                Some(rate_limits) if rate_limits.is_object() => {
                    if let Some(limits) = rate_limits.get("limits").and_then(Value::as_array) {
                        if limits.is_empty() {
                            saw_explicit_empty_limits = true;
                        } else if structured_result.is_none() {
                            structured_result = Some(parse_structured_limits(limits));
                        }
                    }
                }
                _ => {}
            }
        }

        // Also support top-level structured `rate_limits` or legacy Claude keys
        // if an invocation ever returns a direct JSON object.
        if structured_result.is_none()
            && let Some(limits) = value
                .pointer("/rate_limits/limits")
                .and_then(Value::as_array)
        {
            if limits.is_empty() {
                saw_explicit_empty_limits = true;
            } else {
                structured_result = Some(parse_structured_limits(limits));
            }
        }
        if structured_result.is_none()
            && (value.get("five_hour").is_some() || value.get("seven_day").is_some())
        {
            structured_result = Some(
                crate::usage::parse_claude(&value)
                    .map_err(|_| Failure::new("claude-usage-invalid-response")),
            );
        }

        if value
            .pointer("/local_command_run/command")
            .and_then(Value::as_str)
            == Some("usage")
            && let Some(content) = value.pointer("/message/content").and_then(Value::as_array)
        {
            for item in content {
                if let Some(t) = item.get("text").and_then(Value::as_str) {
                    fallback_texts.push(t.to_owned());
                }
            }
        }

        // Older Claude Code builds emit local slash-command output inside a
        // `type: "user"` message wrapped in `<local-command-stdout>...</local-command-stdout>`.
        if value.get("type").and_then(Value::as_str) == Some("user") {
            if let Some(s) = value.pointer("/message/content").and_then(Value::as_str)
                && s.contains("<local-command-stdout>")
            {
                fallback_texts.push(s.to_owned());
            } else if let Some(arr) = value.pointer("/message/content").and_then(Value::as_array) {
                for item in arr {
                    if let Some(t) = item.get("text").and_then(Value::as_str)
                        && t.contains("<local-command-stdout>")
                    {
                        fallback_texts.push(t.to_owned());
                    }
                }
            }
        }
    }

    // Enforce the zero-turn invariant across the entire stream before returning
    // any parsed usage (even if `usage_report` appeared before `result`).
    if saw_nonzero_turns {
        return Err(Failure::new("claude-usage-invalid-response"));
    }

    if let Some(result) = structured_result {
        return result;
    }

    // Try text fallback from JSON `result` / `message.content` strings first.
    for candidate in &fallback_texts {
        if let Ok(usage) = parse_claude_usage_text(candidate, now) {
            return Ok(usage);
        }
    }

    if saw_json {
        if saw_explicit_empty_limits {
            return Err(Failure::new("claude-usage-no-windows"));
        }
        if saw_rate_limits_null {
            return Err(Failure::new("claude-usage-unavailable"));
        }
        return Err(Failure::new("claude-usage-no-windows"));
    }

    // Not JSON: parse directly as plain/ANSI CLI `/usage` text.
    parse_claude_usage_text(trimmed, now)
}

fn parse_structured_limits(limits: &[Value]) -> std::result::Result<Usage, Failure> {
    let invalid = || Failure::new("claude-usage-invalid-response");
    let mut windows = Vec::new();
    let mut seen = std::collections::BTreeSet::new();

    for row in limits {
        let obj = row.as_object().ok_or_else(invalid)?;
        let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("");
        let group = obj.get("group").and_then(Value::as_str).unwrap_or("");

        let (name, duration_minutes) = match kind {
            "session" | "five_hour" => ("five_hour".to_owned(), Some(300)),
            "weekly_all" | "seven_day" => ("seven_day".to_owned(), Some(10080)),
            "seven_day_sonnet" => ("seven_day_sonnet".to_owned(), Some(10080)),
            "seven_day_opus" => ("seven_day_opus".to_owned(), Some(10080)),
            "weekly_scoped" => {
                // Skip surface-scoped rows (e.g. web-only / cowork-only) so they
                // neither collide with nor mask general model weekly windows.
                if !row.pointer("/scope/surface").is_none_or(Value::is_null) {
                    continue;
                }
                let Some(model) = row
                    .pointer("/scope/model/display_name")
                    .and_then(Value::as_str)
                    .and_then(normalize_model_slug)
                else {
                    continue;
                };
                (format!("seven_day_{model}"), Some(10080))
            }
            _ => match group {
                "session" if row.get("scope").is_none_or(Value::is_null) => {
                    ("five_hour".to_owned(), Some(300))
                }
                "weekly" if row.get("scope").is_none_or(Value::is_null) => {
                    ("seven_day".to_owned(), Some(10080))
                }
                _ => continue,
            },
        };

        let percent = obj
            .get("percent")
            .or_else(|| obj.get("utilization"))
            .and_then(Value::as_f64)
            .filter(|p| p.is_finite() && (0.0..=100.0).contains(p))
            .ok_or_else(invalid)?;

        let resets_at = match obj.get("resets_at") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if s.is_empty() => None,
            Some(Value::String(s)) => Some(
                chrono::DateTime::parse_from_rfc3339(s)
                    .ok()
                    .and_then(|d| u64::try_from(d.timestamp()).ok())
                    .ok_or_else(invalid)?,
            ),
            Some(Value::Number(n)) => {
                let raw = n.as_u64().ok_or_else(invalid)?;
                let secs = if raw >= EPOCH_MILLIS_THRESHOLD {
                    raw / 1000
                } else {
                    raw
                };
                if secs > MAX_PLAUSIBLE_EPOCH_SECS {
                    return Err(invalid());
                }
                Some(secs)
            }
            Some(_) => return Err(invalid()),
        };

        if !seen.insert(name.clone()) {
            return Err(invalid());
        }
        windows.push(Window {
            name,
            used_percent: percent,
            resets_at,
            duration_minutes,
            codex_slot: None,
        });
    }

    if windows.is_empty() {
        return Err(Failure::new("claude-usage-no-windows"));
    }

    Ok(Usage {
        windows,
        ..Default::default()
    })
}

/// Normalize a model display label such as `"Sonnet only"`, `"Opus"`, or
/// `"Fable"` into a safe ASCII slug (`"sonnet"`, `"opus"`, `"fable"`).
fn normalize_model_slug(raw: &str) -> Option<String> {
    let mut s = raw.trim().to_ascii_lowercase();
    if let Some(stripped) = s.strip_suffix(" only") {
        s = stripped.trim().to_owned();
    }
    if s.is_empty() || s == "all" || s == "all models" {
        return None;
    }
    let mut slug = String::new();
    let mut prev_sep = false;
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
            prev_sep = false;
        } else if !slug.is_empty() && !prev_sep {
            slug.push('_');
            prev_sep = true;
        }
    }
    let slug = slug.trim_matches('_').to_owned();
    if slug.is_empty() || slug.len() > 32 {
        return None;
    }
    Some(slug)
}

/// Strip ANSI escape sequences from terminal/CLI output while converting
/// cursor-forward (`CSI n C`) sequences to spaces so Ink TUI output preserves
/// word boundaries. Always preserves UTF-8 char boundaries on malformed input.
pub fn strip_ansi(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                b'[' => {
                    // CSI sequence: parameters 0x30-0x3f, intermediates 0x20-0x2f, final 0x40-0x7e.
                    i += 1;
                    let param_start = i;
                    while i < bytes.len() && bytes[i] < 0x80 && !(0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() && (0x40..=0x7e).contains(&bytes[i]) {
                        let final_byte = bytes[i];
                        if final_byte == b'C' {
                            let count = std::str::from_utf8(&bytes[param_start..i])
                                .ok()
                                .and_then(|p| p.parse::<usize>().ok())
                                .unwrap_or(1)
                                .min(8);
                            for _ in 0..count {
                                out.push(' ');
                            }
                        }
                        i += 1;
                    }
                }
                b']' => {
                    // OSC sequence terminated by BEL (0x07) or ST (`ESC \`).
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        let ch_len = input[i..].chars().next().map_or(1, char::len_utf8);
                        i += ch_len;
                    }
                }
                b if b < 0x80 => {
                    // 2-byte ASCII ESC sequence.
                    i += 1;
                }
                _ => {
                    // Malformed ESC followed by a multi-byte UTF-8 character:
                    // drop only the ESC byte so `i` stays on a char boundary.
                }
            }
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        if ch != '\r' {
            out.push(ch);
        }
        i += ch.len_utf8();
    }
    out
}

/// Strip `<local-command-stdout>` / `</local-command-stdout>` tags emitted by
/// older Claude Code local-command wrappers.
fn strip_local_command_tags(text: &str) -> String {
    text.replace("<local-command-stdout>", "")
        .replace("</local-command-stdout>", "")
}

/// Parse plain or ANSI-escaped `/usage` text output from Claude Code.
///
/// Supports both:
/// - Single-line print format: `Current week (all models): 99% used · resets Dec 15, 1:59pm (UTC)`
/// - Multi-line TUI format:
///   `Current session`
///   `████████░░░░ 42% used`
///   `Resets in 2h 15m`
pub fn parse_claude_usage_text(raw: &str, now: u64) -> std::result::Result<Usage, Failure> {
    let cleaned = strip_local_command_tags(&strip_ansi(raw));
    let mut windows: Vec<Window> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();

    #[derive(Clone)]
    struct Pending {
        name: String,
        duration_minutes: Option<u64>,
        used_percent: Option<f64>,
        resets_at: Option<u64>,
    }

    let mut current: Option<Pending> = None;
    let flush = |pending: &mut Option<Pending>,
                 windows: &mut Vec<Window>,
                 seen: &mut std::collections::BTreeSet<String>| {
        if let Some(p) = pending.take()
            && let Some(used_percent) = p.used_percent
            && seen.insert(p.name.clone())
        {
            windows.push(Window {
                name: p.name,
                used_percent,
                resets_at: p.resets_at,
                duration_minutes: p.duration_minutes,
                codex_slot: None,
            });
        }
    };

    for raw_line in cleaned.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();

        // Stop collecting into a window once a non-rate-limit section starts.
        if is_ignored_section_header(&lower) {
            flush(&mut current, &mut windows, &mut seen);
            continue;
        }

        // Check for a window header (either `Header: rest` or standalone `Header`).
        if let Some((name, duration_minutes, rest)) = parse_window_header(line) {
            flush(&mut current, &mut windows, &mut seen);
            let mut pending = Pending {
                name,
                duration_minutes,
                used_percent: None,
                resets_at: None,
            };
            if let Some(rest) = rest {
                pending.used_percent = extract_used_percent(rest);
                pending.resets_at = extract_reset_from_line(rest, now);
            }
            current = Some(pending);
            continue;
        }

        if let Some(pending) = current.as_mut() {
            if pending.used_percent.is_none()
                && let Some(pct) = extract_used_percent(line)
            {
                pending.used_percent = Some(pct);
            }
            if pending.resets_at.is_none()
                && let Some(ts) = extract_reset_from_line(line, now)
            {
                pending.resets_at = Some(ts);
            }
        }
    }
    flush(&mut current, &mut windows, &mut seen);

    if windows.is_empty() {
        return Err(Failure::new("claude-usage-no-windows"));
    }

    Ok(Usage {
        windows,
        ..Default::default()
    })
}

fn is_ignored_section_header(lower: &str) -> bool {
    lower.starts_with("extra usage")
        || lower.starts_with("usage credits")
        || lower.starts_with("spend limit")
        || lower.starts_with("spend (utc)")
        || lower.starts_with("claude code and cowork credit")
        || lower.starts_with("what's contributing to your usage")
        || lower.starts_with("estimated cost:")
        || lower == "credit"
}

fn parse_window_header(line: &str) -> Option<(String, Option<u64>, Option<&str>)> {
    let (head, rest) = match line.find(':') {
        Some(idx) => (line[..idx].trim(), Some(line[idx + 1..].trim())),
        None => (line.trim(), None),
    };
    let lower = head.to_ascii_lowercase();

    if matches!(
        lower.as_str(),
        "current session" | "session (5h)" | "5-hour session" | "5h session"
    ) {
        return Some(("five_hour".to_owned(), Some(300), rest));
    }

    if matches!(
        lower.as_str(),
        "current week (all models)" | "current week" | "weekly (all models)" | "current week (all)"
    ) {
        return Some(("seven_day".to_owned(), Some(10080), rest));
    }

    // `Current week (<model>)` or `Weekly (<model>)`.
    for prefix in ["current week (", "weekly ("] {
        if let Some(inner) = lower.strip_prefix(prefix).and_then(|s| s.strip_suffix(')')) {
            let inner = inner.trim();
            if inner == "all models" || inner == "all" {
                return Some(("seven_day".to_owned(), Some(10080), rest));
            }
            if let Some(slug) = normalize_model_slug(inner) {
                return Some((format!("seven_day_{slug}"), Some(10080), rest));
            }
        }
    }

    None
}

fn extract_used_percent(text: &str) -> Option<f64> {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find('%') {
        let pct_idx = pos + rel;
        // Scan backwards across digits and at most one decimal point.
        let mut num_start = pct_idx;
        let mut saw_dot = false;
        while num_start > 0 {
            let b = bytes[num_start - 1];
            if b.is_ascii_digit() {
                num_start -= 1;
            } else if b == b'.' && !saw_dot {
                saw_dot = true;
                num_start -= 1;
            } else {
                break;
            }
        }
        if num_start < pct_idx {
            // Reject negative numbers like `-5%`.
            let negative = num_start > 0 && bytes[num_start - 1] == b'-';
            let after = lower[pct_idx + 1..].trim_start();
            if !negative
                && let Ok(val) = lower[num_start..pct_idx].parse::<f64>()
                && val.is_finite()
                && (0.0..=100.0).contains(&val)
            {
                if after.starts_with("used") {
                    return Some(val);
                }
                if after.starts_with("left") || after.starts_with("remaining") {
                    return Some((100.0 - val).clamp(0.0, 100.0));
                }
            }
        }
        pos = pct_idx + 1;
    }
    None
}

fn extract_reset_from_line(line: &str, now: u64) -> Option<u64> {
    let lower = line.to_ascii_lowercase();
    let idx = lower.find("resets ")?;
    let after = line[idx + "resets ".len()..].trim();
    // Trim trailing separator segments like `· something` if any follow.
    let spec = after.split('·').next().unwrap_or(after).trim();
    parse_reset_spec(spec, now)
}

/// Parse a reset timestamp specification:
/// - ISO 8601 / RFC 3339 (`2099-01-05T13:59:59Z`)
/// - Relative duration (`in 2h 15m`, `in 45m`, `in 3d 4h`, `in 2 hours 15 minutes`)
/// - Absolute time or date+time (`3pm (UTC)`, `Dec 15, 1:59pm (America/New_York)`,
///   `Dec 15 at 2pm (UTC)`, `Dec 15, 2099, 8:59am (America/New_York)`)
pub fn parse_reset_spec(spec: &str, now: u64) -> Option<u64> {
    let spec = spec.trim().trim_end_matches('.');
    if spec.is_empty() {
        return None;
    }

    // 1. ISO 8601 / RFC 3339.
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(spec) {
        return u64::try_from(dt.timestamp()).ok();
    }

    let lower = spec.to_ascii_lowercase();

    // 2. Relative duration: `in 2h 15m`, `in 1 day 3 hours`, etc.
    if let Some(rel) = lower.strip_prefix("in ") {
        let secs = parse_relative_duration(rel)?;
        return Some(now.saturating_add(secs));
    }

    // 3. Absolute date/time with optional `(Timezone)` suffix.
    let (body, tz_name) = split_timezone(spec);
    let body = body.trim().trim_end_matches(',').trim();
    let now_dt = Utc.timestamp_opt(now as i64, 0).single()?;

    // Parse optional month+day (+ optional year), then time.
    let tokens: Vec<&str> = body
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("at"))
        .collect();
    if tokens.is_empty() {
        return None;
    }

    if let Some(month) = parse_month(tokens[0]) {
        let day_str = tokens
            .get(1)?
            .trim_end_matches(|c: char| c.is_ascii_alphabetic());
        let day: u32 = day_str.parse().ok()?;
        let (explicit_year, time_tok) = match tokens.len() {
            3 => (None, tokens[2]),
            4 => (Some(tokens[2].parse::<i32>().ok()?), tokens[3]),
            _ => return None,
        };
        let (hour, minute) = parse_clock_time(time_tok)?;
        if let Some(year) = explicit_year {
            let naive = NaiveDate::from_ymd_opt(year, month, day)?.and_hms_opt(hour, minute, 0)?;
            return resolve_local_to_utc(naive, tz_name);
        }
        // Choose the year closest to `now` (handling Dec -> Jan rollover while
        // preserving recently-passed resets within the past 180 days).
        let base_year = now_dt.year();
        let mut best: Option<(i64, u64)> = None;
        for year in [base_year - 1, base_year, base_year + 1] {
            let Some(date) = NaiveDate::from_ymd_opt(year, month, day) else {
                continue;
            };
            let Some(naive) = date.and_hms_opt(hour, minute, 0) else {
                continue;
            };
            let Some(ts) = resolve_local_to_utc(naive, tz_name) else {
                continue;
            };
            let diff = ts as i64 - now as i64;
            let score = diff.abs();
            if best.is_none_or(|(best_score, _)| score < best_score) {
                best = Some((score, ts));
            }
        }
        return best.map(|(_, ts)| ts);
    }

    // Time-only specification (e.g. `3pm (America/New_York)` or `14:30 (UTC)`).
    // Evaluate local calendar days around UTC `now` (`-1`, `0`, `+1`, `+2`) so
    // UTC-vs-local date boundaries and DST transition nights never skip a day.
    if tokens.len() == 1 {
        let (hour, minute) = parse_clock_time(tokens[0])?;
        let base_date = now_dt.date_naive();
        return [-1i64, 0, 1, 2]
            .into_iter()
            .filter_map(|delta| {
                let date = base_date + chrono::Duration::days(delta);
                let naive = date.and_hms_opt(hour, minute, 0)?;
                resolve_local_to_utc(naive, tz_name)
            })
            .filter(|&ts| ts > now)
            .min();
    }

    None
}

fn split_timezone(spec: &str) -> (&str, &str) {
    if let Some(open) = spec.rfind('(')
        && let Some(close) = spec[open..].find(')')
    {
        let tz = spec[open + 1..open + close].trim();
        return (spec[..open].trim(), tz);
    }
    // Check for trailing bare `UTC` / `GMT` / `EST` / `EDT` etc.
    if let Some((head, tail)) = spec.rsplit_once(char::is_whitespace)
        && is_known_tz_token(tail)
    {
        return (head.trim(), tail.trim());
    }
    (spec, "UTC")
}

fn is_known_tz_token(tok: &str) -> bool {
    matches!(
        tok.to_ascii_uppercase().as_str(),
        "UTC"
            | "GMT"
            | "Z"
            | "EST"
            | "EDT"
            | "CST"
            | "CDT"
            | "MST"
            | "MDT"
            | "PST"
            | "PDT"
            | "BST"
            | "CET"
            | "CEST"
            | "JST"
    ) || tok.contains('/')
}

fn parse_relative_duration(text: &str) -> Option<u64> {
    let mut total: u64 = 0;
    let mut matched = false;
    let tokens: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty() && *t != "and")
        .collect();
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];
        let num_end = tok.find(|c: char| !c.is_ascii_digit()).unwrap_or(tok.len());
        if num_end == 0 {
            return None;
        }
        let value: u64 = tok[..num_end].parse().ok()?;
        let unit = if num_end < tok.len() {
            &tok[num_end..]
        } else {
            i += 1;
            *tokens.get(i)?
        };
        let mult = match unit {
            "d" | "day" | "days" => 86_400,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600,
            "m" | "min" | "mins" | "minute" | "minutes" => 60,
            "s" | "sec" | "secs" | "second" | "seconds" => 1,
            _ => return None,
        };
        total = total.checked_add(value.checked_mul(mult)?)?;
        matched = true;
        i += 1;
    }
    matched.then_some(total)
}

fn parse_month(tok: &str) -> Option<u32> {
    match tok.trim_end_matches('.').to_ascii_lowercase().as_str() {
        "jan" | "january" => Some(1),
        "feb" | "february" => Some(2),
        "mar" | "march" => Some(3),
        "apr" | "april" => Some(4),
        "may" => Some(5),
        "jun" | "june" => Some(6),
        "jul" | "july" => Some(7),
        "aug" | "august" => Some(8),
        "sep" | "sept" | "september" => Some(9),
        "oct" | "october" => Some(10),
        "nov" | "november" => Some(11),
        "dec" | "december" => Some(12),
        _ => None,
    }
}

fn parse_clock_time(tok: &str) -> Option<(u32, u32)> {
    let lower = tok.trim().to_ascii_lowercase();
    let (core, meridiem) = if let Some(c) = lower.strip_suffix("am") {
        (c, Some(false))
    } else if let Some(c) = lower.strip_suffix("pm") {
        (c, Some(true))
    } else {
        (lower.as_str(), None)
    };

    let (mut hour, minute) = match core.split_once(':') {
        Some((h, m)) => (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?),
        None => (core.parse::<u32>().ok()?, 0),
    };
    if minute >= 60 {
        return None;
    }
    match meridiem {
        Some(false) => {
            if hour == 0 || hour > 12 {
                return None;
            }
            if hour == 12 {
                hour = 0;
            }
        }
        Some(true) => {
            if hour == 0 || hour > 12 {
                return None;
            }
            if hour != 12 {
                hour += 12;
            }
        }
        None => {
            if hour >= 24 {
                return None;
            }
        }
    }
    Some((hour, minute))
}

fn resolve_local_to_utc(local: NaiveDateTime, tz: &str) -> Option<u64> {
    let offset = timezone_offset_seconds(tz, local)?;
    let utc = local - chrono::Duration::seconds(offset as i64);
    u64::try_from(utc.and_utc().timestamp()).ok()
}

/// Resolve timezone offset (seconds east of UTC) for UTC, numeric offsets,
/// common abbreviations, and major IANA zones (including US & EU DST rules).
fn timezone_offset_seconds(tz: &str, local: NaiveDateTime) -> Option<i32> {
    let tz = tz.trim();
    if tz.is_empty()
        || tz.eq_ignore_ascii_case("utc")
        || tz.eq_ignore_ascii_case("gmt")
        || tz.eq_ignore_ascii_case("z")
        || tz.eq_ignore_ascii_case("etc/utc")
        || tz.eq_ignore_ascii_case("etc/gmt")
    {
        return Some(0);
    }

    // Numeric offset: `+HH:MM`, `-HH:MM`, `+HHMM`, `-HHMM`, `UTC+2`, `GMT-5`.
    let numeric = tz
        .strip_prefix("UTC")
        .or_else(|| tz.strip_prefix("utc"))
        .or_else(|| tz.strip_prefix("GMT"))
        .or_else(|| tz.strip_prefix("gmt"))
        .unwrap_or(tz);
    if let Some(sign) = numeric
        .starts_with('+')
        .then_some(1)
        .or_else(|| numeric.starts_with('-').then_some(-1))
    {
        let rest = &numeric[1..];
        let (h, m) = if let Some((h, m)) = rest.split_once(':') {
            (h.parse::<i32>().ok()?, m.parse::<i32>().ok()?)
        } else if rest.len() == 4 {
            (
                rest[..2].parse::<i32>().ok()?,
                rest[2..].parse::<i32>().ok()?,
            )
        } else if rest.len() <= 2 {
            (rest.parse::<i32>().ok()?, 0)
        } else {
            return None;
        };
        if h <= 14 && m < 60 {
            return Some(sign * (h * 3600 + m * 60));
        }
        return None;
    }

    match tz.to_ascii_uppercase().as_str() {
        "EST" => return Some(-5 * 3600),
        "EDT" => return Some(-4 * 3600),
        "CST" => return Some(-6 * 3600),
        "CDT" => return Some(-5 * 3600),
        "MST" => return Some(-7 * 3600),
        "MDT" => return Some(-6 * 3600),
        "PST" => return Some(-8 * 3600),
        "PDT" => return Some(-7 * 3600),
        "BST" => return Some(3600),
        "CET" => return Some(3600),
        "CEST" => return Some(2 * 3600),
        "JST" => return Some(9 * 3600),
        _ => {}
    }

    match tz {
        "America/New_York" | "America/Detroit" | "America/Toronto" | "US/Eastern" => {
            Some(if in_us_dst(local) {
                -4 * 3600
            } else {
                -5 * 3600
            })
        }
        "America/Chicago" | "US/Central" => Some(if in_us_dst(local) {
            -5 * 3600
        } else {
            -6 * 3600
        }),
        "America/Denver" | "US/Mountain" => Some(if in_us_dst(local) {
            -6 * 3600
        } else {
            -7 * 3600
        }),
        "America/Phoenix" => Some(-7 * 3600),
        "America/Los_Angeles" | "America/Vancouver" | "US/Pacific" => Some(if in_us_dst(local) {
            -7 * 3600
        } else {
            -8 * 3600
        }),
        "America/Anchorage" => Some(if in_us_dst(local) {
            -8 * 3600
        } else {
            -9 * 3600
        }),
        "Pacific/Honolulu" => Some(-10 * 3600),
        "Europe/London" => Some(if in_eu_dst(local, 0) { 3600 } else { 0 }),
        "Europe/Berlin" | "Europe/Paris" | "Europe/Amsterdam" | "Europe/Zurich" => {
            Some(if in_eu_dst(local, 1) { 2 * 3600 } else { 3600 })
        }
        "Asia/Tokyo" => Some(9 * 3600),
        "Asia/Singapore" | "Asia/Shanghai" => Some(8 * 3600),
        _ => None,
    }
}

/// US DST: second Sunday in March at 02:00 local -> first Sunday in November at 02:00 local.
fn in_us_dst(local: NaiveDateTime) -> bool {
    let year = local.year();
    let Some(start_day) = nth_sunday(year, 3, 2) else {
        return false;
    };
    let Some(end_day) = nth_sunday(year, 11, 1) else {
        return false;
    };
    let start = start_day.and_hms_opt(2, 0, 0).unwrap();
    let end = end_day.and_hms_opt(2, 0, 0).unwrap();
    local >= start && local < end
}

/// EU DST: last Sunday in March at 01:00 UTC -> last Sunday in October at 01:00 UTC.
fn in_eu_dst(local: NaiveDateTime, std_offset_hours: i64) -> bool {
    let year = local.year();
    let Some(start_day) = last_sunday(year, 3) else {
        return false;
    };
    let Some(end_day) = last_sunday(year, 10) else {
        return false;
    };
    let start = start_day
        .and_hms_opt((1 + std_offset_hours) as u32, 0, 0)
        .unwrap();
    let end = end_day
        .and_hms_opt((2 + std_offset_hours) as u32, 0, 0)
        .unwrap();
    local >= start && local < end
}

fn nth_sunday(year: i32, month: u32, nth: u32) -> Option<NaiveDate> {
    let first = NaiveDate::from_ymd_opt(year, month, 1)?;
    let offset = (7 - first.weekday().num_days_from_sunday()) % 7;
    first.checked_add_days(chrono::Days::new(u64::from(offset + 7 * (nth - 1))))
}

fn last_sunday(year: i32, month: u32) -> Option<NaiveDate> {
    let next_month = if month == 12 {
        NaiveDate::from_ymd_opt(year + 1, 1, 1)?
    } else {
        NaiveDate::from_ymd_opt(year, month + 1, 1)?
    };
    let last = next_month.pred_opt()?;
    let offset = last.weekday().num_days_from_sunday();
    last.checked_sub_days(chrono::Days::new(u64::from(offset)))
}

/// Classify a failed Claude CLI usage run from its bounded stdout and sandbox
/// debug log without ever exposing raw log text, tokens, or response bodies.
pub(crate) fn classify_claude_failure(
    stdout: &[u8],
    debug_log: &[u8],
    exit_ok: bool,
    parse_err: Failure,
) -> Failure {
    let debug = String::from_utf8_lossy(debug_log);
    let mut usage_401 = false;
    let mut usage_403 = false;
    let mut usage_429 = false;
    let mut oauth_401 = false;
    let mut network_err = false;
    let mut retry_after: u64 = 0;

    for line in debug.lines() {
        let lower = line.to_ascii_lowercase();
        let is_usage_line = lower.contains("failed to load usage data")
            || lower.contains("fetchutilization:")
            || lower.contains("usage_plan_limits");

        if is_usage_line {
            if lower.contains("status code 401")
                || lower.contains("http 401")
                || lower.contains("auth_rejected")
            {
                usage_401 = true;
            }
            if lower.contains("status code 403")
                || lower.contains("http 403")
                || lower.contains("no_profile_scope")
            {
                usage_403 = true;
            }
            if lower.contains("status code 429")
                || lower.contains("http 429")
                || lower.contains("429 remembered")
                || lower.contains("rate_limited")
            {
                usage_429 = true;
            }
            if let Some(secs) = extract_debug_retry_after(&lower) {
                retry_after = retry_after.max(secs);
            }
            if [
                "enotfound",
                "econnrefused",
                "econnreset",
                "etimedout",
                "err_network",
                "eai_again",
                "network_error",
                "network error",
                "socket hang up",
                "fetch failed",
            ]
            .iter()
            .any(|m| lower.contains(m))
            {
                network_err = true;
            }
        }

        if (lower.contains("failed to fetch oauth profile")
            || lower.contains("[bootstrap] fetch failed: 401")
            || lower.contains("auth_rejected"))
            && (lower.contains("401") || lower.contains("auth_rejected"))
        {
            oauth_401 = true;
        }
    }

    // Confirmed debug-log verdicts take precedence over stdout heuristics so a
    // transient network outage never triggers forced OAuth rotation or sticky 401/429.
    if usage_401 || oauth_401 {
        return Failure::http(401, 0);
    }
    if usage_429 {
        return Failure::http(429, retry_after);
    }
    if usage_403 {
        return Failure::http(403, 0);
    }
    if network_err {
        return Failure::new("network");
    }

    let out_lower = strip_ansi(&String::from_utf8_lossy(stdout)).to_ascii_lowercase();
    if [
        "not logged in",
        "please run /login",
        "oauth token revoked",
        "oauth token has expired",
        "token has expired",
        "authentication required",
    ]
    .iter()
    .any(|m| out_lower.contains(m))
    {
        return Failure::http(401, 0);
    }
    if [
        "rate limit exceeded",
        "rate-limited",
        "rate limited",
        "too many requests",
        "http 429",
        "status code 429",
    ]
    .iter()
    .any(|m| out_lower.contains(m))
    {
        return Failure::http(429, retry_after);
    }

    if !exit_ok {
        return Failure::new("claude-cli-failed");
    }
    parse_err
}

fn extract_debug_retry_after(lower: &str) -> Option<u64> {
    for prefix in ["not asking again for ", "retry-after: ", "retry_after: "] {
        if let Some(idx) = lower.find(prefix) {
            let tail = &lower[idx + prefix.len()..];
            let digits: String = tail.chars().take_while(char::is_ascii_digit).collect();
            if let Ok(secs) = digits.parse::<u64>() {
                return Some(secs);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn parses_structured_stream_json_normal_exhausted_and_skips_surface_rows() {
        let stream = concat!(
            r#"{"type":"system","subtype":"init","claude_code_version":"2.1.337"}"#,
            "\n",
            r#"{"type":"assistant","local_command_run":{"command":"usage","args":""},"usage_report":{"session":{"total_cost_usd":0},"rate_limits":{"limits":[{"kind":"session","group":"session","percent":18.5,"resets_at":"2099-01-01T09:00:00Z","scope":null,"severity":"normal","is_active":false},{"kind":"weekly_all","group":"weekly","percent":100,"resets_at":"2099-01-05T14:00:00.123456+00:00","scope":null,"severity":"critical","is_active":true},{"kind":"weekly_scoped","group":"weekly","percent":59,"resets_at":"2099-01-05T14:00:00.123456+00:00","scope":{"model":{"display_name":"Fable"},"surface":null},"severity":"normal","is_active":false},{"kind":"weekly_scoped","group":"weekly","percent":12,"resets_at":null,"scope":{"model":{"display_name":"Sonnet only"},"surface":null},"severity":"normal","is_active":false},{"kind":"weekly_scoped","group":"weekly","percent":88,"resets_at":null,"scope":{"model":{"display_name":"Sonnet"},"surface":"web"},"severity":"normal","is_active":false},{"kind":"weekly_scoped","group":"weekly","percent":40,"resets_at":null,"scope":{"model":null,"surface":"web"},"severity":"normal","is_active":false}],"extra_usage":{"is_enabled":false}}}}"#,
            "\n",
            r#"{"type":"result","subtype":"success","is_error":false,"num_turns":0,"local_command":"usage","result":"You are currently using your subscription"}"#,
            "\n"
        );
        let usage = parse_claude_cli_output(stream.as_bytes(), 4_070_908_800).unwrap();
        assert_eq!(usage.windows.len(), 4);
        assert_eq!(usage.windows[0].name, "five_hour");
        assert_eq!(usage.windows[0].used_percent, 18.5);
        assert_eq!(usage.windows[0].duration_minutes, Some(300));
        assert_eq!(usage.windows[0].resets_at, Some(4_070_941_200));
        assert_eq!(usage.windows[1].name, "seven_day");
        assert_eq!(usage.windows[1].used_percent, 100.0);
        assert_eq!(usage.windows[1].duration_minutes, Some(10080));
        assert_eq!(usage.windows[1].resets_at, Some(4_071_304_800));
        assert_eq!(usage.windows[2].name, "seven_day_fable");
        assert_eq!(usage.windows[2].used_percent, 59.0);
        assert_eq!(usage.windows[3].name, "seven_day_sonnet");
        assert_eq!(usage.windows[3].used_percent, 12.0);
        assert_eq!(usage.windows[3].resets_at, None);
    }

    #[test]
    fn rejects_nonzero_turns_even_after_structured_usage_report_and_handles_ms_epochs() {
        let nonzero_after = concat!(
            r#"{"type":"assistant","usage_report":{"rate_limits":{"limits":[{"kind":"session","percent":10,"resets_at":null}]}}}"#,
            "\n",
            r#"{"type":"result","is_error":false,"num_turns":1,"result":"Current session: 10% used"}"#,
            "\n"
        );
        assert_eq!(
            parse_claude_cli_output(nonzero_after.as_bytes(), 4_070_908_800)
                .unwrap_err()
                .kind,
            "claude-usage-invalid-response"
        );
        let bad_pct = r#"{"type":"assistant","usage_report":{"rate_limits":{"limits":[{"kind":"session","percent":150,"resets_at":null}]}}}"#;
        assert_eq!(
            parse_claude_cli_output(bad_pct.as_bytes(), 4_070_908_800)
                .unwrap_err()
                .kind,
            "claude-usage-invalid-response"
        );
        let empty = r#"{"type":"assistant","usage_report":{"rate_limits":{"limits":[]}}}"#;
        assert_eq!(
            parse_claude_cli_output(empty.as_bytes(), 4_070_908_800)
                .unwrap_err()
                .kind,
            "claude-usage-no-windows"
        );
        // Millisecond epoch is normalized to seconds; absurdly huge epochs fail.
        let ms_epoch = r#"{"type":"assistant","usage_report":{"rate_limits":{"limits":[{"kind":"session","percent":25,"resets_at":4070941200000}]}}}"#;
        let parsed = parse_claude_cli_output(ms_epoch.as_bytes(), 4_070_908_800).unwrap();
        assert_eq!(parsed.windows[0].resets_at, Some(4_070_941_200));

        let absurd = r#"{"type":"assistant","usage_report":{"rate_limits":{"limits":[{"kind":"session","percent":25,"resets_at":99999999999999999}]}}}"#;
        assert_eq!(
            parse_claude_cli_output(absurd.as_bytes(), 4_070_908_800)
                .unwrap_err()
                .kind,
            "claude-usage-invalid-response"
        );
    }

    #[test]
    fn strip_ansi_never_panics_on_esc_followed_by_multibyte_utf8() {
        assert_eq!(strip_ansi("\x1b·hello"), "·hello");
        assert_eq!(strip_ansi("\x1b😀ok"), "😀ok");
        assert_eq!(strip_ansi("tail\x1b"), "tail");
        assert_eq!(
            strip_ansi("\x1b[1mCurrent\x1b[1Csession\x1b[0m"),
            "Current session"
        );
        assert_eq!(strip_ansi("\x1b]0;title·😀\x07after"), "after");
    }

    #[test]
    fn parses_local_command_stdout_wrapper_in_user_and_result_events() {
        let user_wrapped = r#"{"type":"user","message":{"role":"user","content":"<local-command-stdout>Current session: 42% used · resets in 2h 15m\nCurrent week (all models): 80% used</local-command-stdout>"}}"#;
        let now = 4_070_908_800;
        let u = parse_claude_cli_output(user_wrapped.as_bytes(), now).unwrap();
        assert_eq!(u.windows.len(), 2);
        assert_eq!(u.windows[0].name, "five_hour");
        assert_eq!(u.windows[0].used_percent, 42.0);
        assert_eq!(u.windows[0].resets_at, Some(now + 2 * 3600 + 15 * 60));
        assert_eq!(u.windows[1].name, "seven_day");
        assert_eq!(u.windows[1].used_percent, 80.0);
    }

    #[test]
    fn parses_ansi_and_plain_text_fallback_with_various_resets() {
        // 2099-01-10T04:00:00Z (winter: EST = UTC-5)
        let now = Utc
            .with_ymd_and_hms(2099, 1, 10, 4, 0, 0)
            .unwrap()
            .timestamp() as u64;
        let ansi_tui = "\x1b[1mCurrent\x1b[1Csession\x1b[0m\r\n\
                        \x1b[32m████████░░░░\x1b[0m 42% used\r\n\
                        Resets in 2h 15m\r\n\
                        \r\n\
                        Current week (all models)\r\n\
                        100% used\r\n\
                        Resets Jan 15, 8:59am (America/New_York)\r\n\
                        \r\n\
                        Current week (Sonnet only)\r\n\
                        25% left\r\n\
                        Resets 3pm (America/New_York)\r\n\
                        \r\n\
                        Extra usage\r\n\
                        $12.00 spent 50% used\r\n\
                        Resets Feb 1\r\n";

        let usage = parse_claude_cli_output(ansi_tui.as_bytes(), now).unwrap();
        assert_eq!(usage.windows.len(), 3);
        assert_eq!(usage.windows[0].name, "five_hour");
        assert_eq!(usage.windows[0].used_percent, 42.0);
        assert_eq!(usage.windows[0].resets_at, Some(now + 2 * 3600 + 15 * 60));

        assert_eq!(usage.windows[1].name, "seven_day");
        assert_eq!(usage.windows[1].used_percent, 100.0);
        // Jan 15 08:59 EST (UTC-5) == 2099-01-15T13:59:00Z
        let expected_jan15 = Utc
            .with_ymd_and_hms(2099, 1, 15, 13, 59, 0)
            .unwrap()
            .timestamp() as u64;
        assert_eq!(usage.windows[1].resets_at, Some(expected_jan15));

        assert_eq!(usage.windows[2].name, "seven_day_sonnet");
        assert_eq!(usage.windows[2].used_percent, 75.0);
        // Jan 10 04:00Z is Jan 9 23:00 EST -> next 3pm EST is Jan 10 15:00 EST == Jan 10 20:00Z.
        let expected_3pm = Utc
            .with_ymd_and_hms(2099, 1, 10, 20, 0, 0)
            .unwrap()
            .timestamp() as u64;
        assert_eq!(usage.windows[2].resets_at, Some(expected_3pm));
    }

    #[test]
    fn parses_year_rollover_and_dst_spring_forward_resets() {
        // Dec 29, 2098 20:00 UTC -> Jan 2, 1:00am UTC should resolve to Jan 2, 2099.
        let late_dec = Utc
            .with_ymd_and_hms(2098, 12, 29, 20, 0, 0)
            .unwrap()
            .timestamp() as u64;
        let jan2 = parse_reset_spec("Jan 2, 1:00am (UTC)", late_dec).unwrap();
        assert_eq!(
            jan2,
            Utc.with_ymd_and_hms(2099, 1, 2, 1, 0, 0)
                .unwrap()
                .timestamp() as u64
        );

        // July 10, 2098 in America/New_York is EDT (UTC-4).
        let jul = Utc
            .with_ymd_and_hms(2098, 7, 10, 12, 0, 0)
            .unwrap()
            .timestamp() as u64;
        let jul12 = parse_reset_spec("Jul 12, 10am (America/New_York)", jul).unwrap();
        assert_eq!(
            jul12,
            Utc.with_ymd_and_hms(2098, 7, 12, 14, 0, 0)
                .unwrap()
                .timestamp() as u64
        );

        // Spring-forward night regression: 2026-03-08T04:30:00Z is 2026-03-07 23:30 EST.
        // `11:59pm (America/New_York)` is 29 minutes ahead (2026-03-08T04:59:00Z), NOT +24h.
        let spring_eve = Utc
            .with_ymd_and_hms(2026, 3, 8, 4, 30, 0)
            .unwrap()
            .timestamp() as u64;
        let reset_29m = parse_reset_spec("11:59pm (America/New_York)", spring_eve).unwrap();
        assert_eq!(
            reset_29m,
            Utc.with_ymd_and_hms(2026, 3, 8, 4, 59, 0)
                .unwrap()
                .timestamp() as u64
        );

        // ISO timestamp.
        let iso = parse_reset_spec("2099-01-05T14:00:00Z", late_dec).unwrap();
        assert_eq!(iso, 4_071_304_800);
    }

    #[test]
    fn classifies_debug_log_errors_without_leaking_text_or_false_rotations() {
        let base_err = Failure::new("claude-usage-unavailable");

        // Genuine 429 with retry-after.
        let dbg_429 = b"2099-01-01T00:00:00Z [DEBUG] fetchUtilization: 429 remembered for this bearer; not asking again for 3600s\n\
                        2099-01-01T00:00:00Z [ERROR] Failed to load usage data: Request failed with status code 429\n";
        let f = classify_claude_failure(b"{}", dbg_429, true, base_err);
        assert_eq!(f.kind, "http-429");
        assert_eq!(f.status, Some(429));
        assert_eq!(f.retry_after, 3600);

        // Expired token rejected with 401 on oauth profile even if usage edge answers 429.
        let dbg_401 = b"2099-01-01T00:00:00Z [ERROR] Failed to fetch oauth profile from OAuth token: [REDACTED] Request failed with status code 401\n\
                        2099-01-01T00:00:00Z [ERROR] Failed to load usage data: Request failed with status code 429\n";
        let f = classify_claude_failure(b"{}", dbg_401, true, base_err);
        assert_eq!(f.kind, "http-401");
        assert_eq!(f.status, Some(401));

        // 403 forbidden.
        let dbg_403 = b"2099-01-01T00:00:00Z [ERROR] Failed to load usage data: Request failed with status code 403\n";
        let f = classify_claude_failure(b"{}", dbg_403, true, base_err);
        assert_eq!(f.kind, "http-403");
        assert_eq!(f.status, Some(403));

        // Network failure wins over generic stdout strings like `Estimated cost:` or `rate limits`.
        let dbg_net =
            b"2099-01-01T00:00:00Z [ERROR] Failed to load usage data: ERR_NETWORK ECONNREFUSED\n";
        let f = classify_claude_failure(
            b"Estimated cost: $0.0000\nUnable to fetch rate limits",
            dbg_net,
            true,
            base_err,
        );
        assert_eq!(f.kind, "network");
        assert_eq!(f.status, None);

        // Generic `Estimated cost:` or `Unable to fetch rate limits` without explicit
        // auth/throttling proof never forces 401 token rotation or 429 alias freeze.
        let f = classify_claude_failure(b"Estimated cost: $0.0000", b"", true, base_err);
        assert_eq!(f.kind, "claude-usage-unavailable");
        assert_eq!(f.status, None);

        let f = classify_claude_failure(b"Unable to fetch rate limits", b"", true, base_err);
        assert_eq!(f.kind, "claude-usage-unavailable");
        assert_eq!(f.status, None);

        // Explicit unauthenticated stdout still maps to 401.
        let f = classify_claude_failure(
            b"Not logged in \x1b\xc2\xb7 Please run /login",
            b"",
            true,
            base_err,
        );
        assert_eq!(f.kind, "http-401");
        assert_eq!(f.status, Some(401));

        // Explicit throttling stdout maps to 429.
        let f = classify_claude_failure(b"Rate limit exceeded (HTTP 429)", b"", true, base_err);
        assert_eq!(f.kind, "http-429");
        assert_eq!(f.status, Some(429));
    }

    #[test]
    fn sandbox_isolates_credentials_strips_extra_creds_and_sweeps_process_group_always() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("profile");
        store::private_dir(&profile).unwrap();
        store::json_write(
            &profile.join(".credentials.json"),
            &json!({
                "claudeAiOauth": {
                    "accessToken": "synthetic-access-only",
                    "refreshToken": "synthetic-refresh-must-not-enter-sandbox",
                    "expiresAt": 4_070_908_800_000u64,
                    "subscriptionType": "max"
                },
                "mcpOAuth": {
                    "server": {"accessToken": "synthetic-mcp-must-not-enter-sandbox"}
                }
            }),
        )
        .unwrap();
        store::json_write(
            &profile.join(".claude.json"),
            &json!({
                "oauthAccount": {"accountUuid": "synthetic-acct"},
                "projects": {"/real/private/project": true}
            }),
        )
        .unwrap();

        // 1. Normal exit with a lingering background grandchild: verify both
        //    credential isolation AND that the background grandchild is killed
        //    before the leader is reaped.
        let marker = tmp.path().join("seen-env");
        let normal_grandchild_pid_file = tmp.path().join("normal-grandchild.pid");
        let fake = tmp.path().join("fake-claude");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\nset -eu\n\
                 printf '%s\\n' \"$CLAUDE_CONFIG_DIR\" > {marker:?}\n\
                 cat \"$CLAUDE_CONFIG_DIR/.credentials.json\" >> {marker:?}\n\
                 printf '\\n' >> {marker:?}\n\
                 cat \"$CLAUDE_CONFIG_DIR/.claude.json\" >> {marker:?}\n\
                 sleep 30 </dev/null >/dev/null 2>&1 &\n\
                 echo $! > {normal_grandchild_pid_file:?}\n\
                 printf '%s\\n' '{{\"type\":\"assistant\",\"local_command_run\":{{\"command\":\"usage\",\"args\":\"\"}},\"usage_report\":{{\"rate_limits\":{{\"limits\":[{{\"kind\":\"session\",\"group\":\"session\",\"percent\":15,\"resets_at\":\"2099-01-01T00:00:00Z\",\"scope\":null}}]}}}}}}'\n\
                 printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"num_turns\":0,\"local_command\":\"usage\",\"result\":\"ok\"}}'\n",
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();

        let usage =
            fetch_claude_with_options(&profile, Some(&fake), Duration::from_secs(5), 1000).unwrap();
        assert_eq!(usage.windows.len(), 1);
        assert_eq!(usage.windows[0].name, "five_hour");
        assert_eq!(usage.windows[0].used_percent, 15.0);

        let recorded = std::fs::read_to_string(&marker).unwrap();
        assert!(!recorded.contains("synthetic-refresh-must-not-enter-sandbox"));
        assert!(!recorded.contains("synthetic-mcp-must-not-enter-sandbox"));
        assert!(recorded.contains("synthetic-access-only"));
        assert!(recorded.contains("synthetic-acct"));
        assert!(!recorded.contains("/real/private/project"));
        assert!(!recorded.contains(profile.to_str().unwrap()));

        let normal_gc_pid: i32 = std::fs::read_to_string(&normal_grandchild_pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let mut normal_gc_dead = false;
        for _ in 0..25 {
            // SAFETY: kill(pid, 0) checks liveness without sending a signal.
            if unsafe { libc::kill(normal_gc_pid, 0) } != 0 {
                normal_gc_dead = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            normal_gc_dead,
            "lingering grandchild {normal_gc_pid} survived normal CLI exit"
        );

        // 2. Timeout also kills the entire process group (leader + background grandchild).
        let child_pid_file = tmp.path().join("grandchild.pid");
        let hung = tmp.path().join("hung-claude");
        std::fs::write(
            &hung,
            format!(
                "#!/bin/sh\n\
                 sleep 30 &\n\
                 echo $! > {child_pid_file:?}\n\
                 wait\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&hung, std::fs::Permissions::from_mode(0o700)).unwrap();

        let err =
            fetch_claude_with_options(&profile, Some(&hung), Duration::from_millis(300), 1000)
                .unwrap_err();
        assert_eq!(err.kind, "claude-cli-timeout");

        let grandchild_pid: i32 = std::fs::read_to_string(&child_pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let mut dead = false;
        for _ in 0..25 {
            // SAFETY: kill(pid, 0) checks liveness without sending a signal.
            if unsafe { libc::kill(grandchild_pid, 0) } != 0 {
                dead = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            dead,
            "hung grandchild {grandchild_pid} survived timeout cleanup"
        );
    }
}
