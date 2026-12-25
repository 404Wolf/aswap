//! Antigravity CLI (`agy`) accounts: Google sign-ins pooled like Claude and
//! Codex logins. See ~/deacon/work/factory/antigravity/ASWAP-AGY-DESIGN.md
//! and the SPEC it is built on.
//!
//! agy keeps everything under one root (`~/.gemini`, or `--gemini_dir`):
//! its login (`antigravity-cli/antigravity-oauth-token`), settings and
//! conversations. A launch view is a whole root of its own: aswap starts
//! `agy --gemini_dir=<view>` with the view's own `XDG_CONFIG_HOME` and no
//! D-Bus session bus, so the login is always that file, never the shared
//! keyring. Conversations, plugins, hooks, MCP servers and skills are
//! linked in from `~/.gemini`.
//!
//! aswap never calls Google's token endpoint for agy: agy refreshes its own
//! login in place, about hourly, and Google doesn't rotate the refresh
//! token, so copies of one login don't invalidate each other. A view's newer
//! login is written back to its profile (`newer_view_login`). The login in
//! `~/.gemini` itself is only ever read, at `add` time.
use crate::{Error, Result, Safe, store};
use serde_json::Value;
use std::{
    io::{Read, Seek},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// agy's own directory inside a root.
pub const APP: &str = "antigravity-cli";
/// The login filename inside `APP`.
const AUTH_NAME: &str = "antigravity-oauth-token";
/// The login, relative to a root (and to a profile).
pub const AUTH_FILE: &str = "antigravity-cli/antigravity-oauth-token";
/// Disposable picker/summary index files inside `<view>/antigravity-cli`.
/// Only these four exact names are removed on exit or sweep; symlinks are
/// never followed or removed.
pub const DISPOSABLE_INDEX_FILES: [&str; 4] = [
    "conversation_summaries.db",
    "conversation_summaries.db-wal",
    "conversation_summaries.db-shm",
    "jetbox_summaries_proto.pb",
];
/// The only sign-in aswap pools: a personal Google account. API keys,
/// application-default credentials and Cloud projects are billed.
const PERSONAL: &str = "consumer";
/// Environment a launch drops: billed sign-ins, and the session bus whose
/// keyring item every account would share.
pub const SCRUBBED: [&str; 17] = [
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_GEMINI_BASE_URL",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_QUOTA_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
    "AGY_ADC_AUTH",
    "AGY_LLM_GATEWAY_URL",
    "AGY_LLM_GATEWAY_API_KEY",
    "AGY_LLM_GATEWAY_HEADERS",
    "AGY_LLM_GATEWAY_MODELS",
    "AGY_LLM_GATEWAY_CA_CERT",
    "AGY_LLM_GATEWAY_PROXY_URL",
    "DBUS_SESSION_BUS_ADDRESS",
    "GEMINI_CLI_HOME",
];
/// Entries of `~/.gemini` linked into every view. The Gemini CLI's own
/// files there (its login above all) are never linked.
pub const SHARED_ROOT: [&str; 4] = ["config", "GEMINI.md", "skills", "antigravity"];
/// Entries of `~/.gemini/antigravity-cli` linked into every view: the
/// conversations and what finds them. `history.jsonl` is a file.
pub const SHARED_APP: [&str; 5] = [
    "brain",
    "conversations",
    "presence",
    "cache",
    "history.jsonl",
];
/// Per-view snapshot of the /resume picker's SQLite index.
const SUMMARIES: &str = DISPOSABLE_INDEX_FILES[0];

/// agy reports quota per model family; a session is judged by its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    /// `gemini-*` models, `gemini-*` buckets.
    Gemini,
    /// Claude and GPT models, `3p-*` buckets.
    ThirdParty,
}
/// The family of a `--model` name; None when unknown (judged by every
/// bucket).
pub fn model_family(model: &str) -> Option<Family> {
    let model = model.to_ascii_lowercase();
    if model.starts_with("gemini") {
        Some(Family::Gemini)
    } else if model.starts_with("claude") || model.starts_with("gpt") {
        Some(Family::ThirdParty)
    } else {
        None
    }
}
/// The family a quota bucket counts for; None for one aswap doesn't know.
pub fn bucket_family(id: &str) -> Option<Family> {
    if id.starts_with("gemini-") {
        Some(Family::Gemini)
    } else if id.starts_with("3p-") {
        Some(Family::ThirdParty)
    } else {
        None
    }
}
/// The `--model` an agy command line names, if any.
pub fn session_model(args: &[String]) -> Option<&str> {
    let mut args = args.iter().take_while(|a| a.as_str() != "--");
    while let Some(arg) = args.next() {
        if arg == "--model" {
            return args.next().map(String::as_str);
        }
        if let Some(model) = arg.strip_prefix("--model=") {
            return Some(model);
        }
    }
    None
}
/// The model family an agy launch runs: its `--model`, else the model the
/// conversation it resumes (`--conversation <id>`, under `home`) last ran.
/// None when neither says (agy's own default applies).
pub fn launch_family(args: &[String], home: &Path) -> Option<Family> {
    match session_model(args) {
        Some(model) => model_family(model),
        None => conversation_arg(args)
            .filter(|id| conversation_id(id))
            .and_then(|id| transcript_model(&transcript(home, id)))
            .and_then(|model| model_family(&model)),
    }
}
/// The model an agy session last ran: the newest model step (source MODEL)
/// that names one (it follows an in-session /model). None when the
/// transcript is missing or names none. Reads the last 256 KiB, or up to
/// 8 MiB when those hold no model step.
pub fn transcript_model(path: &Path) -> Option<String> {
    let newest = |text: &str| {
        text.lines().rev().find_map(|line| {
            let step: Value = serde_json::from_str(line).ok()?;
            if step.get("source").and_then(Value::as_str) != Some("MODEL") {
                return None;
            }
            step.get("model")?
                .as_str()
                .filter(|m| !m.is_empty())
                .map(str::to_owned)
        })
    };
    // The last 256 KiB hold the newest model step, unless it is longer
    // (a long reply): then read further back, up to 8 MiB, rather than let
    // an older step decide.
    let (text, more) = tail(path, 256 * 1024)?;
    match newest(&text) {
        None if more => newest(&tail(path, 8 * 1024 * 1024)?.0),
        found => found,
    }
}

/// A reading as the session's family sees it: the other family's buckets
/// left out (buckets of no known family stay).
pub fn for_family(cache: &mut crate::usage::Cached, family: Family) {
    cache
        .usage
        .windows
        .retain(|w| bucket_family(&w.name).is_none_or(|f| f == family));
}

pub fn current_home() -> Result<PathBuf> {
    Ok(crate::provider::home()?.join(".gemini"))
}

/// A personal Google login agy can refresh by itself.
pub fn auth_valid(auth: &Value) -> bool {
    auth.get("auth_method").and_then(Value::as_str) == Some(PERSONAL)
        && auth
            .pointer("/token/refresh_token")
            .and_then(Value::as_str)
            .is_some_and(|t| !t.is_empty())
}

/// The account's address, as agy recorded it at sign-in.
pub fn email(auth: &Value) -> Option<&str> {
    auth.get("id_token_email")
        .and_then(Value::as_str)
        .filter(|e| !e.is_empty())
}

/// When the access token expires, in Unix seconds (`token.expiry`, RFC 3339).
pub fn expires_at(auth: &Value) -> Option<u64> {
    let expiry = auth.pointer("/token/expiry")?.as_str()?;
    let at = chrono::DateTime::parse_from_rfc3339(expiry).ok()?;
    u64::try_from(at.timestamp()).ok()
}

/// The view's login if agy refreshed it there since the profile's: the same
/// account, a later expiry, still personal and refreshable.
pub fn newer_view_login(view: &Value, profile: &Value) -> Option<Value> {
    (auth_valid(view)
        && email(view).is_some()
        && email(view) == email(profile)
        && expires_at(view)? > expires_at(profile).unwrap_or(0))
    .then(|| view.clone())
}

/// Google's CLI 1.1.11 introduced the zero-turn print-mode quota command.
/// Check the installed binary before passing a slash command as a prompt.
fn supports_headless_quota(version: &[u8]) -> bool {
    let Ok(version) = std::str::from_utf8(version) else {
        return false;
    };
    let mut parts = version.trim().split('.');
    let numbers = [parts.next(), parts.next(), parts.next()]
        .map(|part| part.and_then(|p| p.parse::<u32>().ok()));
    matches!(numbers, [Some(1), Some(minor), Some(patch)] if (minor, patch) >= (1, 11))
        && parts.next().is_none()
}

/// The quota CLI can read using a current access token alone. Keep the
/// refresh token in the profile and all CLI side effects in a disposable root.
pub(crate) fn quota_response(
    profile: &Path,
    at: u64,
    program: Option<&Path>,
) -> std::result::Result<Value, crate::usage::Failure> {
    quota_response_with(profile, at, |root| {
        crate::provider::Provider::Agy.command_with_bin(root, program)
    })
}

fn quota_response_with(
    profile: &Path,
    at: u64,
    make_command: impl Fn(&Path) -> Command,
) -> std::result::Result<Value, crate::usage::Failure> {
    use crate::usage::Failure;

    let login: Value = store::json_read(&profile.join(AUTH_FILE))
        .map_err(|_| Failure::new("agy-usage-auth-unavailable"))?;
    if login.get("auth_method").and_then(Value::as_str) != Some(PERSONAL) {
        return Err(Failure::new("agy-usage-auth-unavailable"));
    }
    let expiry = expires_at(&login).ok_or_else(|| Failure::new("agy-usage-auth-unavailable"))?;
    if expiry <= at {
        // aswap never refreshes agy logins itself (agy does, in a running
        // view), so an account no session ran for an hour holds an aged-out
        // access token. With its refresh token that is only stale: the
        // account's next run renews it. Without one it really expired.
        let refreshable = login
            .pointer("/token/refresh_token")
            .and_then(Value::as_str)
            .is_some_and(|t| !t.is_empty());
        return Err(Failure::new(if refreshable {
            "agy-usage-access-stale"
        } else {
            "agy-usage-access-expired"
        }));
    }
    let access = login
        .pointer("/token/access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| Failure::new("agy-usage-auth-unavailable"))?;
    let mut auth = serde_json::json!({
        "auth_method": PERSONAL,
        "token": {"access_token": access, "expiry": login["token"]["expiry"]},
    });
    if let Some(token_type) = login.pointer("/token/token_type").and_then(Value::as_str) {
        auth["token"]["token_type"] = Value::from(token_type);
    }
    if let Some(email) = email(&login) {
        auth["id_token_email"] = Value::from(email);
    }

    let setup_failed = |_| Failure::new("agy-usage-setup-failed");
    let temporary = sandbox().map_err(setup_failed)?;
    let root = temporary.path();
    let gemini = root.join(".gemini");
    let command = || sandboxed(root, &make_command);
    let version = quota_output(command().arg("--version"), root)?;
    if !supports_headless_quota(&version) {
        return Err(Failure::new("agy-usage-unsupported-version"));
    }
    store::json_write(&gemini.join(AUTH_FILE), &auth).map_err(setup_failed)?;
    let stdout = quota_output(
        command().args(["-p", "/usage", "--output-format", "json"]),
        root,
    )?;
    serde_json::from_slice(&stdout).map_err(|_| Failure::new("agy-usage-invalid-response"))
}

/// Directories a sandboxed agy gets, relative to its root.
const SANDBOX_DIRS: [(&str, &str); 6] = [
    ("XDG_CONFIG_HOME", ".config"),
    ("XDG_DATA_HOME", ".local/share"),
    ("XDG_CACHE_HOME", ".cache"),
    ("XDG_STATE_HOME", ".local/state"),
    ("XDG_RUNTIME_DIR", "run"),
    ("TMPDIR", "tmp"),
];
/// A disposable agy root (0700, deleted on drop): `<root>/.gemini` is its
/// gemini dir, with paid G1 credits off.
fn sandbox() -> Result<tempfile::TempDir> {
    sandbox_in(None)
}
/// `sandbox` in `parent` (a private directory) rather than the system
/// temp directory.
fn sandbox_in(parent: Option<&Path>) -> Result<tempfile::TempDir> {
    let temporary = match parent {
        Some(parent) => tempfile::Builder::new().prefix("renew-").tempdir_in(parent),
        None => tempfile::tempdir(),
    }
    .safe("cannot create an agy sandbox")?;
    let root = temporary.path();
    store::json_write(
        &root.join(".gemini").join(APP).join("settings.json"),
        &serde_json::json!({"useG1Credits": false}),
    )?;
    for (_, name) in SANDBOX_DIRS {
        store::private_dir(&root.join(name))?;
    }
    Ok(temporary)
}
/// A sandboxed agy is killed if aswap dies, so a killed aswap never leaves
/// it running (with a whole login, for a renewal) or orphaned.
fn die_with_parent(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: getpid and prctl are async-signal-safe; nothing is allocated.
    let parent = unsafe { libc::getpid() };
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // aswap may have died before prctl took effect.
            if libc::getppid() != parent {
                libc::_exit(1);
            }
            Ok(())
        });
    }
}
/// agy in a sandbox: nothing of the user's environment but PATH and the
/// TLS roots, everything else inside `root`.
fn sandboxed(root: &Path, make_command: &impl Fn(&Path) -> Command) -> Command {
    let mut command = make_command(&root.join(".gemini"));
    die_with_parent(&mut command);
    let program = command.get_program().to_owned();
    command.env_clear().current_dir(root).env("HOME", root);
    command.env("ASWAP_AGY_BIN", program);
    command.env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
    command.env("AGY_SYSTEMD_SCOPE", "1");
    for key in ["PATH", "SSL_CERT_FILE", "SSL_CERT_DIR"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    for (key, name) in SANDBOX_DIRS {
        command.env(key, root.join(name));
    }
    command
}

fn quota_output(
    command: &mut Command,
    root: &Path,
) -> std::result::Result<Vec<u8>, crate::usage::Failure> {
    use crate::usage::Failure;
    const MAX_BYTES: u64 = 256 * 1024;
    let output_failed = |_| Failure::new("agy-usage-output-failed");
    let mut output = tempfile::tempfile_in(root).map_err(output_failed)?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(output.try_clone().map_err(output_failed)?)
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| Failure::new("agy-usage-start-failed"))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() >= deadline => {
                break Err(Failure::new("agy-usage-timeout"));
            }
            Ok(None) => {}
            Err(_) => break Err(Failure::new("agy-usage-process-failed")),
        }
        match output.metadata() {
            Ok(meta) if meta.len() <= MAX_BYTES => {}
            _ => break Err(Failure::new("agy-usage-output-failed")),
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    if status.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    if !status?.success() {
        return Err(Failure::new("agy-usage-command-failed"));
    }
    output.rewind().map_err(output_failed)?;
    let mut bytes = Vec::new();
    output
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(output_failed)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(Failure::new("agy-usage-output-failed"));
    }
    Ok(bytes)
}

/// What one renewal did. A renewal runs agy's own refresh-token flow
/// (`agy models`, no model prompt) in a sandbox and keeps the result only
/// if it is newer than the profile's login.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Renewal {
    /// The profile now holds a login valid until `expires_at`.
    Renewed { expires_at: u64 },
    /// Nothing was asked of Google.
    Skipped(Skip),
    /// The refresh failed for a reason other than a revoked grant
    /// (network, 5xx, timeout, anything unrecognised): retried later.
    Unavailable,
    /// Google answered invalid_grant: the login needs a new sign-in (inside
    /// `aswap run agy --account <label>`, same account). Sticky
    /// until the profile's login file changes.
    Revoked,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Skip {
    /// The access token is good for longer than RENEW_MARGIN.
    Fresh,
    /// No personal login with a refresh token (nothing to renew from).
    NotRefreshable,
    /// A session runs this account: its agy keeps the login fresh itself.
    LiveSession,
    /// Attempted less than RENEW_INTERVAL ago.
    Cooldown,
    /// Another renewal (any account of this store) is running.
    Busy,
    /// The login was received from a refresh owner (its profile holds
    /// [`FROM_OWNER`]): only the owner renews it, so one login is never
    /// renewed by two hosts. A store's own agy logins, a follower's too,
    /// renew as usual.
    FromOwner,
}
/// Renew only an access token this close to its expiry.
pub const RENEW_MARGIN: u64 = 120;
/// At most one renewal attempt per account in this long.
pub const RENEW_INTERVAL: u64 = 600;
/// The whole renewal process group is killed after this.
const RENEW_DEADLINE: Duration = Duration::from_secs(10);
/// Per-profile renewal bookkeeping (no credentials).
const RENEW_STATE: &str = "agy-renewal.json";
/// agy's log line for a refresh token Google refused as expired or revoked.
const INVALID_GRANT: &[u8] = b"token refresh failed: oauth2: \"invalid_grant\"";

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct RenewState {
    #[serde(default)]
    attempted_at: u64,
    /// The login file (mtime ns, length) that Google refused; renewal stays
    /// Revoked until the file changes.
    #[serde(default)]
    revoked_login: Option<(i128, u64)>,
    /// The last attempt failed without a verdict: keep saying so (not
    /// "stale") until the next attempt.
    #[serde(default)]
    unavailable: bool,
    /// Failed attempts in a row (without a verdict): each doubles the wait
    /// before the next, up to RENEW_BACKOFF_MAX.
    #[serde(default)]
    failures: u32,
}
impl RenewState {
    /// When the next attempt may ask Google.
    fn retry_at(&self) -> u64 {
        let wait = RENEW_INTERVAL
            .saturating_mul(1u64 << self.failures.saturating_sub(1).min(16))
            .min(RENEW_BACKOFF_MAX);
        self.attempted_at.saturating_add(wait)
    }
}
/// The longest wait between attempts for a login whose renewal keeps
/// failing.
pub const RENEW_BACKOFF_MAX: u64 = 4 * 3600;

fn login_stamp(path: &Path) -> Option<(i128, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(path).ok()?;
    m.is_file().then(|| {
        (
            m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128,
            m.len(),
        )
    })
}

/// Where renewal sandboxes (which hold a whole login) live: inside the
/// private store root, never the system temp directory.
pub(crate) const RENEW_SANDBOXES: &str = "agy-renewals";
/// A renewal sandbox older than this is a leftover (a killed aswap) and
/// is swept by the next renewal.
const RENEW_LEFTOVER: Duration = Duration::from_secs(3600);

#[cfg(test)]
thread_local! {
    /// Runs between a renewal's first checks and its global lock (tests).
    static BEFORE_RENEW_LOCK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Whether a renewal of this account could ask Google now: a refreshable
/// login, not revoked, past its cooldown. Reads only local files.
/// Whether a renewal of this account is due and could ask Google now: a
/// stale login that `renewal_may_ask`. Reads only local files.
pub fn renewal_due(store: &store::Store, account: &store::Account, at: u64) -> bool {
    account.provider == crate::provider::Provider::Agy
        && store
            .profile(account.provider, &account.label)
            .ok()
            .and_then(|p| store::json_read::<Value>(&p.join(AUTH_FILE)).ok())
            .is_some_and(|login| {
                expires_at(&login).is_none_or(|expiry| expiry <= at.saturating_add(RENEW_MARGIN))
            })
        && renewal_may_ask(store, account, at)
}
pub(crate) fn renewal_may_ask(store: &store::Store, account: &store::Account, at: u64) -> bool {
    let Ok(profile) = store.profile(account.provider, &account.label) else {
        return false;
    };
    if from_owner(&profile) {
        return false;
    }
    let login_path = profile.join(AUTH_FILE);
    let Ok(login) = store::json_read::<Value>(&login_path) else {
        return false;
    };
    let state: RenewState = store::json_read(&profile.join(RENEW_STATE)).unwrap_or_default();
    auth_valid(&login)
        && !(state.revoked_login.is_some() && state.revoked_login == login_stamp(&login_path))
        && at >= state.retry_at()
}

/// When this account's renewal may try again: RENEW_INTERVAL after its last
/// attempt, doubling per failure in a row (0: never attempted).
pub(crate) fn renewal_retry_at(store: &store::Store, account: &store::Account) -> u64 {
    store
        .profile(account.provider, &account.label)
        .ok()
        .and_then(|p| store::json_read::<RenewState>(&p.join(RENEW_STATE)).ok())
        .map_or(0, |state| state.retry_at())
}

/// Renew an agy account's login from its saved refresh grant, if it is
/// stale and no session runs it. Same per-login usage lock as a usage
/// fetch, one renewal per store at a time, at most one attempt per
/// RENEW_INTERVAL, newer-only write-back (`newer_view_login`).
pub fn renew(store: &store::Store, account: &store::Account, at: u64) -> Renewal {
    let Ok(Some(_fetching)) = store.usage_lock(account, Duration::ZERO) else {
        return Renewal::Skipped(Skip::Busy);
    };
    renew_held(store, account, at)
}
/// `renew` for a caller that already holds this login's usage lock (a
/// usage fetch).
pub(crate) fn renew_held(store: &store::Store, account: &store::Account, at: u64) -> Renewal {
    let program = store.agy_program().map(Path::to_owned);
    renew_with(store, account, at, |gemini| {
        crate::provider::Provider::Agy.command_with_bin(gemini, program.as_deref())
    })
}
pub(crate) fn renew_with(
    store: &store::Store,
    account: &store::Account,
    at: u64,
    make_command: impl Fn(&Path) -> Command,
) -> Renewal {
    renew_within(store, account, at, RENEW_MARGIN, make_command)
}
/// `renew_with`, renewing a login that expires within `margin` seconds.
fn renew_within(
    store: &store::Store,
    account: &store::Account,
    at: u64,
    margin: u64,
    make_command: impl Fn(&Path) -> Command,
) -> Renewal {
    if account.provider != crate::provider::Provider::Agy {
        return Renewal::Skipped(Skip::NotRefreshable);
    }
    let Ok(profile) = store.profile(account.provider, &account.label) else {
        return Renewal::Skipped(Skip::NotRefreshable);
    };
    let login_path = profile.join(AUTH_FILE);
    let state_path = profile.join(RENEW_STATE);
    // Everything that says no request is due, from what is on disk now.
    let due = || -> std::result::Result<(Value, RenewState), Renewal> {
        if from_owner(&profile) {
            return Err(Renewal::Skipped(Skip::FromOwner));
        }
        let Ok(login) = store::json_read::<Value>(&login_path) else {
            return Err(Renewal::Skipped(Skip::NotRefreshable));
        };
        if !auth_valid(&login) || email(&login).is_none() {
            return Err(Renewal::Skipped(Skip::NotRefreshable));
        }
        if expires_at(&login).is_some_and(|expiry| expiry > at.saturating_add(margin)) {
            return Err(Renewal::Skipped(Skip::Fresh));
        }
        let state: RenewState = store::json_read(&state_path).unwrap_or_default();
        if state.revoked_login.is_some() && state.revoked_login == login_stamp(&login_path) {
            return Err(Renewal::Revoked);
        }
        if at < state.retry_at() {
            return Err(if state.unavailable {
                Renewal::Unavailable
            } else {
                Renewal::Skipped(Skip::Cooldown)
            });
        }
        Ok((login, state))
    };
    // Cheap answers first, without the lock.
    if let Err(outcome) = due() {
        return outcome;
    }
    let live = store
        .lock()
        .and_then(|_lock| store.live_count(account))
        .unwrap_or(1);
    if live > 0 {
        return Renewal::Skipped(Skip::LiveSession);
    }
    #[cfg(test)]
    if let Some(hook) = BEFORE_RENEW_LOCK.with(|hook| hook.borrow_mut().take()) {
        hook();
    }
    let Ok(Some(_renewing)) = store.agy_renew_lock() else {
        return Renewal::Skipped(Skip::Busy);
    };
    // Again under the lock: a renewal that ended while this caller waited
    // for it has renewed the login or counted its attempt.
    let (login, mut state) = match due() {
        Ok(due) => due,
        Err(outcome) => return outcome,
    };
    let sandboxes = store.root.join(RENEW_SANDBOXES);
    if store::private_dir(&sandboxes).is_err() {
        return Renewal::Unavailable;
    }
    sweep_leftovers(&sandboxes);
    // Count the attempt before asking: a crash mid-renewal still cools down.
    state.attempted_at = at;
    state.revoked_login = None;
    state.unavailable = true;
    if store::json_write(&state_path, &state).is_err() {
        return Renewal::Unavailable;
    }
    let outcome = match run_refresh(&sandboxes, &login, &make_command) {
        None => Renewal::Unavailable,
        Some((renewed, refused)) => {
            match adopt(store, account, &login_path, renewed.as_ref(), at) {
                Some(expires_at) => Renewal::Renewed { expires_at },
                // Revoked only on agy's explicit invalid_grant line; anything
                // else is a failure to retry, never a reason for remove/add.
                None if refused => Renewal::Revoked,
                None => Renewal::Unavailable,
            }
        }
    };
    state.unavailable = outcome == Renewal::Unavailable;
    state.failures = if state.unavailable {
        state.failures.saturating_add(1)
    } else {
        0
    };
    if outcome == Renewal::Revoked {
        state.revoked_login = login_stamp(&login_path);
    }
    let _ = store::json_write(&state_path, &state);
    outcome
}

/// An agy row as selection should judge it: a login whose access token
/// aged out with no refresh token to renew it from can't run, whatever its
/// last reading (that is `agy-usage-access-expired`, as a read would find).
/// Reads only the local login file; never stored.
pub(crate) fn judged(
    store: &store::Store,
    account: &store::Account,
    mut cache: crate::usage::Cached,
    at: u64,
) -> crate::usage::Cached {
    if account.provider != crate::provider::Provider::Agy || cache.error.is_some() {
        return cache;
    }
    let Some(login) = store
        .profile(account.provider, &account.label)
        .ok()
        .and_then(|p| store::json_read::<Value>(&p.join(AUTH_FILE)).ok())
    else {
        return cache;
    };
    let refreshable = login
        .pointer("/token/refresh_token")
        .and_then(Value::as_str)
        .is_some_and(|t| !t.is_empty());
    if !refreshable && expires_at(&login).is_some_and(|expiry| expiry <= at) {
        cache.error = Some("agy-usage-access-expired".into());
        cache.http_status = None;
    }
    cache
}

/// Marks an agy profile whose login a refresh owner sent (`aswap sync`).
/// Nothing writes it yet: agy logins are never shared today.
pub(crate) const FROM_OWNER: &str = "agy-from-owner";

fn from_owner(profile: &Path) -> bool {
    std::fs::symlink_metadata(profile.join(FROM_OWNER)).is_ok()
}

/// How close to its expiry an idle pass ([`renew_idle`]) renews a login, so
/// a pass every 15 minutes keeps every idle login live.
pub const IDLE_MARGIN: u64 = 1200;

impl Renewal {
    /// A short name for reports.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Renewed { .. } => "renewed",
            Self::Skipped(Skip::Fresh) => "fresh",
            Self::Skipped(Skip::NotRefreshable) => "not-refreshable",
            Self::Skipped(Skip::LiveSession) => "in-use",
            Self::Skipped(Skip::Cooldown) => "cooling-down",
            Self::Skipped(Skip::Busy) => "busy",
            Self::Skipped(Skip::FromOwner) => "from-owner",
            Self::Unavailable => "renewal-failed",
            Self::Revoked => "revoked",
        }
    }
}

/// One account in an idle renewal pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdleRenewal {
    pub label: String,
    pub outcome: Renewal,
    /// Whether its usage was read after (a live login, no session on it).
    pub read: bool,
}

/// The owner's idle renewal pass (`aswap auto agy renew-idle`): every agy
/// login that expires within [`IDLE_MARGIN`] and that no session runs is
/// renewed, one at a time, under the usual per-login lock, store-wide
/// renewal lock and cooldown; each live login's usage is then read the
/// ordinary way. A login received from an owner is never renewed here.
pub fn renew_idle(store: &store::Store, at: u64) -> crate::Result<Vec<IdleRenewal>> {
    let program = store.agy_program().map(Path::to_owned);
    renew_idle_with(
        store,
        at,
        |gemini| crate::provider::Provider::Agy.command_with_bin(gemini, program.as_deref()),
        |account| {
            let _ = crate::usage::cached(store, account);
        },
    )
}
pub(crate) fn renew_idle_with(
    store: &store::Store,
    at: u64,
    make_command: impl Fn(&Path) -> Command,
    mut read: impl FnMut(&store::Account),
) -> crate::Result<Vec<IdleRenewal>> {
    let accounts = {
        let _lock = store.lock()?;
        store.load()?.accounts
    };
    let mut pass = Vec::new();
    for account in accounts
        .into_iter()
        .filter(|a| a.provider == crate::provider::Provider::Agy)
    {
        // Sequential: each renewal also takes the store-wide renewal lock.
        let outcome = match store.usage_lock(&account, Duration::ZERO) {
            Ok(Some(_fetching)) => renew_within(store, &account, at, IDLE_MARGIN, &make_command),
            _ => Renewal::Skipped(Skip::Busy),
        };
        let live = matches!(
            outcome,
            Renewal::Renewed { .. } | Renewal::Skipped(Skip::Fresh)
        );
        if live {
            read(&account);
        }
        pass.push(IdleRenewal {
            label: account.label,
            outcome,
            read: live,
        });
    }
    Ok(pass)
}

/// Remove renewal sandboxes a killed aswap left behind (older than
/// RENEW_LEFTOVER). Called under the store's renewal lock, so none is in use.
fn sweep_leftovers(sandboxes: &Path) {
    let Ok(entries) = std::fs::read_dir(sandboxes) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > RENEW_LEFTOVER);
        let ours = entry.file_name().to_string_lossy().starts_with("renew-");
        if old && ours && !entry.file_type().is_ok_and(|t| t.is_symlink()) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Run `agy models` in a sandbox holding the whole login. agy refreshes an
/// expired token before anything else and rewrites its login file then.
/// Returns the sandbox's login afterwards and whether agy logged
/// invalid_grant; None if the sandbox could not be set up or run.
fn run_refresh(
    sandboxes: &Path,
    login: &Value,
    make_command: &impl Fn(&Path) -> Command,
) -> Option<(Option<Value>, bool)> {
    use std::os::unix::process::CommandExt;
    let temporary = sandbox_in(Some(sandboxes)).ok()?;
    let root = temporary.path();
    let gemini = root.join(".gemini");
    store::json_write(&gemini.join(AUTH_FILE), login).ok()?;
    let log = root.join("tmp").join("agy.log");
    // stdout/stderr can carry a sign-in URL: kept in the sandbox (0600),
    // never read, deleted with it.
    let output = tempfile::tempfile_in(root).ok()?;
    let mut command = sandboxed(root, make_command);
    command
        .arg(format!("--log-file={}", log.display()))
        .arg("models")
        .stdin(Stdio::null())
        .stdout(output.try_clone().ok()?)
        .stderr(output)
        .process_group(0);
    let mut child = command.spawn().ok()?;
    let pid = child.id() as libc::pid_t;
    let deadline = Instant::now() + RENEW_DEADLINE;
    // Wait for the leader without reaping it (WNOWAIT): while it is a
    // zombie its pid, and so the group id, cannot be reused, so killing the
    // group afterwards only ever reaches this renewal's processes.
    while !exited_unreaped(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    // At the deadline, or helpers the leader left behind after it exited.
    // SAFETY: the child leads its own process group (process_group(0)) and
    // is not yet reaped.
    unsafe { libc::killpg(pid, libc::SIGKILL) };
    let _ = child.wait();
    let renewed = read_settled(&gemini.join(AUTH_FILE)).ok();
    let refused = log_mentions(&log, INVALID_GRANT);
    Some((renewed, refused))
}

/// Whether the child `pid` has exited, leaving it unreaped.
fn exited_unreaped(pid: libc::pid_t) -> bool {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: info is a valid siginfo_t; WNOWAIT leaves the child waitable.
    let done = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    // SAFETY: si_pid is set when waitid reported a child.
    done == 0 && unsafe { info.si_pid() } == pid
}

fn log_mentions(path: &Path, needle: &[u8]) -> bool {
    const MAX_LOG: u64 = 8 * 1024 * 1024;
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut bytes = Vec::new();
    if file.take(MAX_LOG).read_to_end(&mut bytes).is_err() {
        return false;
    }
    bytes.windows(needle.len()).any(|w| w == needle)
}

/// Keep a renewed login if it is newer than the profile's, under the store
/// lock and then the refresh lock (taken without waiting, as every store
/// lock holder does). Returns the profile's expiry if it is now fresh.
fn adopt(
    store: &store::Store,
    account: &store::Account,
    login_path: &Path,
    renewed: Option<&Value>,
    at: u64,
) -> Option<u64> {
    let give_up = Instant::now() + Duration::from_secs(5);
    loop {
        {
            let _lock = store.lock().ok()?;
            // Removed or renamed meanwhile: never recreate its profile.
            let state = store.load().ok()?;
            store
                .account(&state, account.provider, Some(&account.label))
                .ok()?;
            if let Some(_refresh) = store.try_refresh_lock(account).ok()? {
                let current: Value = store::json_read(login_path).ok()?;
                if let Some(newer) = renewed.and_then(|r| newer_view_login(r, &current)) {
                    store::json_write(login_path, &newer).ok()?;
                    return expires_at(&newer);
                }
                // Another writer (a session's view) may have renewed it.
                return expires_at(&current).filter(|&expiry| expiry > at);
            }
        }
        if Instant::now() >= give_up {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Read a login agy may be writing (it rewrites its token file in place,
/// not by rename): a torn read doesn't parse, so wait for the write to end
/// and read again, then give up.
pub fn read_settled(path: &Path) -> Result<Value> {
    for attempt in 0..3 {
        if let Ok(value) = store::json_read::<Value>(path) {
            return Ok(value);
        }
        if attempt < 2 {
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    }
    Err(Error(
        "the agy login is being written or is not valid JSON; try again in a minute",
    ))
}

/// Create a directory of the user's (0700) if it's missing; an existing one
/// is left exactly as it is.
fn ensure_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    if path.exists() {
        return Ok(());
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .safe("cannot create shared agy state")
}

/// Lay out a launch view at `view` for the user's `home` (`~/.gemini`).
/// The login, settings and first-run state are the view's own; everything
/// else agy shares across accounts is linked from `home`, created there
/// first if missing.
pub fn prepare_view(view: &Path, home: &Path) -> Result<()> {
    use std::os::unix::fs::symlink;
    ensure_dir(&home.join(APP))?;
    ensure_dir(&home.join("config"))?;
    for name in SHARED_ROOT {
        let source = home.join(name);
        if source.exists() {
            symlink(&source, view.join(name)).safe("cannot link shared agy state")?;
        }
    }
    if view.join("skills").symlink_metadata().is_err()
        && let Some(agents_skills) = home.parent().map(|p| p.join(".agents").join("skills"))
        && agents_skills.exists()
    {
        symlink(&agents_skills, view.join("skills")).safe("cannot link shared ~/.agents/skills")?;
    }
    let app = view.join(APP);
    store::private_dir(&app)?;
    for name in SHARED_APP {
        let source = home.join(APP).join(name);
        if !source.exists() {
            if name.ends_with(".jsonl") {
                store::atomic(&source, b"")?;
            } else {
                ensure_dir(&source)?;
            }
        }
        symlink(&source, app.join(name)).safe("cannot link shared agy state")?;
    }
    // Settings and first-run state (onboarding, workspace trust) start as
    // the user's, so a launch doesn't stop at a first-run dialog.
    for name in ["settings.json", "jetski_state.pbtxt"] {
        let source = home.join(APP).join(name);
        if source.is_file() {
            store::atomic(&app.join(name), &store::read_private(&source)?)?;
        }
    }
    let summaries = home.join(APP).join(SUMMARIES);
    if summaries.is_file() {
        // The picker's index; a stale or missing one costs only the picker.
        let _ = crate::shared::sqlite_snapshot(&summaries, &app.join(SUMMARIES));
    }
    Ok(())
}

fn open_nofollow_dir<Fd: std::os::fd::AsFd>(
    parent: Fd,
    name: &std::ffi::OsStr,
) -> std::io::Result<std::fs::File> {
    use rustix::fs::{Mode, OFlags, openat};
    let fd = openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    Ok(fd.into())
}

/// Open an absolute directory path without traversing symlinks in any ancestor
/// component.
fn open_nofollow_path(path: &Path) -> std::io::Result<std::fs::File> {
    use std::path::Component;
    if !path.is_absolute() {
        return Err(std::io::Error::other("expected an absolute directory"));
    }
    let mut dir = open_nofollow_dir(rustix::fs::CWD, std::ffi::OsStr::new("/"))?;
    for component in path.components().skip(1) {
        let Component::Normal(name) = component else {
            return Err(std::io::Error::other("invalid directory component"));
        };
        dir = open_nofollow_dir(&dir, name)?;
    }
    Ok(dir)
}

fn is_regular_at(dir: &std::fs::File, name: &str) -> bool {
    use rustix::fs::{AtFlags, FileType, statat};
    statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
        .is_ok_and(|st| FileType::from_raw_mode(st.st_mode) == FileType::RegularFile)
}

fn same_lock_inode(view_dir: &std::fs::File, lock: &std::fs::File) -> bool {
    use rustix::fs::{AtFlags, FileType, statat};
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = lock.metadata() else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    statat(
        view_dir,
        crate::shared::VIEW_LIFETIME_LOCK,
        AtFlags::SYMLINK_NOFOLLOW,
    )
    .is_ok_and(|st| {
        FileType::from_raw_mode(st.st_mode) == FileType::RegularFile
            && st.st_dev == meta.dev()
            && st.st_ino == meta.ino()
    })
}

fn remove_regular_at(dir: &std::fs::File, name: &str) -> bool {
    use rustix::fs::{AtFlags, unlinkat};
    if !is_regular_at(dir, name) {
        return false;
    }
    unlinkat(dir, name, AtFlags::empty()).is_ok()
}

/// Remove an agy view's ephemeral credential and disposable index files while
/// the caller already holds `lifetime_lock`. Descends `view` without following
/// any symlink, verifies `.aswap-active` in `view` is still the exact inode of
/// `lifetime_lock`, and unlinks only exact regular filenames.
pub(crate) fn remove_view_ephemera(view: &Path, lifetime_lock: &std::fs::File) {
    let Ok(view_dir) = open_nofollow_path(view) else {
        return;
    };
    if !same_lock_inode(&view_dir, lifetime_lock) {
        return;
    }
    let Ok(app_dir) = open_nofollow_dir(&view_dir, std::ffi::OsStr::new(APP)) else {
        return;
    };
    remove_regular_at(&app_dir, AUTH_NAME);
    for name in DISPOSABLE_INDEX_FILES {
        remove_regular_at(&app_dir, name);
    }
}

/// Remove the login and disposable picker index files from finished agy views
/// of every account: a run that was killed (SIGKILL) never ran `View::drop`.
/// A view still in use holds its `.aswap-active` lifetime lock (or still has a
/// live orphaned provider process) and is left alone, even if its oauth token
/// is already absent.
pub fn sweep_finished_views(runtimes: &Path) {
    let mut live_probe = crate::retention::LiveViewProbe::new(runtimes);
    sweep_finished_views_with(runtimes, |view| live_probe.view_in_use(view), |_, _| {});
}

fn sweep_finished_views_with(
    runtimes: &Path,
    mut view_in_use: impl FnMut(&Path) -> bool,
    mut on_before_unlink: impl FnMut(&Path, &str),
) {
    use rustix::fs::{Mode, OFlags, openat};
    let Ok(runtimes_dir) = open_nofollow_path(runtimes) else {
        return;
    };
    let Ok(labels) = std::fs::read_dir(runtimes) else {
        return;
    };
    for label in labels.flatten() {
        let label_name = label.file_name();
        let Ok(label_dir) = open_nofollow_dir(&runtimes_dir, &label_name) else {
            continue;
        };
        let label_path = label.path();
        let Ok(views) = std::fs::read_dir(&label_path) else {
            continue;
        };
        for view in views.flatten() {
            let view_name = view.file_name();
            let Some(name_str) = view_name.to_str() else {
                continue;
            };
            if !name_str.starts_with("run-") || name_str.ends_with(".lock") {
                continue;
            }
            let Ok(view_dir) = open_nofollow_dir(&label_dir, &view_name) else {
                continue;
            };
            let Ok(app_dir) = open_nofollow_dir(&view_dir, std::ffi::OsStr::new(APP)) else {
                continue;
            };
            let has_work = is_regular_at(&app_dir, AUTH_NAME)
                || DISPOSABLE_INDEX_FILES
                    .iter()
                    .any(|name| is_regular_at(&app_dir, name));
            if !has_work {
                continue;
            }
            let Ok(lock_fd) = openat(
                &view_dir,
                crate::shared::VIEW_LIFETIME_LOCK,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
                Mode::empty(),
            ) else {
                continue;
            };
            let lock = std::fs::File::from(lock_fd);
            if !lock.metadata().is_ok_and(|m| m.is_file()) {
                continue;
            }
            if fs2::FileExt::try_lock_exclusive(&lock).is_err() {
                continue;
            }
            let view_path = view.path();
            if same_lock_inode(&view_dir, &lock) && !view_in_use(&view_path) {
                // Re-open `antigravity-cli` after acquiring the exclusive lifetime
                // lock and hold `lock` for the entire duration of the unlinks.
                if let Ok(locked_app) = open_nofollow_dir(&view_dir, std::ffi::OsStr::new(APP)) {
                    remove_regular_at(&locked_app, AUTH_NAME);
                    for name in DISPOSABLE_INDEX_FILES {
                        if is_regular_at(&locked_app, name) {
                            on_before_unlink(&view_path, name);
                            remove_regular_at(&locked_app, name);
                        }
                    }
                }
            }
            let _ = fs2::FileExt::unlock(&lock);
            drop(lock);
        }
    }
}

pub struct CheckedArgs {
    pub args: Vec<String>,
    settings_files: Vec<tempfile::NamedTempFile>,
}

/// Check managed-root flags and personal-only session settings. File-based
/// overrides are handed to agy through private copies held for the run.
pub fn check_args(args: &[String]) -> Result<CheckedArgs> {
    let mut checked = CheckedArgs {
        args: args.to_vec(),
        settings_files: Vec::new(),
    };
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            break;
        }
        let flag = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'));
        let Some(flag) = flag.filter(|f| !f.is_empty()) else {
            i += 1;
            continue;
        };
        let (name, inline) = flag
            .split_once('=')
            .map_or((flag, None), |(n, v)| (n, Some(v)));
        match name {
            "gemini_dir" | "app_data_dir" => {
                return Err(Error(
                    "aswap runs agy in its own view; --gemini_dir and --app_data_dir are refused",
                ));
            }
            "settings" => {
                let value = inline
                    .or_else(|| args.get(i + 1).map(String::as_str))
                    .ok_or(Error("agy --settings needs a JSON object or regular file"))?;
                if let Ok(settings) = serde_json::from_str(value) {
                    check_settings(&settings)?;
                } else {
                    let settings = store::json_read(Path::new(value)).map_err(|_| {
                        Error("agy --settings needs a JSON object or regular JSON file without symlinks")
                    })?;
                    check_settings(&settings)?;
                    let mut file = tempfile::Builder::new()
                        .prefix("aswap-agy-settings-")
                        .suffix(".json")
                        .tempfile()
                        .safe("cannot create checked agy settings")?;
                    serde_json::to_writer(file.as_file_mut(), &settings)
                        .safe("cannot write checked agy settings")?;
                    let path = file
                        .path()
                        .to_str()
                        .ok_or(Error("invalid checked agy settings path"))?;
                    if inline.is_some() {
                        checked.args[i] = format!("--settings={path}");
                    } else {
                        checked.args[i + 1] = path.to_owned();
                    }
                    checked.settings_files.push(file);
                }
                if inline.is_none() {
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    Ok(checked)
}

fn check_settings(settings: &Value) -> Result<()> {
    let settings = settings
        .as_object()
        .ok_or(Error("agy settings must be a JSON object"))?;
    for (key, value) in settings {
        // Match settings regardless of case, as Go's JSON field matching does.
        match key.to_uppercase().as_str() {
            "USEG1CREDITS" if value.as_bool() != Some(false) => {
                return Err(Error("agy settings must leave useG1Credits off"));
            }
            "MODELPROVIDER" if value.as_str() != Some("") => {
                return Err(Error(
                    "agy settings must leave modelProvider unset or empty",
                ));
            }
            _ => (),
        }
    }
    Ok(())
}

pub(crate) fn check_view_settings(view: &Path) -> Result<()> {
    let path = view.join(APP).join("settings.json");
    match std::fs::symlink_metadata(&path) {
        Ok(_) => check_settings(&store::json_read(&path)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(Error("cannot inspect agy settings")),
    }
}

/// agy's quota notices, as normalize() leaves them (lowercase, trimmed).
/// Antigravity CLI 1.5 draws its personal-plan limit as a warning row,
/// "⚠ Individual quota reached. Please upgrade your subscription ...
/// Resets in 1h23m45s.", followed by an "Error ID: ..." row; only that
/// marked form counts, so prose quoting the sentence never does.
pub fn limit_notice(line: &str) -> bool {
    line.strip_prefix('\u{26a0}')
        .map(|rest| rest.trim_start_matches('\u{fe0f}').trim_start())
        .is_some_and(|rest| rest.starts_with("individual quota reached"))
        || line
            .strip_prefix("model ")
            .is_some_and(|rest| rest.contains(" is out of quota until "))
        || line == "quota exhausted"
        || line.starts_with("quota exhausted.")
        || line.starts_with("quota exhausted ·")
        || line == "resource_exhausted"
        || line
            .strip_prefix("error:")
            .is_some_and(|rest| rest.contains("resource_exhausted"))
}

/// The id on the "Error ID: <id>" row agy draws under an error notice (as
/// normalize() leaves it). A conversation agy resumes redraws its earlier
/// errors with their original ids.
pub fn error_id(line: &str) -> Option<&str> {
    let id = line.strip_prefix("error id:")?.trim();
    (!id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
        .then_some(id)
}

/// Whether agy moved on since an early quota notice made at `since`: a
/// model step or user input in the transcript after it. System messages
/// and failed steps don't count, so an error agy logs there isn't progress.
pub fn worked_since(transcript: &Path, since: std::time::SystemTime) -> bool {
    let Ok(text) = std::fs::read_to_string(transcript) else {
        return false;
    };
    let since: chrono::DateTime<chrono::Utc> = since.into();
    text.lines().rev().any(|line| {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            return false;
        };
        let kind = entry.get("type").and_then(Value::as_str);
        let status = entry.get("status").and_then(Value::as_str);
        let at = entry
            .get("created_at")
            .and_then(Value::as_str)
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok());
        matches!(kind, Some("PLANNER_RESPONSE" | "GENERIC" | "USER_INPUT"))
            && !matches!(status, Some("ERROR" | "FAILED" | "CANCELED"))
            && at.is_some_and(|at| at > since)
    })
}

/// Whether the transcript holds a user turn made after `since`: a new
/// prompt agy accepted in this run (typed, or sent by a tool), not a
/// redraw.
pub fn user_turn_since(transcript: &Path, since: std::time::SystemTime) -> bool {
    // Only the last 256 KiB, lossily: a turn of this run is near the end.
    let Some((text, _)) = tail(transcript, 256 * 1024) else {
        return false;
    };
    let since: chrono::DateTime<chrono::Utc> = since.into();
    text.lines().rev().any(|line| {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            return false;
        };
        entry.get("type").and_then(Value::as_str) == Some("USER_INPUT")
            && entry
                .get("created_at")
                .and_then(Value::as_str)
                .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                .is_some_and(|at| at > since)
    })
}

/// The whole lines among the last `bytes` of a file, decoded lossily, and
/// whether the file holds more before them; None if unreadable. A line the
/// tail's start cuts is dropped; one it starts exactly at is kept.
fn tail(path: &Path, bytes: u64) -> Option<(String, bool)> {
    use std::os::unix::fs::OpenOptionsExt;
    // Only a regular file, checked on the file opened: never through a
    // symlink (O_NOFOLLOW), and a FIFO or device neither blocks the open
    // (O_NONBLOCK) nor is read.
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let len = meta.len();
    let start = len.saturating_sub(bytes);
    // One byte before the tail too: it says whether the tail starts a line.
    file.seek(std::io::SeekFrom::Start(start.saturating_sub(1)))
        .ok()?;
    let mut data = Vec::new();
    file.read_to_end(&mut data).ok()?;
    if start > 0 {
        // Up to and including the first newline: the byte before the tail
        // and the rest of a cut line, or just that byte if it was a newline.
        let first = data
            .iter()
            .position(|&b| b == b'\n')
            .map_or(data.len(), |i| i + 1);
        data.drain(..first);
    }
    Some((String::from_utf8_lossy(&data).into_owned(), start > 0))
}

/// Whether `args` already pick a conversation (so aswap mustn't track a
/// new one, and resumes the one agy reports).
pub fn names_session(args: &[String]) -> bool {
    args.iter().any(|a| {
        matches!(a.as_str(), "--conversation" | "-c" | "--continue")
            || a.starts_with("--conversation=")
    })
}

/// The conversation `args` name with `--conversation <id>` (or Go's
/// `-conversation`, or `=id`), before any `--`.
pub fn conversation_arg(args: &[String]) -> Option<&str> {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            return None;
        }
        let (flag, value) = match arg.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (arg.as_str(), None),
        };
        if matches!(flag, "--conversation" | "-conversation") {
            return value.or_else(|| args.next().map(String::as_str));
        }
    }
    None
}

fn conversation_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            matches!(i, 8 | 13 | 18 | 23) == (b == b'-') && (b == b'-' || b.is_ascii_hexdigit())
        })
}

/// Bring a conversation kept under `native` (the private home an earlier
/// separate store used) into `home`, the provider home (`~/.gemini`), so
/// `aswap run agy -- --conversation <id>` resumes it. Only a conversation
/// `home` lacks is copied: its database (through SQLite, so a write in
/// progress can't tear it), its annotations and its brain directory, each
/// published by rename. The original is never changed. A conversation that
/// a running agy holds open there is refused (the copy would fork it).
/// Returns whether anything was imported.
pub fn import_conversation(native: &Path, home: &Path, id: &str) -> Result<bool> {
    if !conversation_id(id) {
        return Ok(false);
    }
    let (from, to) = (native.join(APP), home.join(APP));
    let same = |a: &Path, b: &Path| {
        a.canonicalize()
            .ok()
            .is_some_and(|a| b.canonicalize().ok() == Some(a))
    };
    let database = |root: &Path| root.join("conversations").join(format!("{id}.db"));
    let brain = |root: &Path| root.join("brain").join(id);
    let exists = |path: &Path| std::fs::symlink_metadata(path).is_ok();
    if same(&from, &to) || exists(&database(&to)) || exists(&brain(&to)) {
        return Ok(false);
    }
    let is_dir = |path: &Path| std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
    let is_file = |path: &Path| std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file());
    if !is_file(&database(&from)) && !is_dir(&brain(&from)) {
        return Ok(false);
    }
    if held_open(&from.join("presence").join(format!("{id}.lock"))) {
        return Err(Error(
            "this agy conversation is open in an agy outside aswap; quit it there first",
        ));
    }
    for dir in ["conversations", "annotations", "brain"] {
        store::private_dir(&to.join(dir))?;
    }
    let staging = tempfile::Builder::new()
        .prefix(".aswap-import-")
        .tempdir_in(&to)
        .safe("cannot stage the agy conversation")?;
    let mut ready = Vec::new();
    if is_dir(&brain(&from)) {
        let staged = staging.path().join("brain");
        copy_tree(&brain(&from), &staged)?;
        ready.push((staged, brain(&to)));
    }
    if is_file(&database(&from)) {
        let staged = staging.path().join("conversation.db");
        crate::shared::sqlite_snapshot(&database(&from), &staged)?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600))
            .safe("cannot secure the agy conversation")?;
        ready.push((staged, database(&to)));
    }
    let annotations = |root: &Path| root.join("annotations").join(format!("{id}.pbtxt"));
    if is_file(&annotations(&from)) {
        let staged = staging.path().join("annotations.pbtxt");
        copy_file(&annotations(&from), &staged)?;
        ready.push((staged, annotations(&to)));
    }
    // The database last: it is what makes agy list the conversation.
    ready.sort_by_key(|(_, to)| to.extension().is_some_and(|e| e == "db"));
    for (staged, target) in ready {
        if exists(&target) {
            continue;
        }
        std::fs::rename(&staged, &target).safe("cannot publish the agy conversation")?;
    }
    Ok(true)
}

fn copy_file(from: &Path, to: &Path) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut source = std::fs::File::open(from).safe("cannot read the agy conversation")?;
    let mut target = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(to)
        .safe("cannot copy the agy conversation")?;
    std::io::copy(&mut source, &mut target).safe("cannot copy the agy conversation")?;
    target.sync_all().safe("cannot copy the agy conversation")
}

/// Regular files and directories only; links and anything else are left out.
fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    store::private_dir(to)?;
    for entry in std::fs::read_dir(from).safe("cannot read the agy conversation")? {
        let entry = entry.safe("cannot read the agy conversation")?;
        let kind = entry.file_type().safe("cannot read the agy conversation")?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_file() {
            copy_file(&entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Whether any process of this user holds `path` open (agy holds its
/// conversation's presence lock for as long as it runs it).
fn held_open(path: &Path) -> bool {
    let Ok(path) = path.canonicalize() else {
        return false;
    };
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return false;
    };
    procs.flatten().any(|process| {
        std::fs::read_dir(process.path().join("fd")).is_ok_and(|fds| {
            fds.flatten()
                .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|target| target == path))
        })
    })
}

/// A conversation's transcript under a root.
pub fn transcript(root: &Path, id: &str) -> PathBuf {
    root.join(APP)
        .join("brain")
        .join(id)
        .join(".system_generated/logs/transcript.jsonl")
}

/// aswap processes running another build on this store (`root`): they
/// predate agy support (or a later change), and an older build can't read
/// state.json once it has an agy account. Returns their process ids. It
/// can't stop an older build started later; README says to upgrade every
/// machine's aswap first.
pub fn other_builds(root: &Path) -> Vec<u32> {
    let Ok(me) = std::env::current_exe().and_then(|p| p.canonicalize()) else {
        return Vec::new();
    };
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut others = Vec::new();
    for entry in procs.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        // Only this user's processes can use this user's store; another
        // user's aswap never blocks `add agy`.
        let mine = {
            use std::os::unix::fs::MetadataExt;
            // SAFETY: getuid has no preconditions and cannot fail.
            let uid = unsafe { libc::getuid() };
            std::fs::metadata(entry.path()).is_ok_and(|m| m.uid() == uid)
        };
        if !mine {
            continue;
        }
        let Ok(exe) = std::fs::read_link(entry.path().join("exe")) else {
            continue;
        };
        // A replaced binary reads as "<path> (deleted)".
        let name = exe.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let aswap = name == "aswap"
            || name.starts_with("aswap ")
            || name == ".aswap-wrapped"
            || name.starts_with(".aswap-wrapped ");
        if !aswap || exe == me {
            continue;
        }
        // An environment we can't read could be this store's: count it.
        if process_store(&entry.path()).is_none_or(|store| store == root) {
            others.push(pid);
        }
    }
    others
}

/// The store a process uses, from its environment (as Store::root_from_env).
fn process_store(proc_dir: &Path) -> Option<PathBuf> {
    let environ = std::fs::read(proc_dir.join("environ")).ok()?;
    let var = |key: &str| {
        environ.split(|b| *b == 0).find_map(|entry| {
            let entry = std::str::from_utf8(entry).ok()?;
            entry
                .strip_prefix(key)?
                .strip_prefix('=')
                .map(PathBuf::from)
        })
    };
    let base = var("XDG_DATA_HOME")
        .filter(|p| p.is_absolute())
        .or_else(|| var("HOME").map(|home| home.join(".local/share")))?;
    Some(base.join("aswap"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn login(email: &str, expiry: &str) -> Value {
        json!({"token":{"access_token":"synthetic-a","token_type":"Bearer",
            "refresh_token":"synthetic-r","expiry":expiry,"expires_in":3599},
            "auth_method":"consumer","id_token_email":email})
    }

    #[test]
    fn only_a_personal_refreshable_login_is_pooled() {
        assert!(auth_valid(&login(
            "one@example.com",
            "2026-11-22T02:54:54-05:00"
        )));
        let mut billed = login("one@example.com", "2026-11-22T02:54:54-05:00");
        billed["auth_method"] = "api_key".into();
        assert!(!auth_valid(&billed));
        let mut no_refresh = login("one@example.com", "2026-11-22T02:54:54-05:00");
        no_refresh["token"]["refresh_token"] = "".into();
        assert!(!auth_valid(&no_refresh));
        assert!(!auth_valid(&json!({})));
    }

    #[test]
    fn expiry_is_read_with_nanoseconds_and_offset() {
        let auth = login("one@example.com", "2026-11-22T02:54:54.032434564-05:00");
        assert_eq!(expires_at(&auth), Some(1_795_334_094));
        assert_eq!(expires_at(&json!({"token":{"expiry":"soon"}})), None);
    }

    #[test]
    fn headless_quota_requires_a_supported_stable_version() {
        for version in ["1.1.11\n", "1.5.13\n", "1.5.14\n"] {
            assert!(supports_headless_quota(version.as_bytes()), "{version}");
        }
        for version in ["1.1.10", "1.5.14-dev", "1.5.14.1", "2.0.0", "agy 1.5.14"] {
            assert!(!supports_headless_quota(version.as_bytes()), "{version}");
        }
    }

    #[test]
    fn quota_command_uses_an_isolated_access_only_login() {
        let profile = tempfile::tempdir().unwrap();
        let login_path = profile.path().join(AUTH_FILE);
        let login = login("one@example.com", "2099-01-01T00:00:00Z");
        store::json_write(&login_path, &login).unwrap();
        store::json_write(
            &profile.path().join(APP).join("settings.json"),
            &json!({"useG1Credits": true}),
        )
        .unwrap();
        let response = quota_response_with(profile.path(), 1, |root| {
            let mut command = Command::new("sh");
            command.args([
                "-eu",
                "-c",
                r#"
                test "$PWD/.gemini" = "$1"
                test "$HOME/.gemini" = "$1"
                test "$XDG_CONFIG_HOME" = "$HOME/.config"
                test -z "${DBUS_SESSION_BUS_ADDRESS-}"
                test -z "${GEMINI_API_KEY-}"
                auth="$1/antigravity-cli/antigravity-oauth-token"
                case "$2" in
                --version)
                    test ! -e "$auth"
                    printf '1.5.13\n'
                    ;;
                -p)
                    test "$3 $4 $5" = "/usage --output-format json"
                    grep -q '"access_token": "synthetic-a"' "$auth"
                    if grep -q 'refresh_token' "$auth"; then exit 1; fi
                    grep -q '"useG1Credits": false' "$1/antigravity-cli/settings.json"
                    printf '{"synthetic":true}\n'
                    ;;
                *) exit 1 ;;
                esac
                "#,
                "agy-test",
            ]);
            command.arg(root);
            command
        })
        .unwrap();
        assert_eq!(response, json!({"synthetic": true}));
        assert_eq!(store::json_read::<Value>(&login_path).unwrap(), login);
        let error = quota_response_with(profile.path(), expires_at(&login).unwrap(), |_| {
            panic!("expired access must not start the CLI")
        })
        .unwrap_err();
        assert_eq!(error.kind, "agy-usage-access-stale");
    }

    /// An access token that aged out while no session ran is stale, not
    /// expired: agy renews it from the refresh token on the account's next
    /// run. Only a login without a refresh token is really expired.
    #[test]
    fn aged_out_access_is_stale_while_a_refresh_token_remains() {
        let profile = tempfile::tempdir().unwrap();
        let login_path = profile.path().join(AUTH_FILE);
        let mut login = login("one@example.com", "2026-01-01T00:00:00Z");
        store::json_write(&login_path, &login).unwrap();
        let later = expires_at(&login).unwrap() + 21 * 3600;
        let never = |_: &Path| -> Command { panic!("stale access must not start the CLI") };
        let error = quota_response_with(profile.path(), later, never).unwrap_err();
        assert_eq!(error.kind, "agy-usage-access-stale");
        login["token"]["refresh_token"] = "".into();
        store::json_write(&login_path, &login).unwrap();
        let error = quota_response_with(profile.path(), later, never).unwrap_err();
        assert_eq!(error.kind, "agy-usage-access-expired");
        login["token"]
            .as_object_mut()
            .unwrap()
            .remove("refresh_token");
        store::json_write(&login_path, &login).unwrap();
        let error = quota_response_with(profile.path(), later, never).unwrap_err();
        assert_eq!(error.kind, "agy-usage-access-expired");
    }

    /// A fake agy for renewal: `models` behaves as the real 1.5.13/1.5.14
    /// did against a fake token endpoint (refresh first, rewrite the login
    /// in place, log a refused refresh). $1 is the mode; $2 a scratch dir
    /// outside the sandbox for evidence.
    const FAKE_AGY: &str = r#"
mode=$1; scratch=$2; shift 2
gemini=; log=
for a in "$@"; do
  case "$a" in
    --gemini_dir=*) gemini=${a#--gemini_dir=} ;;
    --log-file=*) log=${a#--log-file=} ;;
  esac
done
case " $* " in *" models "*) ;; *) exit 64 ;; esac
auth="$gemini/antigravity-cli/antigravity-oauth-token"
echo "$mode" >> "$scratch/calls"
grep -q '"refresh_token": "synthetic-r"' "$auth" || exit 65
case "$mode" in
  ok|other-account)
    email=one@example.com; [ "$mode" = other-account ] && email=two@example.com
    printf '{"auth_method":"consumer","id_token_email":"%s","token":{"access_token":"synthetic-renewed","refresh_token":"synthetic-r","token_type":"Bearer","expiry":"2099-01-01T00:00:00Z","expires_in":3599}}' "$email" > "$auth"
    echo 'Error: Eligibility check failed' ;;
  invalid_grant)
    echo 'W1129 browser.go:258] token refresh failed: oauth2: "invalid_grant" "Token has been expired or revoked."' >> "$log"
    echo 'Error: Please sign in to view available models.'; exit 1 ;;
  backend)
    echo 'W1129 browser.go:258] token refresh failed: oauth2: "backend_error"' >> "$log"
    echo 'Error: Please sign in to view available models.'; exit 1 ;;
  stdout-only)
    echo 'token refresh failed: oauth2: "invalid_grant"'; exit 1 ;;
  hang)
    sleep 600 & echo $! > "$scratch/helper"
    sleep 600 ;;
esac
"#;

    struct Fixture {
        _dir: tempfile::TempDir,
        scratch: PathBuf,
        store: store::Store,
        account: store::Account,
        login_path: PathBuf,
    }
    fn fixture(expiry: &str) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let scratch = dir.path().join("scratch");
        std::fs::create_dir(&scratch).unwrap();
        let store = store::Store::open(dir.path().join("store")).unwrap();
        let account = store::Account {
            provider: crate::provider::Provider::Agy,
            label: "one".into(),
        };
        let mut state = store.load().unwrap();
        state.accounts.push(account.clone());
        store.save(&state).unwrap();
        let login_path = store
            .profile(account.provider, &account.label)
            .unwrap()
            .join(AUTH_FILE);
        store::json_write(&login_path, &login("one@example.com", expiry)).unwrap();
        Fixture {
            _dir: dir,
            scratch,
            store,
            account,
            login_path,
        }
    }
    impl Fixture {
        fn renew(&self, mode: &str, at: u64) -> Renewal {
            let scratch = self.scratch.clone();
            let mode = mode.to_owned();
            renew_with(&self.store, &self.account, at, move |gemini| {
                let mut command = Command::new("sh");
                command
                    .args(["-c", FAKE_AGY, "agy-test", &mode])
                    .arg(&scratch)
                    .arg(format!("--gemini_dir={}", gemini.display()));
                command
            })
        }
        fn calls(&self) -> usize {
            std::fs::read_to_string(self.scratch.join("calls"))
                .map(|c| c.lines().count())
                .unwrap_or(0)
        }
        fn profile_login(&self) -> Value {
            store::json_read(&self.login_path).unwrap()
        }
    }
    const STALE: &str = "2026-01-01T00:00:00Z";
    const AFTER: u64 = 1_800_000_000;

    #[test]
    fn a_stale_login_is_renewed_once_and_written_back_newer_only() {
        let f = fixture(STALE);
        let before = f.profile_login();
        assert_eq!(
            f.renew("ok", AFTER),
            Renewal::Renewed {
                expires_at: 4_070_908_800
            }
        );
        assert_eq!(f.calls(), 1);
        let after = f.profile_login();
        assert_eq!(after["token"]["access_token"], "synthetic-renewed");
        assert_eq!(
            after["token"]["refresh_token"],
            before["token"]["refresh_token"]
        );
        assert_eq!(email(&after), Some("one@example.com"));
        // Fresh now: nothing more is asked, whatever the cooldown says.
        assert_eq!(f.renew("ok", AFTER + 3600), Renewal::Skipped(Skip::Fresh));
        assert_eq!(f.calls(), 1);
    }

    #[test]
    fn a_fresh_or_unrefreshable_login_is_never_renewed() {
        let f = fixture("2099-01-01T00:00:00Z");
        assert_eq!(f.renew("ok", AFTER), Renewal::Skipped(Skip::Fresh));
        let f = fixture(STALE);
        let mut login = f.profile_login();
        login["token"]["refresh_token"] = "".into();
        store::json_write(&f.login_path, &login).unwrap();
        assert_eq!(f.renew("ok", AFTER), Renewal::Skipped(Skip::NotRefreshable));
        assert_eq!(f.calls(), 0);
    }

    #[test]
    fn a_renewal_never_overwrites_a_newer_login() {
        let f = fixture(STALE);
        // Another account's login comes back: never adopted.
        assert_eq!(f.renew("other-account", AFTER), Renewal::Unavailable);
        assert_eq!(email(&f.profile_login()), Some("one@example.com"));
        assert_eq!(f.profile_login()["token"]["expiry"], STALE);
        // A session's view wrote a newer login meanwhile: kept as it is.
        let f = fixture(STALE);
        let newest = login("one@example.com", "2099-06-01T00:00:00Z");
        let path = f.login_path.clone();
        let store = &f.store;
        let account = &f.account;
        let renewed = renew_with(store, account, AFTER, |gemini| {
            store::json_write(&path, &newest).unwrap();
            let mut command = Command::new("sh");
            command
                .args(["-c", FAKE_AGY, "agy-test", "ok"])
                .arg(&f.scratch)
                .arg(format!("--gemini_dir={}", gemini.display()));
            command
        });
        assert_eq!(
            renewed,
            Renewal::Renewed {
                expires_at: expires_at(&newest).unwrap()
            }
        );
        assert_eq!(f.profile_login(), newest);
    }

    #[test]
    fn only_an_explicit_invalid_grant_log_line_is_revoked_and_it_sticks() {
        for mode in ["backend", "stdout-only"] {
            let f = fixture(STALE);
            assert_eq!(f.renew(mode, AFTER), Renewal::Unavailable, "{mode}");
            // Within the cooldown it stays unavailable, without asking.
            assert_eq!(f.renew(mode, AFTER + 60), Renewal::Unavailable, "{mode}");
            assert_eq!(f.calls(), 1, "{mode}");
            assert_eq!(f.profile_login()["token"]["expiry"], STALE);
        }
        let f = fixture(STALE);
        assert_eq!(f.renew("invalid_grant", AFTER), Renewal::Revoked);
        // Sticky past the cooldown, with no further requests...
        assert_eq!(f.renew("ok", AFTER + 10 * RENEW_INTERVAL), Renewal::Revoked);
        assert_eq!(f.calls(), 1);
        // ...until the login file changes (re-add or restore).
        store::json_write(
            &f.login_path,
            &login("one@example.com", "2026-11-28T00:00:00Z"),
        )
        .unwrap();
        assert!(matches!(
            f.renew("ok", AFTER + 10 * RENEW_INTERVAL),
            Renewal::Renewed { .. }
        ));
        assert_eq!(f.calls(), 2);
    }

    /// A login that keeps failing is tried again less and less often
    /// (doubling from RENEW_INTERVAL), not on every pass of a 15-minute
    /// timer; a success starts over.
    #[test]
    fn a_failing_renewal_backs_off_across_passes() {
        let f = fixture(STALE);
        let mut at = AFTER;
        for (n, wait) in [(1, 1), (2, 2), (3, 4), (4, 8)] {
            assert_eq!(f.renew("backend", at), Renewal::Unavailable);
            assert_eq!(f.calls(), n);
            let next = at + wait * RENEW_INTERVAL;
            assert_eq!(f.renew("backend", next - 1), Renewal::Unavailable);
            assert_eq!(f.calls(), n, "asked again before {next}");
            assert!(!renewal_may_ask(&f.store, &f.account, next - 1));
            assert_eq!(renewal_retry_at(&f.store, &f.account), next);
            at = next;
        }
        // However many failures, the wait stops growing at RENEW_BACKOFF_MAX.
        let profile = f.store.profile(f.account.provider, "one").unwrap();
        let state: RenewState = store::json_read(&profile.join(RENEW_STATE)).unwrap();
        let many = RenewState {
            attempted_at: at,
            failures: 40,
            ..state
        };
        store::json_write(&profile.join(RENEW_STATE), &many).unwrap();
        assert_eq!(
            renewal_retry_at(&f.store, &f.account),
            at + RENEW_BACKOFF_MAX
        );
        const { assert!(RENEW_BACKOFF_MAX <= 4 * 3600) };
        store::json_write(&profile.join(RENEW_STATE), &state).unwrap();
        assert!(matches!(f.renew("ok", at), Renewal::Renewed { .. }));
        // Fresh again; once stale, the next failure waits one interval.
        std::fs::write(&f.login_path, login("one@example.com", STALE).to_string()).unwrap();
        let later = at + 3600;
        assert_eq!(f.renew("backend", later), Renewal::Unavailable);
        assert_eq!(
            renewal_retry_at(&f.store, &f.account),
            later + RENEW_INTERVAL
        );
    }

    #[test]
    fn renewals_cool_down_per_account_and_run_one_at_a_time() {
        let f = fixture(STALE);
        assert_eq!(f.renew("backend", AFTER), Renewal::Unavailable);
        assert_eq!(
            f.renew("ok", AFTER + RENEW_INTERVAL - 1),
            Renewal::Unavailable
        );
        assert_eq!(f.calls(), 1);
        assert!(matches!(
            f.renew("ok", AFTER + RENEW_INTERVAL),
            Renewal::Renewed { .. }
        ));
        assert_eq!(f.calls(), 2);
        // Another renewal of this store is running: skip, ask nothing.
        let f = fixture(STALE);
        let _other = f.store.agy_renew_lock().unwrap().unwrap();
        assert_eq!(f.renew("ok", AFTER), Renewal::Skipped(Skip::Busy));
        assert_eq!(f.calls(), 0);
    }

    /// Two callers race: the second passed its first checks before the
    /// first renewal began, and takes the lock only after it ended. It must
    /// see that renewal and ask nothing: one token request in all.
    #[test]
    fn two_concurrent_renewals_of_one_account_make_one_request() {
        let f = std::sync::Arc::new(fixture(STALE));
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let (checked_tx, checked_rx) = std::sync::mpsc::channel::<()>();
        let second = {
            let f = std::sync::Arc::clone(&f);
            std::thread::spawn(move || {
                BEFORE_RENEW_LOCK.with(|hook| {
                    *hook.borrow_mut() = Some(Box::new(move || {
                        checked_tx.send(()).unwrap();
                        done_rx.recv().unwrap();
                    }));
                });
                f.renew("ok", AFTER)
            })
        };
        checked_rx.recv().unwrap();
        assert!(matches!(f.renew("ok", AFTER), Renewal::Renewed { .. }));
        done_tx.send(()).unwrap();
        let late = second.join().unwrap();
        assert_eq!(late, Renewal::Skipped(Skip::Fresh));
        assert_eq!(f.calls(), 1);
    }

    /// The sandbox holding the whole login lives in the private store root
    /// (0700), and a renewal sweeps leftovers older than an hour.
    #[test]
    fn renewal_sandboxes_live_in_the_store_and_leftovers_are_swept() {
        use std::os::unix::fs::PermissionsExt;
        let f = fixture(STALE);
        let dir = f.store.root.join(RENEW_SANDBOXES);
        std::fs::create_dir_all(dir.join("renew-leftover")).unwrap();
        std::fs::create_dir_all(dir.join("renew-recent")).unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(2 * 3600);
        std::fs::File::open(dir.join("renew-leftover"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        let scratch = f.scratch.clone();
        let renewed = renew_with(&f.store, &f.account, AFTER, move |gemini| {
            std::fs::write(scratch.join("sandbox"), gemini.display().to_string()).unwrap();
            let mut command = Command::new("sh");
            command
                .args(["-c", FAKE_AGY, "agy-test", "ok"])
                .arg(&scratch)
                .arg(format!("--gemini_dir={}", gemini.display()));
            command
        });
        assert!(matches!(renewed, Renewal::Renewed { .. }));
        let used = std::fs::read_to_string(f.scratch.join("sandbox")).unwrap();
        assert!(Path::new(&used).starts_with(&dir), "{used}");
        assert!(
            !Path::new(&used).exists(),
            "the sandbox outlived its renewal"
        );
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        assert!(!dir.join("renew-leftover").exists());
        assert!(dir.join("renew-recent").exists());
    }

    #[test]
    fn a_tail_starting_exactly_at_a_line_keeps_that_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, "aaaa\nbbbb\ncccc\n").unwrap();
        // The last 10 bytes start exactly at "bbbb".
        assert_eq!(tail(&path, 10).unwrap().0, "bbbb\ncccc\n");
        // One byte more: "\nbbbb..." also keeps bbbb; one less cuts it.
        assert_eq!(tail(&path, 11).unwrap().0, "bbbb\ncccc\n");
        assert_eq!(tail(&path, 9).unwrap().0, "cccc\n");
    }

    fn follow(store: &store::Store) {
        let settings = crate::coordination::Settings {
            host: Some("synthetic-owner".into()),
            ..Default::default()
        };
        store::json_write(&store.root.join("coordination.json"), &settings).unwrap();
    }
    fn ok_agy(scratch: &Path) -> impl Fn(&Path) -> Command + use<> {
        let scratch = scratch.to_owned();
        move |gemini| {
            let mut command = Command::new("sh");
            command
                .args(["-c", FAKE_AGY, "agy-test", "ok"])
                .arg(&scratch)
                .arg(format!("--gemini_dir={}", gemini.display()));
            command
        }
    }

    /// agy logins are never shared today, so a sync follower's agy logins
    /// are its own: it keeps renewing them, in the store it follows with too.
    #[test]
    fn a_follower_still_renews_its_own_agy_login() {
        let f = fixture(STALE);
        follow(&f.store);
        assert!(matches!(f.renew("ok", AFTER), Renewal::Renewed { .. }));
        assert_eq!(f.calls(), 1);
        let f = fixture(STALE);
        follow(&f.store);
        let pass = renew_idle_with(&f.store, AFTER, ok_agy(&f.scratch), |_| ()).unwrap();
        assert!(
            matches!(pass[0].outcome, Renewal::Renewed { .. }),
            "{pass:?}"
        );
    }

    /// A login an owner sent is renewed by that owner only: never by a
    /// usage check or an idle pass here.
    #[test]
    fn a_login_received_from_an_owner_is_never_renewed_here() {
        let f = fixture(STALE);
        let profile = f.store.profile(f.account.provider, "one").unwrap();
        std::fs::write(profile.join(FROM_OWNER), b"").unwrap();
        assert_eq!(f.renew("ok", AFTER), Renewal::Skipped(Skip::FromOwner));
        // Nor is it a recovery pass's renewal candidate.
        assert!(!renewal_may_ask(&f.store, &f.account, AFTER));
        let mut read = Vec::new();
        let pass = renew_idle_with(&f.store, AFTER, ok_agy(&f.scratch), |a| {
            read.push(a.label.clone())
        })
        .unwrap();
        assert_eq!(
            pass,
            [IdleRenewal {
                label: "one".into(),
                outcome: Renewal::Skipped(Skip::FromOwner),
                read: false,
            }]
        );
        assert!(read.is_empty());
        assert_eq!(f.calls(), 0);
    }

    /// The owner's idle pass renews every login no session runs that
    /// expires within IDLE_MARGIN (already stale, or soon), one at a time,
    /// and reads each live one's usage; a login good for longer, one a
    /// session runs, one cooling down and one with nothing to renew from
    /// are left alone.
    #[test]
    fn the_idle_pass_renews_logins_expiring_soon_and_reads_them() {
        let f = fixture(STALE);
        let rfc = |at: u64| {
            chrono::DateTime::from_timestamp(at as i64, 0)
                .unwrap()
                .to_rfc3339()
        };
        let add = |label: &str, login: Value| {
            let account = store::Account {
                provider: crate::provider::Provider::Agy,
                label: label.into(),
            };
            let mut state = f.store.load().unwrap();
            state.accounts.push(account.clone());
            f.store.save(&state).unwrap();
            let profile = f.store.profile(account.provider, label).unwrap();
            store::json_write(&profile.join(AUTH_FILE), &login).unwrap();
            account
        };
        add(
            "soon",
            login("one@example.com", &rfc(AFTER + IDLE_MARGIN - 60)),
        );
        add(
            "later",
            login("one@example.com", &rfc(AFTER + IDLE_MARGIN + 600)),
        );
        let live = add("live", login("one@example.com", STALE));
        let mut unrenewable = login("one@example.com", STALE);
        unrenewable["token"]["refresh_token"] = "".into();
        add("unrenewable", unrenewable);
        let cooling = add("cooling", login("one@example.com", STALE));
        let profile = f.store.profile(cooling.provider, "cooling").unwrap();
        store::json_write(
            &profile.join(RENEW_STATE),
            &RenewState {
                attempted_at: AFTER - 60,
                ..Default::default()
            },
        )
        .unwrap();
        let _lease = {
            let _lock = f.store.lock().unwrap();
            crate::live::register(&f.store, &live).unwrap()
        };
        let mut read = Vec::new();
        let pass = renew_idle_with(&f.store, AFTER, ok_agy(&f.scratch), |account| {
            read.push(account.label.clone())
        })
        .unwrap();
        let outcome = |label: &str| {
            pass.iter()
                .find(|r| r.label == label)
                .map(|r| (r.outcome, r.read))
        };
        let renewed = Renewal::Renewed {
            expires_at: 4_070_908_800,
        };
        assert_eq!(outcome("one"), Some((renewed, true)));
        assert_eq!(outcome("soon"), Some((renewed, true)));
        assert_eq!(
            outcome("later"),
            Some((Renewal::Skipped(Skip::Fresh), true))
        );
        assert_eq!(
            outcome("live"),
            Some((Renewal::Skipped(Skip::LiveSession), false))
        );
        assert_eq!(
            outcome("unrenewable"),
            Some((Renewal::Skipped(Skip::NotRefreshable), false))
        );
        assert_eq!(
            outcome("cooling"),
            Some((Renewal::Skipped(Skip::Cooldown), false))
        );
        assert_eq!(f.calls(), 2, "one request per renewed login");
        assert_eq!(read, ["one", "soon", "later"]);
    }

    #[test]
    fn a_live_session_is_never_renewed_under_it() {
        let f = fixture(STALE);
        let _lease = {
            let _lock = f.store.lock().unwrap();
            crate::live::register(&f.store, &f.account).unwrap()
        };
        assert_eq!(f.renew("ok", AFTER), Renewal::Skipped(Skip::LiveSession));
        assert_eq!(f.calls(), 0);
    }

    #[test]
    fn a_hung_renewal_is_killed_with_its_whole_process_group() {
        let f = fixture(STALE);
        let started = Instant::now();
        assert_eq!(f.renew("hang", AFTER), Renewal::Unavailable);
        assert!(started.elapsed() < RENEW_DEADLINE + Duration::from_secs(5));
        let helper: i32 = std::fs::read_to_string(f.scratch.join("helper"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let gone = (0..50).any(|_| {
            // SAFETY: signal 0 only checks that the pid exists.
            let alive = unsafe { libc::kill(helper, 0) } == 0
                && !std::fs::read_to_string(format!("/proc/{helper}/stat"))
                    .is_ok_and(|s| s.contains(") Z "));
            if alive {
                std::thread::sleep(Duration::from_millis(100));
            }
            !alive
        });
        assert!(gone, "the helper outlived the deadline");
    }

    /// A newest model step longer than the tail that is read is read in
    /// full, never left to an older step (from before a /model change), and
    /// only a model step's "model" counts.
    #[test]
    fn a_cut_or_non_model_step_never_names_the_session_model() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let old = r#"{"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","model":"gemini-4-neon-high"}"#;
        let huge = format!(
            r#"{{"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","content":"{}","model":"claude-sonnet-4-6"}}"#,
            "x".repeat(300 * 1024)
        );
        // Longer than the usual tail: read further back, never older.
        std::fs::write(&path, format!("{old}\n{huge}\n")).unwrap();
        assert_eq!(
            transcript_model(&path).as_deref(),
            Some("claude-sonnet-4-6")
        );
        // Later steps without a model, past the tail: the newest step that
        // names one is still the one found.
        let later = format!(
            "{old}\n{}\n",
            r#"{"type":"GENERIC","source":"MODEL","status":"DONE","content":"zz"}"#
                .replace("zz", &"z".repeat(300 * 1024))
        );
        std::fs::write(&path, later).unwrap();
        assert_eq!(
            transcript_model(&path).as_deref(),
            Some("gemini-4-neon-high")
        );
        let user_model =
            r#"{"type":"USER_INPUT","source":"USER","status":"DONE","model":"claude-sonnet-4-6"}"#;
        std::fs::write(&path, format!("{old}\n{user_model}\n")).unwrap();
        assert_eq!(
            transcript_model(&path).as_deref(),
            Some("gemini-4-neon-high")
        );
    }

    #[test]
    fn the_session_model_is_the_newest_transcript_step_that_names_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        assert_eq!(transcript_model(&path), None);
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"USER_INPUT","source":"USER","status":"DONE","content":"hi"}"#, "\n",
                r#"{"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","model":"gemini-4-neon-high"}"#, "\n",
                r#"{"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","model":"claude-sonnet-4-6"}"#, "\n",
                r#"{"type":"TOOL","source":"MODEL","status":"DONE"}"#, "\n",
                "not json\n",
            ),
        )
        .unwrap();
        assert_eq!(
            transcript_model(&path).as_deref(),
            Some("claude-sonnet-4-6")
        );
    }

    #[test]
    fn only_a_user_turn_after_launch_is_a_new_turn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let since: std::time::SystemTime =
            chrono::DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z")
                .unwrap()
                .into();
        let step = |kind: &str, at: &str| {
            format!(r#"{{"type":"{kind}","source":"USER","status":"DONE","created_at":"{at}"}}"#)
        };
        assert!(!user_turn_since(&path, since));
        let before = [
            step("USER_INPUT", "2029-12-31T23:00:00Z"),
            step("PLANNER_RESPONSE", "2030-01-01T00:00:05Z"),
        ]
        .join("\n");
        std::fs::write(&path, &before).unwrap();
        assert!(!user_turn_since(&path, since));
        std::fs::write(
            &path,
            before + "\n" + &step("USER_INPUT", "2030-01-01T00:00:03Z"),
        )
        .unwrap();
        assert!(user_turn_since(&path, since));
    }

    /// A launch resuming a conversation is judged by the family that
    /// conversation last ran, when no --model names one; --model wins.
    #[test]
    fn a_launch_takes_its_family_from_model_else_the_resumed_conversation() {
        let home = tempfile::tempdir().unwrap();
        let id = "0b0b0b0b-1111-4222-8333-444455556666";
        let path = transcript(home.path(), id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","model":"claude-sonnet-4-6"}"#
                .to_owned()
                + "\n",
        )
        .unwrap();
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let family = |a: &[&str]| launch_family(&args(a), home.path());
        assert_eq!(family(&["--conversation", id]), Some(Family::ThirdParty));
        assert_eq!(
            family(&[&format!("--conversation={id}")]),
            Some(Family::ThirdParty)
        );
        assert_eq!(
            family(&["--conversation", id, "--model", "gemini-3-pro"]),
            Some(Family::Gemini)
        );
        // Unknown: a new conversation, a missing transcript, a malformed id.
        assert_eq!(family(&[]), None);
        assert_eq!(
            family(&["--conversation", "0c0c0c0c-1111-4222-8333-444455556666"]),
            None
        );
        assert_eq!(family(&["--conversation", "../../etc"]), None);
    }

    /// A transcript that is not a regular file (a symlink, even to a real
    /// transcript or /dev/zero, or a FIFO no one writes) names no model
    /// and never blocks or reads without end.
    #[test]
    fn only_a_regular_transcript_file_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.jsonl");
        std::fs::write(
            &real,
            r#"{"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","model":"claude-sonnet-4-6"}"#
                .to_owned()
                + "\n",
        )
        .unwrap();
        assert_eq!(
            transcript_model(&real).as_deref(),
            Some("claude-sonnet-4-6")
        );
        let link = dir.path().join("link.jsonl");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(transcript_model(&link), None);
        let zero = dir.path().join("zero.jsonl");
        std::os::unix::fs::symlink("/dev/zero", &zero).unwrap();
        assert_eq!(transcript_model(&zero), None);
        let fifo = dir.path().join("fifo.jsonl");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(transcript_model(&fifo)).unwrap());
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap(),
            None,
            "a FIFO must not block"
        );
    }

    #[test]
    fn a_newer_view_login_of_the_same_account_is_adopted() {
        let profile = login("one@example.com", "2026-11-22T02:00:00Z");
        let refreshed = login("one@example.com", "2026-11-22T03:00:00Z");
        assert!(newer_view_login(&refreshed, &profile).is_some());
        assert!(newer_view_login(&profile, &refreshed).is_none());
        let other = login("two@example.com", "2026-11-22T04:00:00Z");
        assert!(newer_view_login(&other, &profile).is_none());
        let mut signed_out = refreshed.clone();
        signed_out["token"]["refresh_token"] = "".into();
        assert!(newer_view_login(&signed_out, &profile).is_none());
    }

    #[test]
    fn quota_notices_and_prose() {
        for notice in [
            "model gemini-3.1-pro is out of quota until 4:00 pm",
            "quota exhausted",
            "quota exhausted. it resets in 2h",
            "resource_exhausted",
            "error: 429 resource_exhausted",
            // Antigravity CLI 1.5.14, whole and wrapped at 80 columns.
            "\u{26a0} individual quota reached. please upgrade your subscription to increase your limits. resets in 1h23m53s.",
            "\u{26a0} individual quota reached. please upgrade your subscription to increase your",
            "\u{26a0}\u{fe0f} individual quota reached.",
        ] {
            assert!(limit_notice(notice), "{notice}");
        }
        for prose in [
            "the model is out of quota until tomorrow, they said",
            "what does resource_exhausted mean?",
            "quota exhausted? not yet",
            // Quoted by an agent message, or wrapped onto a row of its own.
            "> <hc from=\"tB2\">tB2 hit an error: individual quota reached. please upgrade",
            "individual quota reached. please upgrade your subscription to increase your",
            "tC3 is out again: its neon quota is reached, resetting in about 1h24m",
        ] {
            assert!(!limit_notice(prose), "{prose}");
        }
    }

    #[test]
    fn the_conversation_flag_in_every_form() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let id = "00000000-0000-4000-8000-0000000000c1";
        for named in [
            args(&["--model", "m", "--conversation", id]),
            args(&[&format!("--conversation={id}")]),
            args(&["-conversation", id, "-i", "hi"]),
        ] {
            assert_eq!(conversation_arg(&named), Some(id), "{named:?}");
        }
        for unnamed in [args(&["--model", "m"]), args(&["--", "--conversation", id])] {
            assert_eq!(conversation_arg(&unnamed), None, "{unnamed:?}");
        }
        assert!(conversation_id(id));
        for bad in [
            "../../etc",
            "000000000000400080000000000000c1",
            "00000000-0000-4000-8000-0000000000c/",
        ] {
            assert!(!conversation_id(bad), "{bad}");
        }
    }

    #[test]
    fn a_native_conversation_is_copied_in_once_and_never_changed() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let (native, home) = (t.path().join("native"), t.path().join("home"));
        let id = "00000000-0000-4000-8000-0000000000c1";
        let app = native.join(APP);
        let logs = app.join("brain").join(id).join(".system_generated/logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(logs.join("transcript.jsonl"), "{\"type\":\"USER_INPUT\"}\n").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", app.join("brain").join(id).join("link")).unwrap();
        std::fs::create_dir_all(app.join("annotations")).unwrap();
        std::fs::write(
            app.join("annotations").join(format!("{id}.pbtxt")),
            "synthetic",
        )
        .unwrap();
        std::fs::create_dir_all(app.join("conversations")).unwrap();
        let db = app.join("conversations").join(format!("{id}.db"));
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; CREATE TABLE t(x); INSERT INTO t VALUES ('synthetic');",
        )
        .unwrap();
        let before = std::fs::read(&db).unwrap();
        // Absent here, unknown ids and malformed ones: nothing.
        assert!(
            !import_conversation(&native, &home, "00000000-0000-4000-8000-000000000000").unwrap()
        );
        assert!(!import_conversation(&native, &home, "../x").unwrap());
        assert!(!home.exists());
        assert!(import_conversation(&native, &home, id).unwrap());
        assert_eq!(
            std::fs::read(&db).unwrap(),
            before,
            "the original is untouched"
        );
        let to = home.join(APP);
        assert_eq!(
            std::fs::read_to_string(transcript(&home, id)).unwrap(),
            "{\"type\":\"USER_INPUT\"}\n"
        );
        assert!(
            !to.join("brain").join(id).join("link").exists(),
            "links stay out"
        );
        assert_eq!(
            std::fs::read_to_string(to.join("annotations").join(format!("{id}.pbtxt"))).unwrap(),
            "synthetic"
        );
        // Committed WAL rows are in the copy.
        let copy =
            rusqlite::Connection::open(to.join("conversations").join(format!("{id}.db"))).unwrap();
        let x: String = copy.query_row("SELECT x FROM t", [], |r| r.get(0)).unwrap();
        assert_eq!(x, "synthetic");
        let mode = std::fs::metadata(to.join("conversations").join(format!("{id}.db")))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0);
        assert!(std::fs::read_dir(&to).unwrap().flatten().all(|e| {
            !e.file_name()
                .to_string_lossy()
                .starts_with(".aswap-import-")
        }));
        // Already here: never again, never overwritten.
        std::fs::write(transcript(&home, id), "resumed\n").unwrap();
        assert!(!import_conversation(&native, &home, id).unwrap());
        assert_eq!(
            std::fs::read_to_string(transcript(&home, id)).unwrap(),
            "resumed\n"
        );
        drop(conn);
        // The same directory is not an import.
        assert!(!import_conversation(&home, &home, id).unwrap());
    }

    #[test]
    fn a_conversation_open_in_a_native_agy_is_refused() {
        let t = tempfile::tempdir().unwrap();
        let (native, home) = (t.path().join("native"), t.path().join("home"));
        let id = "00000000-0000-4000-8000-0000000000c1";
        let app = native.join(APP);
        std::fs::create_dir_all(app.join("brain").join(id)).unwrap();
        std::fs::create_dir_all(app.join("presence")).unwrap();
        let lock = std::fs::File::create(app.join("presence").join(format!("{id}.lock"))).unwrap();
        assert!(import_conversation(&native, &home, id).is_err());
        assert!(!home.join(APP).join("brain").join(id).exists());
        drop(lock);
        assert!(import_conversation(&native, &home, id).unwrap());
    }

    #[test]
    fn error_ids_under_notices() {
        assert_eq!(
            error_id("error id: 0000aaaa-0000-4000-8000-00000000000a-18"),
            Some("0000aaaa-0000-4000-8000-00000000000a-18")
        );
        for row in [
            "error id:",
            "error id: see the log",
            "error: 429",
            "limits. resets in 1h23m45s.",
        ] {
            assert_eq!(error_id(row), None, "{row}");
        }
    }

    #[test]
    fn only_model_work_after_a_notice_is_progress() {
        let t = tempfile::tempdir().unwrap();
        let transcript = t.path().join("transcript.jsonl");
        let notice =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let entry = |kind: &str, status: &str, at: &str| {
            json!({"type":kind,"status":status,"created_at":at,"source":"MODEL"}).to_string()
        };
        let before = "2027-01-15T08:00:00Z"; // before the notice
        let after = "2027-01-15T08:00:30Z";
        let write = |lines: &[String]| std::fs::write(&transcript, lines.join("\n")).unwrap();
        write(&[entry("PLANNER_RESPONSE", "DONE", before)]);
        assert!(!worked_since(&transcript, notice));
        write(&[
            entry("SYSTEM_MESSAGE", "DONE", after),
            entry("GENERIC", "ERROR", after),
        ]);
        assert!(
            !worked_since(&transcript, notice),
            "errors and system messages are not work"
        );
        write(&[
            entry("SYSTEM_MESSAGE", "DONE", after),
            entry("GENERIC", "DONE", after),
        ]);
        assert!(worked_since(&transcript, notice));
        write(&[entry("USER_INPUT", "DONE", after)]);
        assert!(worked_since(&transcript, notice));
        assert!(!worked_since(&t.path().join("missing"), notice));
    }

    #[test]
    fn a_killed_runs_login_is_swept_and_a_live_ones_kept() {
        let t = tempfile::tempdir().unwrap();
        let runtimes = t.path().join("runtimes/agy");
        let view = |name: &str| {
            let path = runtimes.join("one").join(name);
            std::fs::create_dir_all(path.join(APP)).unwrap();
            std::fs::write(path.join(AUTH_FILE), "{}").unwrap();
            std::fs::write(path.join(crate::shared::VIEW_LIFETIME_LOCK), "").unwrap();
            path
        };
        let killed = view("run-killed");
        let live = view("run-live");
        let held = std::fs::File::open(live.join(crate::shared::VIEW_LIFETIME_LOCK)).unwrap();
        fs2::FileExt::lock_exclusive(&held).unwrap();
        sweep_finished_views(&runtimes);
        assert!(!killed.join(AUTH_FILE).exists());
        assert!(live.join(AUTH_FILE).exists());
    }

    #[test]
    fn locked_run_is_never_touched_even_when_oauth_token_is_absent() {
        let t = tempfile::tempdir().unwrap();
        let runtimes = t.path().join("runtimes/agy");
        let make = |name: &str| {
            let path = runtimes.join("one").join(name);
            let app = path.join(APP);
            std::fs::create_dir_all(&app).unwrap();
            for f in DISPOSABLE_INDEX_FILES {
                std::fs::write(app.join(f), b"index-data").unwrap();
            }
            std::fs::write(path.join(crate::shared::VIEW_LIFETIME_LOCK), "").unwrap();
            path
        };
        let live_no_token = make("run-live-no-token");
        let ended_no_token = make("run-ended-no-token");
        // Verify neither has an oauth token.
        assert!(!live_no_token.join(AUTH_FILE).exists());
        assert!(!ended_no_token.join(AUTH_FILE).exists());

        let held =
            std::fs::File::open(live_no_token.join(crate::shared::VIEW_LIFETIME_LOCK)).unwrap();
        fs2::FileExt::lock_exclusive(&held).unwrap();

        sweep_finished_views(&runtimes);

        for f in DISPOSABLE_INDEX_FILES {
            assert!(
                live_no_token.join(APP).join(f).exists(),
                "locked run must keep {f} even without oauth token"
            );
            assert!(
                !ended_no_token.join(APP).join(f).exists(),
                "ended run without oauth token must sweep {f}"
            );
        }
    }

    #[test]
    fn sweep_holds_lifetime_lock_while_unlinking_all_four_files() {
        let t = tempfile::tempdir().unwrap();
        let runtimes = t.path().join("runtimes/agy");
        let path = runtimes.join("one").join("run-ended");
        let app = path.join(APP);
        std::fs::create_dir_all(&app).unwrap();
        for f in DISPOSABLE_INDEX_FILES {
            std::fs::write(app.join(f), b"data").unwrap();
        }
        let lock_path = path.join(crate::shared::VIEW_LIFETIME_LOCK);
        std::fs::write(&lock_path, "").unwrap();

        let mut observed = Vec::new();
        sweep_finished_views_with(
            &runtimes,
            |_| false,
            |view, name| {
                assert_eq!(view, path.as_path());
                let probe = std::fs::File::open(&lock_path).unwrap();
                let err = fs2::FileExt::try_lock_exclusive(&probe).unwrap_err();
                assert_eq!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock,
                    "lifetime lock must be held while unlinking {name}"
                );
                observed.push(name.to_string());
            },
        );

        assert_eq!(observed.len(), DISPOSABLE_INDEX_FILES.len());
        for f in DISPOSABLE_INDEX_FILES {
            assert!(observed.iter().any(|n| n == f), "missing callback for {f}");
            assert!(!app.join(f).exists(), "{f} should have been removed");
        }
        // Lock must be released once sweep finishes.
        let after = std::fs::File::open(&lock_path).unwrap();
        fs2::FileExt::try_lock_exclusive(&after).unwrap();
    }

    #[test]
    fn sweep_only_removes_four_exact_regular_names_never_wildcards_or_symlinks() {
        use std::os::unix::fs::symlink;

        let t = tempfile::tempdir().unwrap();
        let runtimes = t.path().join("runtimes/agy");
        let outside = t.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();

        // 1. Unlocked run with exact 4 files + wildcard lookalikes.
        let exact_run = runtimes.join("one").join("run-exact");
        let exact_app = exact_run.join(APP);
        std::fs::create_dir_all(&exact_app).unwrap();
        std::fs::write(exact_run.join(crate::shared::VIEW_LIFETIME_LOCK), "").unwrap();
        for f in DISPOSABLE_INDEX_FILES {
            std::fs::write(exact_app.join(f), b"disposable").unwrap();
        }
        let lookalikes = [
            "conversation_summaries.db.bak",
            "conversation_summaries.db-journal",
            "conversation_summaries.db2",
            "jetbox_summaries_proto.pb.tmp",
            "settings.json",
            "other.db",
        ];
        for f in lookalikes {
            std::fs::write(exact_app.join(f), b"keep-me").unwrap();
        }

        // 2. Unlocked run where index entries are symlinks to external files.
        let symlink_file_run = runtimes.join("one").join("run-symlink-file");
        let symlink_file_app = symlink_file_run.join(APP);
        std::fs::create_dir_all(&symlink_file_app).unwrap();
        std::fs::write(symlink_file_run.join(crate::shared::VIEW_LIFETIME_LOCK), "").unwrap();
        let external_db = outside.join("real-summaries.db");
        std::fs::write(&external_db, b"precious-external").unwrap();
        symlink(
            &external_db,
            symlink_file_app.join("conversation_summaries.db"),
        )
        .unwrap();

        // 3. Unlocked run where antigravity-cli itself is a symlink to external dir.
        let external_app = outside.join("external-app");
        std::fs::create_dir_all(&external_app).unwrap();
        for f in DISPOSABLE_INDEX_FILES {
            std::fs::write(external_app.join(f), b"external-data").unwrap();
        }
        std::fs::write(external_app.join(AUTH_NAME), b"{}").unwrap();
        let symlink_app_run = runtimes.join("one").join("run-symlink-app");
        std::fs::create_dir_all(&symlink_app_run).unwrap();
        std::fs::write(symlink_app_run.join(crate::shared::VIEW_LIFETIME_LOCK), "").unwrap();
        symlink(&external_app, symlink_app_run.join(APP)).unwrap();

        // 4. Run where .aswap-active is a symlink (fail closed) or missing.
        let external_lock = outside.join("fake-lock");
        std::fs::write(&external_lock, "").unwrap();
        let symlink_lock_run = runtimes.join("one").join("run-symlink-lock");
        std::fs::create_dir_all(symlink_lock_run.join(APP)).unwrap();
        std::fs::write(
            symlink_lock_run.join(APP).join("conversation_summaries.db"),
            b"keep",
        )
        .unwrap();
        symlink(
            &external_lock,
            symlink_lock_run.join(crate::shared::VIEW_LIFETIME_LOCK),
        )
        .unwrap();

        let no_lock_run = runtimes.join("one").join("run-no-lock");
        std::fs::create_dir_all(no_lock_run.join(APP)).unwrap();
        std::fs::write(
            no_lock_run.join(APP).join("conversation_summaries.db"),
            b"keep",
        )
        .unwrap();

        sweep_finished_views(&runtimes);

        for f in DISPOSABLE_INDEX_FILES {
            assert!(!exact_app.join(f).exists(), "exact {f} must be removed");
        }
        for f in lookalikes {
            assert_eq!(
                std::fs::read(exact_app.join(f)).unwrap(),
                b"keep-me",
                "lookalike {f} must not be removed"
            );
        }
        assert!(
            symlink_file_app
                .join("conversation_summaries.db")
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink(),
            "symlinked index entry must not be removed"
        );
        assert_eq!(std::fs::read(&external_db).unwrap(), b"precious-external");
        for f in DISPOSABLE_INDEX_FILES {
            assert_eq!(
                std::fs::read(external_app.join(f)).unwrap(),
                b"external-data",
                "must never follow symlinked antigravity-cli for {f}"
            );
        }
        assert_eq!(std::fs::read(external_app.join(AUTH_NAME)).unwrap(), b"{}");
        assert!(
            symlink_lock_run
                .join(APP)
                .join("conversation_summaries.db")
                .exists(),
            "symlinked .aswap-active must fail closed"
        );
        assert!(
            no_lock_run
                .join(APP)
                .join("conversation_summaries.db")
                .exists(),
            "missing .aswap-active must fail closed"
        );
    }

    #[test]
    fn sweep_skips_orphaned_live_view_and_nonblocking_fifo_lock() {
        let t = tempfile::tempdir().unwrap();
        let runtimes = t.path().join("runtimes/agy");

        // 1. Unlocked view with an orphaned live provider process must be kept.
        let orphan = runtimes.join("one").join("run-orphan-live");
        std::fs::create_dir_all(orphan.join(APP)).unwrap();
        std::fs::write(orphan.join(crate::shared::VIEW_LIFETIME_LOCK), "").unwrap();
        for f in DISPOSABLE_INDEX_FILES {
            std::fs::write(orphan.join(APP).join(f), b"in-use").unwrap();
        }

        // 2. View whose .aswap-active is a FIFO must not block and must be kept.
        let fifo_run = runtimes.join("one").join("run-fifo-lock");
        std::fs::create_dir_all(fifo_run.join(APP)).unwrap();
        std::fs::write(
            fifo_run.join(APP).join("conversation_summaries.db"),
            b"keep",
        )
        .unwrap();
        let fifo_path = fifo_run.join(crate::shared::VIEW_LIFETIME_LOCK);
        let c_path = std::ffi::CString::new(fifo_path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: c_path is a valid NUL-terminated path for mkfifo.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);

        sweep_finished_views_with(&runtimes, |v| v == orphan.as_path(), |_, _| {});

        for f in DISPOSABLE_INDEX_FILES {
            assert!(
                orphan.join(APP).join(f).exists(),
                "orphaned live view must not lose {f}"
            );
        }
        assert!(
            fifo_run
                .join(APP)
                .join("conversation_summaries.db")
                .exists()
        );
    }

    #[test]
    fn remove_view_ephemera_refuses_replaced_directory_with_different_lock_inode() {
        let t = tempfile::tempdir().unwrap();
        let view = t.path().join("run-orig");
        std::fs::create_dir_all(view.join(APP)).unwrap();
        let orig_lock = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(view.join(crate::shared::VIEW_LIFETIME_LOCK))
            .unwrap();
        fs2::FileExt::lock_exclusive(&orig_lock).unwrap();

        // Replace `view` with a brand-new directory carrying a distinct lock inode.
        let moved = t.path().join("run-moved");
        std::fs::rename(&view, &moved).unwrap();
        std::fs::create_dir_all(view.join(APP)).unwrap();
        std::fs::write(view.join(crate::shared::VIEW_LIFETIME_LOCK), "").unwrap();
        std::fs::write(view.join(APP).join("conversation_summaries.db"), b"new").unwrap();

        remove_view_ephemera(&view, &orig_lock);

        assert_eq!(
            std::fs::read(view.join(APP).join("conversation_summaries.db")).unwrap(),
            b"new",
            "replaced view with a different .aswap-active inode must not be cleaned"
        );
    }

    #[test]
    fn conversation_flags_name_the_session() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(names_session(&args(&["--conversation", "x"])));
        assert!(names_session(&args(&["--conversation=x"])));
        assert!(names_session(&args(&["-c"])));
        assert!(!names_session(&args(&["--model", "m"])));
    }

    #[test]
    fn prepare_view_symlinks_agents_skills_when_gemini_skills_missing() {
        let t = tempfile::tempdir().unwrap();
        let user_home = t.path();
        let gemini_home = user_home.join(".gemini");
        let agents_skills = user_home.join(".agents").join("skills");
        std::fs::create_dir_all(&gemini_home).unwrap();
        std::fs::create_dir_all(&agents_skills).unwrap();
        let view = user_home.join("view");
        std::fs::create_dir_all(&view).unwrap();

        prepare_view(&view, &gemini_home).unwrap();

        assert_eq!(
            std::fs::read_link(view.join("skills")).unwrap(),
            agents_skills
        );
    }

    #[test]
    fn prepare_view_prefers_gemini_skills_over_agents_skills() {
        let t = tempfile::tempdir().unwrap();
        let user_home = t.path();
        let gemini_home = user_home.join(".gemini");
        let gemini_skills = gemini_home.join("skills");
        let agents_skills = user_home.join(".agents").join("skills");
        std::fs::create_dir_all(&gemini_skills).unwrap();
        std::fs::create_dir_all(&agents_skills).unwrap();
        let view = user_home.join("view");
        std::fs::create_dir_all(&view).unwrap();

        prepare_view(&view, &gemini_home).unwrap();

        assert_eq!(
            std::fs::read_link(view.join("skills")).unwrap(),
            gemini_skills
        );
    }
}
