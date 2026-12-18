use crate::{
    Error, Result, Safe,
    store::{self, Account, Store},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fmt,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(
    Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize, clap::ValueEnum,
)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Claude,
    Codex,
    /// Google's Antigravity CLI, signed in with a personal Google account
    /// (see `crate::agy`).
    Agy,
}
impl Provider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
        }
    }
    /// The provider named by [`Self::as_str`], if this release knows it.
    pub fn from_name(name: &str) -> Option<Self> {
        [Self::Claude, Self::Codex, Self::Agy]
            .into_iter()
            .find(|provider| provider.as_str() == name)
    }
    pub fn auth_file(self) -> &'static str {
        match self {
            Self::Claude => ".credentials.json",
            Self::Codex => "auth.json",
            Self::Agy => crate::agy::AUTH_FILE,
        }
    }
    pub fn env_var(self) -> &'static str {
        match self {
            Self::Claude => "CLAUDE_CONFIG_DIR",
            Self::Codex => "CODEX_HOME",
            // agy takes its root as a flag (`--gemini_dir`, see `command`);
            // this variable is the one aswap sets for its plugin secrets.
            Self::Agy => "XDG_CONFIG_HOME",
        }
    }
    pub fn current_home(self) -> Result<PathBuf> {
        if self == Self::Agy {
            let p = crate::agy::current_home()?;
            store::no_links(&p)?;
            return Ok(p);
        }
        let p = std::env::var_os(self.env_var())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or(home()?.join(match self {
                Self::Claude => ".claude",
                Self::Codex => ".codex",
                Self::Agy => unreachable!("handled above"),
            }));
        store::no_links(&p)?;
        Ok(p)
    }
    /// `ASWAP_CLAUDE_BIN`/`ASWAP_CODEX_BIN` name the real provider binary, so a
    /// `claude` on PATH may itself be a wrapper around `aswap run claude`.
    pub fn bin_var(self) -> &'static str {
        match self {
            Self::Claude => "ASWAP_CLAUDE_BIN",
            Self::Codex => "ASWAP_CODEX_BIN",
            Self::Agy => "ASWAP_AGY_BIN",
        }
    }
    pub fn command(self, profile: &Path) -> Command {
        self.command_with_bin(profile, None)
    }
    pub(crate) fn command_with_bin(self, profile: &Path, pinned: Option<&Path>) -> Command {
        let bin = pinned
            .map(|path| path.as_os_str().to_owned())
            .unwrap_or_else(|| {
                std::env::var_os(self.bin_var())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| self.as_str().into())
            });
        let mut cmd = Command::new(&bin);
        // PATH may contain a provider wrapper that invokes aswap. Tell it this
        // launch is already supervised so it executes the native CLI directly.
        cmd.env(self.bin_var(), &bin);
        if self == Self::Agy {
            // The view is agy's whole root, and without a session bus the
            // login stays the view's own file. Everything else (HOME, the
            // XDG directories, the runtime directory) is the user's.
            cmd.arg(format!("--gemini_dir={}", profile.display()));
            cmd.env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
            for key in crate::agy::SCRUBBED {
                cmd.env_remove(key);
            }
        } else {
            cmd.env(self.env_var(), profile);
        }
        if self == Self::Claude && std::env::var_os("CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG").is_none()
        {
            // aswap intentionally resumes conversations across swapped Claude
            // accounts; suppress Claude Code's cross-account ownership modal
            // (`tengu_serene_hammock` / `tengu_snuggly_meadow`) unless the
            // caller explicitly set CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG.
            cmd.env("CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG", "1");
        }
        // Prevent inherited credentials/config overrides from defeating account isolation.
        for key in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
            "CLAUDE_SECURESTORAGE_CONFIG_DIR",
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            "CODEX_API_KEY",
            "CODEX_AUTH_JSON",
            "CODEX_REMOTE_TOKEN",
            "CODEX_REMOTE_URL",
            "CODEX_ACCESS_TOKEN",
            "CODEX_REFRESH_TOKEN_URL_OVERRIDE",
            "CODEX_APP_SERVER_LOGIN_CLIENT_ID",
            "CLAUDE_CODE_CUSTOM_OAUTH_URL",
            "CLAUDE_CODE_OAUTH_CLIENT_ID",
            "ANTHROPIC_BASE_URL",
        ] {
            cmd.env_remove(key);
        }
        if self == Self::Codex {
            cmd.args(["-c", "cli_auth_credentials_store=\"file\""]);
        }
        // SAFETY: umask is async-signal-safe; it changes only the forked child.
        unsafe {
            cmd.pre_exec(|| {
                libc::umask(0o077);
                Ok(())
            });
        }
        cmd
    }
}
impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
pub fn home() -> Result<PathBuf> {
    let p = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or(Error("HOME must be set"))?;
    if !p.is_absolute() {
        return Err(Error("HOME must be absolute"));
    }
    Ok(p)
}
pub(crate) fn global_config(profile: &Path, default: bool) -> Result<PathBuf> {
    let legacy = profile.join(".config.json");
    store::no_links(&legacy)?;
    let global = if default
        && std::env::var_os("CLAUDE_CONFIG_DIR")
            .filter(|s| !s.is_empty())
            .is_none()
    {
        home()?.join(".claude.json")
    } else {
        profile.join(".claude.json")
    };
    if legacy.is_file()
        && (legacy
            .metadata()
            .safe("cannot inspect Claude config")?
            .len()
            > 0
            || !global.exists())
    {
        Ok(legacy)
    } else {
        Ok(global)
    }
}
fn auth_valid(provider: Provider, value: &Value) -> bool {
    let string = |v: Option<&Value>| v.and_then(Value::as_str).is_some_and(|s| !s.is_empty());
    match provider {
        Provider::Claude => string(value.pointer("/claudeAiOauth/accessToken")),
        Provider::Codex => {
            string(value.pointer("/tokens/access_token")) || string(value.get("OPENAI_API_KEY"))
        }
        Provider::Agy => crate::agy::auth_valid(value),
    }
}
pub fn validate_auth(provider: Provider, bytes: &[u8]) -> Result<()> {
    let value: Value =
        serde_json::from_slice(bytes).safe("invalid credential JSON; contents redacted")?;
    if !auth_valid(provider, &value) {
        return Err(Error(
            "unsupported or missing credentials; use a file-based provider login first",
        ));
    }
    Ok(())
}
pub fn add(store: &Store, provider: Provider, name: &str) -> Result<Account> {
    store::label(name)?;
    let _lock = store.lock()?;
    let mut state = store.load()?;
    if state
        .accounts
        .iter()
        .any(|a| a.provider == provider && a.label == name)
    {
        return Err(Error("account already exists"));
    }
    let source = store.provider_home(provider)?;
    if provider == Provider::Agy {
        // An older aswap can't read state.json once it holds an agy account.
        let others = crate::agy::other_builds(&store.root);
        if !others.is_empty() {
            eprintln!("aswap: other aswap builds are running: pids {others:?}");
            return Err(Error(
                "restart every aswap process on this build before adding an agy account",
            ));
        }
    }
    let bytes = if provider == Provider::Agy {
        // agy rewrites its login in place: read it only once it parses, and
        // never write to it.
        let login = crate::agy::read_settled(&source.join(provider.auth_file()))?;
        serde_json::to_vec(&login).safe("cannot encode the agy login")?
    } else {
        store::read_private(&source.join(provider.auth_file()))?
    };
    validate_auth(provider, &bytes)?;
    let target = store.profile(provider, name)?;
    if target.exists() {
        return Err(Error("profile already exists; refusing to overwrite"));
    }
    store::private_dir(&target)?;
    let result = (|| {
        // A pending login left under this label by an earlier account is stale.
        crate::refresh::discard_pending(
            store,
            &Account {
                provider,
                label: name.to_owned(),
            },
        );
        store::atomic(&target.join(provider.auth_file()), &bytes)?;
        if provider == Provider::Claude {
            let path = global_config(&source, true)?;
            if path.exists() {
                let source: Value = store::json_read(&path)?;
                let mut config = serde_json::json!({"hasCompletedOnboarding":true});
                config.as_object_mut().unwrap().extend(
                    crate::shared::account_config(&source)
                        .as_object()
                        .unwrap()
                        .clone(),
                );
                store::json_write(&target.join(".claude.json"), &config)?;
            }
        } else if provider == Provider::Codex {
            store::atomic(
                &target.join("config.toml"),
                b"cli_auth_credentials_store = \"file\"\n",
            )?;
        }
        let account = Account {
            provider,
            label: name.to_owned(),
        };
        state.accounts.push(account.clone());
        state
            .active
            .entry(provider)
            .or_insert_with(|| name.to_owned());
        store.save(&state)?;
        Ok(account)
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&target);
    }
    result
}
/// Activate a stored login. Never follow Home Manager symlinks or replace unreadable config.
pub fn switch(store: &Store, provider: Provider, name: &str, activate: bool) -> Result<Account> {
    // A token refresh holds the account's refresh lock and then needs the
    // store lock: while one runs, let go of the store lock and try again.
    let end = std::time::Instant::now() + std::time::Duration::from_secs(120);
    loop {
        match switch_once(store, provider, name, activate) {
            Err(Error(crate::refresh::BUSY)) if std::time::Instant::now() < end => {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            result => return result,
        }
    }
}
fn switch_once(store: &Store, provider: Provider, name: &str, activate: bool) -> Result<Account> {
    let _lock = store.lock()?;
    let mut state = store.load()?;
    let account = store.account(&state, provider, Some(name))?;
    if activate {
        activate_profile(store, &account)?;
    }
    state.active.insert(provider, name.to_owned());
    store.save(&state)?;
    Ok(account)
}
/// How many live-login backups a provider keeps (oldest pruned).
const LIVE_BACKUPS: usize = 20;
fn tokens(provider: Provider, auth: &Value) -> (Option<&str>, Option<&str>) {
    let (refresh, access) = match provider {
        Provider::Claude => ("/claudeAiOauth/refreshToken", "/claudeAiOauth/accessToken"),
        Provider::Codex => ("/tokens/refresh_token", "/tokens/access_token"),
        Provider::Agy => ("/token/refresh_token", "/token/access_token"),
    };
    let token = |path| {
        auth.pointer(path)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    (token(refresh), token(access))
}
fn credential(provider: Provider, auth: &Value) -> Option<String> {
    let (refresh, access) = tokens(provider, auth);
    Some(crate::refresh::bytes_hash(refresh.or(access)?.as_bytes()))
}
/// Bind both tokens, independent of JSON formatting and mutable metadata.
pub(crate) fn credential_pair(provider: Provider, auth: &Value) -> Option<String> {
    let pair = tokens(provider, auth);
    if pair == (None, None) {
        return None;
    }
    Some(crate::refresh::bytes_hash(&serde_json::to_vec(&pair).ok()?))
}
/// Native Codex OAuth access tokens embed their issue time. Expiry alone
/// cannot order generations, and Claude's opaque access token has no such
/// evidence. These claims are read from the local native login, never used
/// here to authenticate a token or accept one from an untrusted source.
fn codex_issued_at(auth: &Value) -> Option<u64> {
    let jwt = auth.pointer("/tokens/access_token")?.as_str()?;
    let (header, rest) = jwt.split_once('.')?;
    let (payload, signature) = rest.split_once('.')?;
    if header.is_empty() || signature.is_empty() || signature.contains('.') {
        return None;
    }
    let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
    let issued = claims.get("iat")?.as_u64()?;
    (issued > 0 && issued < claims.get("exp")?.as_u64()?).then_some(issued)
}
/// What aswap last put in this live auth file. The older record format lacks
/// a token pair and time, so it can still be read but cannot prove freshness.
#[derive(serde::Serialize, serde::Deserialize)]
struct Activation {
    slot: PathBuf,
    label: String,
    credential: String,
    pair: Option<String>,
    activated_at: Option<u64>,
}
impl Activation {
    fn precedes(&self, provider: Provider, saved: &Value, live: &Value) -> bool {
        if provider != Provider::Codex || self.pair.is_none() {
            return false;
        }
        let (Some(activated), Some(base), Some(issued)) = (
            self.activated_at,
            codex_issued_at(saved),
            codex_issued_at(live),
        ) else {
            return false;
        };
        let now = crate::now();
        self.pair == credential_pair(provider, saved)
            && self.pair != credential_pair(provider, live)
            && issued > activated.max(base)
            && issued <= now
            && crate::refresh::expires_at(provider, live).is_some_and(|expiry| expiry > now)
    }
}
/// A live slot's identity: its auth file with the directory canonical.
fn slot(auth_path: &std::path::Path) -> std::path::PathBuf {
    let dir = auth_path.parent().unwrap_or(std::path::Path::new("."));
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_owned());
    dir.join(auth_path.file_name().unwrap_or_default())
}
fn activation_path(
    store: &Store,
    provider: Provider,
    slot: &std::path::Path,
) -> std::path::PathBuf {
    let hash: String =
        ring::digest::digest(&ring::digest::SHA256, slot.as_os_str().as_encoded_bytes())
            .as_ref()
            .iter()
            .take(16)
            .map(|b| format!("{b:02x}"))
            .collect();
    store
        .root
        .join("live-activations")
        .join(format!("{}-{hash}.json", provider.as_str()))
}
fn read_activation(
    store: &Store,
    provider: Provider,
    slot: &std::path::Path,
) -> Option<Activation> {
    let record: Activation = store::json_read(&activation_path(store, provider, slot)).ok()?;
    (record.slot == slot).then_some(record)
}
/// Beside a backup: which account's stored login it was compared with, and
/// that login's credential then (for `restore` to tell whether the profile
/// changed since).
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct BackupNote {
    label: Option<String>,
    profile_credential: Option<String>,
    profile_pair: Option<String>,
}
const BACKUP_NOTE: &str = "aswap-backup.json";
/// Write `bytes` (and Claude's config) into a new private backup directory.
fn back_up(
    store: &Store,
    provider: Provider,
    prefix: &str,
    bytes: &[u8],
    config: Option<&Value>,
    note: &BackupNote,
) -> Result<std::path::PathBuf> {
    let backups = store.root.join("live-backups").join(provider.as_str());
    store::private_dir(&backups)?;
    let backup = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(&backups)
        .safe("cannot preserve outgoing login")?;
    store::atomic(&backup.path().join(provider.auth_file()), bytes)?;
    if let Some(config) = config {
        store::json_write(&backup.path().join(".claude.json"), config)?;
    }
    store::json_write(&backup.path().join(BACKUP_NOTE), note)?;
    let backup = backup.keep();
    if matches!(
        prefix,
        "before-switch-" | "before-reauth-" | VIEW_LOGIN_HELD | VIEW_LOGIN_KEPT
    ) {
        prune_backups(&backups, &backup, prefix);
    }
    Ok(backup)
}
/// A profile's login and config, and its authoritative account key.
fn stored(store: &Store, account: &Account) -> Result<(Value, Option<String>)> {
    let profile = store.profile(account.provider, &account.label)?;
    let saved: Value = store::json_read(&profile.join(account.provider.auth_file()))?;
    let config: Value =
        store::json_read(&profile.join(".claude.json")).unwrap_or_else(|_| serde_json::json!({}));
    let key = crate::identity::account_key(account.provider, &saved, &config);
    Ok((saved, key))
}
/// The outgoing login of one live slot (`auth_path`), before an activation
/// replaces it.
///
/// It is always backed up. Automatic adoption also needs a matching
/// activation record, matching account and baseline across the write set,
/// and issuance evidence that the live login came after activation.
fn preserve_live(
    store: &Store,
    target: &Account,
    bytes: &[u8],
    config: Option<&Value>,
    auth_path: &std::path::Path,
) -> Result<()> {
    validate_auth(target.provider, bytes)?;
    let provider = target.provider;
    let current: Value =
        serde_json::from_slice(bytes).safe("invalid live credential JSON; contents redacted")?;
    let empty = serde_json::json!({});
    let live_key = crate::identity::account_key(provider, &current, config.unwrap_or(&empty));
    let accounts: Vec<Account> = store
        .load()?
        .accounts
        .into_iter()
        .filter(|a| a.provider == provider)
        .collect();
    // The same account's profiles (aliases included), by authoritative key.
    let mut same = Vec::new();
    if live_key.is_some() {
        for account in &accounts {
            let (saved, key) = stored(store, account)?;
            if key == live_key {
                same.push((account.clone(), saved));
            }
        }
    }
    let record = read_activation(store, provider, &slot(auth_path));
    let rotated = record.as_ref().and_then(|record| {
        let (account, saved) = same.iter().find(|(a, _)| a.label == record.label)?;
        record
            .precedes(provider, saved, &current)
            .then_some(account.clone())
    });
    let compared = rotated
        .clone()
        .or_else(|| same.first().map(|(a, _)| a.clone()));
    let compared_auth = compared.as_ref().and_then(|a| {
        same.iter()
            .find(|(b, _)| b.label == a.label)
            .map(|(_, saved)| saved)
    });
    let note = BackupNote {
        label: compared.as_ref().map(|a| a.label.clone()),
        profile_credential: compared_auth.and_then(|saved| credential(provider, saved)),
        profile_pair: compared_auth.and_then(|saved| credential_pair(provider, saved)),
    };
    let backup = back_up(store, provider, "before-switch-", bytes, config, &note)?;
    if let Some(account) = rotated {
        // Under the store lock: only try (lock order; switch retries).
        let _refresh = store
            .try_refresh_lock(&account)?
            .ok_or(Error(crate::refresh::BUSY))?;
        let baseline = record.as_ref().and_then(|record| record.pair.as_ref());
        let aliases = crate::refresh::aliases(store, &account)?;
        let mut safe = !crate::refresh::pending_exists(store, &account);
        for alias in &aliases {
            let (saved, key) = stored(store, alias)?;
            safe &= key == live_key
                && credential_pair(provider, &saved).as_ref() == baseline
                && !crate::refresh::pending_exists(store, alias);
        }
        if safe {
            return crate::refresh::install_login(store, &account, &aliases, &current);
        }
    }
    let restore = format!(
        "aswap restore {provider} <label> --from {}",
        backup.display()
    );
    match &compared {
        Some(account) => eprintln!(
            "aswap: the live {provider} login of {} isn't provably newer than its stored login, so it was not saved; it is in {}. Restore it with: {restore}",
            account.label,
            backup.display()
        ),
        None => eprintln!(
            "aswap: the live {provider} login isn't a known account here; saved it to {}. Restore it with: {restore}",
            backup.display()
        ),
    }
    Ok(())
}
/// What became of a provider login made inside a run's launch view.
#[derive(Debug)]
pub(crate) enum ViewLogin {
    /// It is the profile's login now.
    Installed,
    /// Not saved yet (a token refresh or pending rotation holds the
    /// account, or saving failed); the next sync tries again.
    Held(&'static str),
    /// Never saved: not provably this profile's account, or this host takes
    /// its logins from another.
    Refused(&'static str),
}
/// A complete provider login in a launch view, as a native login writes
/// it: one with a real refresh token. aswap's own launch copy never has
/// one (Codex's is empty, Claude's holds [`crate::refresh::OWNER_MANAGED`]),
/// so a launch copy is never mistaken for a login.
pub(crate) fn native_login(provider: Provider, auth: &Value) -> bool {
    if provider == Provider::Agy {
        return false;
    }
    let (refresh, access) = tokens(provider, auth);
    access.is_some() && refresh.is_some_and(|r| r != crate::refresh::OWNER_MANAGED)
}
/// The profile login a view login would become: the profile's file with
/// only the provider's own login replaced (Claude's MCP OAuth in the view
/// is the store-wide record's), or the view's login when there is none.
fn as_profile_login(provider: Provider, saved: Option<&Value>, login: &Value) -> Value {
    match (provider, saved) {
        (Provider::Claude, Some(saved)) => {
            let mut next = saved.clone();
            next["claudeAiOauth"] = login["claudeAiOauth"].clone();
            next
        }
        (Provider::Claude, None) => {
            serde_json::json!({"claudeAiOauth": login["claudeAiOauth"].clone()})
        }
        _ => login.clone(),
    }
}
/// Backs up a login made inside `account`'s view that wasn't saved:
/// `held` ones (to be saved later) and the rest have separate budgets.
pub(crate) fn back_up_view_login(
    store: &Store,
    account: &Account,
    login: &Value,
    config: &Value,
    held: bool,
) -> Result<PathBuf> {
    let provider = account.provider;
    let saved = stored(store, account).ok().map(|(saved, _)| saved);
    let next = as_profile_login(provider, saved.as_ref(), login);
    back_up(
        store,
        provider,
        if held {
            VIEW_LOGIN_HELD
        } else {
            VIEW_LOGIN_KEPT
        },
        &serde_json::to_vec(&next).safe("cannot encode the run's login")?,
        (provider == Provider::Claude).then_some(config),
        &BackupNote {
            label: Some(account.label.clone()),
            profile_credential: saved.as_ref().and_then(|s| credential(provider, s)),
            profile_pair: saved.as_ref().and_then(|s| credential_pair(provider, s)),
        },
    )
}
/// Saves a login made inside `account`'s launch view (`login`, with the
/// view's Claude `config`) as that profile's login, when it provably is the
/// same account. It backs nothing up (the caller does, once). Caller holds
/// the store lock and no launch-view lock (the install hands the new login
/// to every view of the account).
pub(crate) fn adopt_view_login(
    store: &Store,
    account: &Account,
    login: &Value,
    config: &Value,
) -> Result<ViewLogin> {
    let provider = account.provider;
    let bytes = serde_json::to_vec(login).safe("cannot encode the run's login")?;
    validate_auth(provider, &bytes)?;
    if !native_login(provider, login) {
        return Err(Error("not a provider login"));
    }
    let (saved, saved_key) = stored(store, account)?;
    let next = as_profile_login(provider, Some(&saved), login);
    if credential_pair(provider, &next) == credential_pair(provider, &saved) {
        return Ok(ViewLogin::Installed);
    }
    if crate::coordination::follower(store)? {
        return Ok(ViewLogin::Refused(
            "this host takes its logins from another; sign in there",
        ));
    }
    let key = crate::identity::account_key(provider, login, config);
    if saved_key.is_none() || key.is_none() {
        return Ok(ViewLogin::Refused("aswap can't tell which account it is"));
    }
    if key != saved_key {
        return Ok(ViewLogin::Refused("it is a different account"));
    }
    // Under the store lock: only try (lock order).
    let Some(_refresh) = store.try_refresh_lock(account)? else {
        return Ok(ViewLogin::Held(
            "a token refresh of that account is running",
        ));
    };
    let aliases = crate::refresh::aliases(store, account)?;
    if crate::refresh::pending_exists(store, account)
        || crate::refresh::require_clear_aliases(store, &aliases).is_err()
    {
        return Ok(ViewLogin::Held("that account has a rotation pending"));
    }
    if crate::refresh::install_login(store, account, &aliases, &next).is_err() {
        return Ok(ViewLogin::Held("saving it failed"));
    }
    Ok(ViewLogin::Installed)
}
/// Backups of logins made inside a run: ones to be saved later, and ones
/// never saved (separate budgets, so refusals never prune a held login).
const VIEW_LOGIN_HELD: &str = "view-login-held-";
const VIEW_LOGIN_KEPT: &str = "view-login-kept-";
/// Keep the newest `LIVE_BACKUPS` backups named `prefix` (and `keep`).
fn prune_backups(dir: &std::path::Path, keep: &std::path::Path, prefix: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut backups: Vec<(std::time::SystemTime, std::path::PathBuf)> = entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(prefix))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    backups.sort();
    let excess = backups.len().saturating_sub(LIVE_BACKUPS);
    for (_, path) in backups.into_iter().take(excess) {
        if path != keep {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}
/// `aswap restore <provider> <label> --from <backup> [--force]`: install a
/// backed-up live login as that account's login, as a refresh would. It
/// must be the same account. Without `force` it refuses when a rotation is
/// pending, or when the profile's login changed since the backup was made
/// (it may be newer). The replaced login (and any pending copy) is backed
/// up first (its directory is returned; None: the account already held
/// that login, nothing changed).
pub fn restore(
    store: &Store,
    provider: Provider,
    label: &str,
    from: &std::path::Path,
    force: bool,
) -> Result<(Account, Option<std::path::PathBuf>)> {
    let _lock = store.lock()?;
    require_native_credential_writes(store)?;
    let state = store.load()?;
    let account = store.account(&state, provider, Some(label))?;
    store::no_links(from)?;
    let bytes = store::read_private(&from.join(provider.auth_file()))?;
    validate_auth(provider, &bytes)?;
    let backup: Value =
        serde_json::from_slice(&bytes).safe("invalid backup JSON; contents redacted")?;
    let empty = serde_json::json!({});
    let backup_config: Value =
        store::json_read(&from.join(".claude.json")).unwrap_or(empty.clone());
    let (saved, saved_key) = stored(store, &account)?;
    let backup_key = crate::identity::account_key(provider, &backup, &backup_config);
    if backup_key.is_none() || backup_key != saved_key {
        return Err(Error(
            "the backup isn't a login of that account; use aswap add for a different account",
        ));
    }
    let _refresh = store
        .try_refresh_lock(&account)?
        .ok_or(Error(crate::refresh::BUSY))?;
    let pending = crate::refresh::pending_exists(store, &account);
    let saved_pair = credential_pair(provider, &saved);
    if saved_pair.is_some() && credential_pair(provider, &backup) == saved_pair && !pending {
        // Already that account's login: nothing to replace.
        return Ok((account, None));
    }
    let note: BackupNote = store::json_read(&from.join(BACKUP_NOTE)).unwrap_or_default();
    let noted = note.profile_pair.is_some() || note.profile_credential.is_some();
    let unchanged = if let Some(pair) = note.profile_pair {
        saved_pair.as_ref() == Some(&pair)
    } else {
        note.profile_credential == credential(provider, &saved)
    };
    if !force && pending {
        return Err(Error(
            "that account has a pending rotated login (newer than the backup); --force replaces it (it is backed up first)",
        ));
    }
    if !force && !noted {
        return Err(Error(
            "this backup doesn't record the account's login when it was made (made before agy.9, or the account had none), so aswap can't tell which is newer; --force replaces it (it is backed up first)",
        ));
    }
    if !force && !unchanged {
        return Err(Error(
            "that account's login changed since the backup and may be newer; --force replaces it (it is backed up first)",
        ));
    }
    let aliases = crate::refresh::aliases(store, &account)?;
    crate::refresh::require_clear_aliases(store, &aliases)?;
    // Back up what is replaced: the profile's login and any pending copy.
    let profile = store.profile(provider, label)?;
    let current = store::read_private(&profile.join(provider.auth_file()))?;
    let config: Option<Value> = store::json_read(&profile.join(".claude.json")).ok();
    let replaced = back_up(
        store,
        provider,
        "before-restore-",
        &current,
        config.as_ref(),
        &BackupNote {
            label: Some(label.to_owned()),
            profile_credential: credential(provider, &saved),
            profile_pair: saved_pair,
        },
    )?;
    for (n, copy) in crate::refresh::pending_paths(store, &account)
        .into_iter()
        .filter(|p| p.exists())
        .enumerate()
    {
        let bytes = store::read_private(&copy)?;
        store::atomic(&replaced.join(format!("pending-{n}.json")), &bytes)?;
    }
    crate::refresh::install_login(store, &account, &aliases, &backup)?;
    Ok((account, Some(replaced)))
}
/// What `aswap reauth` did.
#[derive(Debug, serde::Serialize)]
pub struct Reauth {
    pub account: Account,
    /// The new login's account, as a short hash.
    pub identity: String,
    /// The profile's account before, as a short hash, when it was another.
    pub previous_identity: Option<String>,
    /// Where the replaced login was backed up.
    pub replaced_login_backup: PathBuf,
}
/// The lock a running reauth holds inside its private login directory.
const REAUTH_LOCK: &str = ".aswap-reauth.lock";
/// Removes private login directories an interrupted reauth left behind:
/// each one whose lock no running reauth holds.
fn sweep_reauth_dirs(parent: &Path) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        // A directory under a minute old may be a reauth just starting.
        let young = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|m| m.elapsed().ok())
            .is_none_or(|age| age.as_secs() < 60);
        if young {
            continue;
        }
        let free = match std::fs::OpenOptions::new()
            .write(true)
            .open(path.join(REAUTH_LOCK))
        {
            Ok(lock) => fs2::FileExt::try_lock_exclusive(&lock).is_ok(),
            // Never locked: left before its lock was taken.
            Err(_) => true,
        };
        if free && path.starts_with(parent) {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}
/// An account key, shortened for display: never an email or a token.
fn short(key: &str) -> String {
    key.chars().take(8).collect()
}
/// `aswap reauth <provider> <label> [--allow-different]`: runs the
/// provider's own login (`claude auth login`, `codex login`) in a fresh
/// private directory, then installs the new login as that profile's,
/// keeping its label, settings and history. A login of another account
/// is refused unless `allow_different`. Running sessions of the account
/// get the new login as a token refresh would hand it out.
pub fn reauth(
    store: &Store,
    provider: Provider,
    label: &str,
    allow_different: bool,
) -> Result<Reauth> {
    if provider == Provider::Agy {
        return Err(Error(
            "agy signs in inside its own session: run `aswap run agy` on that account and sign in there; a newer login there is saved to the profile",
        ));
    }
    let account = {
        let _lock = store.lock()?;
        let state = store.load()?;
        store.account(&state, provider, Some(label))?
    };
    if crate::coordination::follower(store)? {
        return Err(Error(
            "this host takes its logins from another; run aswap reauth there",
        ));
    }
    // A fresh private directory for the provider's own login: never the
    // profile, a view or the live home. It holds its own lock while in use;
    // ones left by an interrupted reauth are removed.
    let parent = store.root.join("reauth");
    store::private_dir(&parent)?;
    sweep_reauth_dirs(&parent);
    let dir = tempfile::Builder::new()
        .prefix(&format!("{provider}-"))
        .tempdir_in(&parent)
        .safe("cannot create a private login directory")?;
    let in_use = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.path().join(REAUTH_LOCK))
        .safe("cannot lock the private login directory")?;
    fs2::FileExt::lock_exclusive(&in_use).safe("cannot lock the private login directory")?;
    if provider == Provider::Claude {
        store::json_write(
            &dir.path().join(".claude.json"),
            &serde_json::json!({"hasCompletedOnboarding": true}),
        )?;
    } else {
        store::atomic(
            &dir.path().join("config.toml"),
            b"cli_auth_credentials_store = \"file\"\n",
        )?;
    }
    let mut command = provider.command(dir.path());
    command.args(match provider {
        Provider::Claude => &["auth", "login"][..],
        _ => &["login"][..],
    });
    // Ctrl-C belongs to the login: aswap ignores it meanwhile, so it
    // still cleans up; the login itself gets the default.
    // SAFETY: signal() only changes this process's disposition; the
    // pre_exec hook runs in the forked child, where signal() is
    // async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            Ok(())
        });
    }
    let previous = unsafe { libc::signal(libc::SIGINT, libc::SIG_IGN) };
    let status = command.status();
    unsafe {
        libc::signal(libc::SIGINT, previous);
    }
    let status = status.safe("cannot start the provider's login")?;
    if !status.success() {
        return Err(Error(
            "the provider's login did not finish; nothing changed",
        ));
    }
    let path = dir.path().join(provider.auth_file());
    if !path.exists() {
        return Err(Error(match provider {
            Provider::Codex => {
                "codex saved no login file (it may have used the keyring); nothing changed"
            }
            _ => "the provider's login saved no login file; nothing changed",
        }));
    }
    let bytes = store::read_private(&path)?;
    validate_auth(provider, &bytes)?;
    let login: Value =
        serde_json::from_slice(&bytes).safe("invalid login JSON; contents redacted")?;
    if !native_login(provider, &login) {
        return Err(Error("the new login has no refresh token; nothing changed"));
    }
    let config: Value = store::json_read(&dir.path().join(".claude.json"))
        .unwrap_or_else(|_| serde_json::json!({}));
    let key = crate::identity::account_key(provider, &login, &config).ok_or(Error(
        "aswap can't tell which account the new login is; nothing changed",
    ))?;
    // The refresh lock first, then the store lock (lock order).
    let _refresh = store.refresh_lock(&account)?;
    let _lock = store.lock()?;
    let state = store.load()?;
    let account = store.account(&state, provider, Some(label))?;
    let (saved, saved_key) = stored(store, &account)?;
    let same = saved_key.as_deref() == Some(key.as_str());
    if !same {
        eprintln!(
            "aswap: the new login is account {}; {provider}:{label} was {}",
            short(&key),
            saved_key.as_deref().map_or("unknown".into(), short)
        );
        if !allow_different {
            return Err(Error(
                "the new login is a different account; nothing changed (--allow-different replaces it)",
            ));
        }
        // An unresolved usage-limit reset is keyed by this label: its
        // reconciliation or verification would read the new account.
        if provider == Provider::Codex {
            let log = crate::reset::load(store)?;
            if log.pending.as_ref().is_some_and(|p| p.label == label)
                || log.verifying.as_ref().is_some_and(|v| v.label == label)
            {
                return Err(Error(
                    "this profile has an unresolved usage reset (pending, or being verified); let it finish, or end it with `aswap auto codex reset dismiss`, before signing in another account; nothing changed",
                ));
            }
        }
    }
    // Only the same account's aliases share its login.
    let aliases = if same {
        let aliases = crate::refresh::aliases(store, &account)?;
        crate::refresh::require_clear_aliases(store, &aliases)?;
        aliases
    } else {
        Vec::new()
    };
    let profile = store.profile(provider, label)?;
    let own_config = profile.join(".claude.json");
    let current_config: Option<Value> = store::json_read(&own_config).ok();
    let replaced = back_up(
        store,
        provider,
        "before-reauth-",
        &store::read_private(&profile.join(provider.auth_file()))?,
        current_config.as_ref(),
        &BackupNote {
            label: Some(label.to_owned()),
            profile_credential: credential(provider, &saved),
            profile_pair: credential_pair(provider, &saved),
        },
    )?;
    let mut next = saved.clone();
    match provider {
        // The rest of the profile's file (MCP OAuth of older releases) stays.
        Provider::Claude => next["claudeAiOauth"] = login["claudeAiOauth"].clone(),
        _ => next = login,
    }
    crate::refresh::forget_backoff(store, &account);
    // The login first, then its account fields. If those can't be written,
    // the replaced login goes back, so the profile never holds one
    // account's login under another's fields.
    crate::refresh::install_login(store, &account, &aliases, &next)?;
    let fields = (|| -> Result<()> {
        if provider != Provider::Claude {
            return Ok(());
        }
        // The new login's account fields replace the profile's; its other
        // settings stay.
        let mut merged = current_config.unwrap_or_else(|| serde_json::json!({}));
        if let Some(object) = merged.as_object_mut() {
            object.retain(|k, _| !crate::shared::account_key(k));
            if let Some(fresh) = crate::shared::account_config(&config).as_object() {
                object.extend(fresh.clone());
            }
        }
        store::json_write(&own_config, &merged)
    })();
    if let Err(error) = fields {
        let _ = crate::refresh::install_login(store, &account, &aliases, &saved);
        return Err(error);
    }
    // Keyed by the account the profile names now.
    crate::refresh::forget_backoff(store, &account);
    crate::usage::login_replaced(store, &account, same)?;
    Ok(Reauth {
        account,
        identity: short(&key),
        previous_identity: (!same).then(|| saved_key.as_deref().map_or("unknown".into(), short)),
        replaced_login_backup: replaced,
    })
}
fn require_native_credential_writes(store: &Store) -> Result<()> {
    if store.legacy_compatibility() {
        return Err(Error(
            "legacy compatibility disables live activation and credential restore on the shared store",
        ));
    }
    Ok(())
}
pub fn activate_profile(store: &Store, account: &Account) -> Result<()> {
    require_native_credential_writes(store)?;
    let provider = account.provider;
    let profile = store.profile(provider, &account.label)?;
    // A rotation of the incoming account saved only in its pending copy is
    // installed first, so activation never puts the revoked login live.
    {
        let _refresh = store
            .try_refresh_lock(account)?
            .ok_or(Error(crate::refresh::BUSY))?;
        crate::refresh::recover_pending(store, account)?;
    }
    let bytes = store::read_private(&profile.join(provider.auth_file()))?;
    validate_auth(provider, &bytes)?;
    let dest = store.provider_home(provider)?;
    let auth_path = dest.join(provider.auth_file());
    store::no_links(&auth_path)?;
    let old_auth = if auth_path.exists() {
        Some(store::read_private(&auth_path)?)
    } else {
        None
    };
    // Construct the merged config before writing either file.
    let mut old_config = None;
    let config = if provider == Provider::Claude {
        let path = global_config(&dest, true)?;
        let old: Option<Value> = if path.exists() {
            Some(store::json_read(&path)?)
        } else {
            None
        };
        old_config = old.clone();
        let mut merged = old.unwrap_or(serde_json::json!({}));
        if !merged.is_object() {
            return Err(Error("Claude config must be an object; refusing overwrite"));
        }
        let saved_path = profile.join(".claude.json");
        let saved: Value = if saved_path.exists() {
            store::json_read(&saved_path)?
        } else {
            serde_json::json!({})
        };
        if let Some(identity) = saved.get("oauthAccount") {
            merged["oauthAccount"] = identity.clone();
        } else {
            merged.as_object_mut().unwrap().remove("oauthAccount");
        }
        Some((path, merged))
    } else {
        None
    };
    if let Some(old) = &old_auth {
        preserve_live(store, account, old, old_config.as_ref(), &auth_path)?;
    }
    // Read again: saving the outgoing login may just have installed the
    // CLI's rotation into this very profile (switching to the live account).
    let bytes = store::read_private(&profile.join(provider.auth_file()))?;
    validate_auth(provider, &bytes)?;
    store::atomic(&auth_path, &bytes)?;
    if let Some((path, value)) = config
        && let Err(e) = store::json_write(&path, &value)
    {
        if let Some(old) = old_auth {
            store::atomic(&auth_path, &old)?;
        } else {
            std::fs::remove_file(&auth_path).safe("cannot roll back credential activation")?;
        }
        return Err(e);
    }
    // Last, once the activation stands: what this slot holds now, so the
    // next switch can tell the CLI's own rotation.
    let record = activation_path(store, provider, &slot(&auth_path));
    let auth: Value = serde_json::from_slice(&bytes).safe("invalid profile credential JSON")?;
    match credential(provider, &auth) {
        Some(credential) => {
            if let Some(parent) = record.parent() {
                store::private_dir(parent)?;
            }
            store::json_write(
                &record,
                &Activation {
                    slot: slot(&auth_path),
                    label: account.label.clone(),
                    credential,
                    pair: credential_pair(provider, &auth),
                    activated_at: Some(crate::now()),
                },
            )?;
        }
        None => {
            let _ = std::fs::remove_file(&record);
        }
    }
    Ok(())
}
pub fn remove(store: &Store, provider: Provider, name: &str) -> Result<Vec<String>> {
    let _lock = store.lock()?;
    let mut state = store.load()?;
    let account = store.account(&state, provider, Some(name))?;
    let _lease = store.lease_label(&account)?;
    let profile = store.profile(provider, name)?;
    store::no_links(&profile)?;
    let duplicates = crate::identity::duplicates(store, &account, &state.accounts);
    // First unlink metadata; a failed deletion leaves an unselectable private orphan.
    state
        .accounts
        .retain(|a| !(a.provider == provider && a.label == name));
    if state.active.get(&provider).is_some_and(|s| s == name) {
        state.active.remove(&provider);
    }
    if let Some(settings) = state.auto.get_mut(&provider) {
        settings.reserved.retain(|label| label != name);
    }
    store.save(&state)?;
    // Including the copy under $XDG_RUNTIME_DIR, a refresh-capable login.
    crate::refresh::discard_pending(store, &account);
    if profile.exists() {
        std::fs::remove_dir_all(profile).safe("cannot remove private profile")?;
    }
    Ok(duplicates)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    const DISABLE_ACCOUNT_DIALOG: &str = "CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG";
    const CHILD_CASE_VAR: &str = "ASWAP_PROVIDER_ACCOUNT_DIALOG_CASE";

    fn run_account_dialog_child(case: &str, caller_value: Option<&str>) {
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "provider::tests::account_dialog_child",
                "--nocapture",
            ])
            .env(CHILD_CASE_VAR, case)
            .env_remove(DISABLE_ACCOUNT_DIALOG);
        if let Some(value) = caller_value {
            child.env(DISABLE_ACCOUNT_DIALOG, value);
        }
        let output = child.output().unwrap();
        assert!(
            output.status.success(),
            "child test `{case}` failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    #[test]
    fn account_dialog_child() {
        let Ok(case) = std::env::var(CHILD_CASE_VAR) else {
            return;
        };
        let profile = Path::new("/synthetic-view");
        match case.as_str() {
            "claude_sets_default_when_unset" => {
                let cmd = Provider::Claude.command(profile);
                assert_eq!(
                    cmd.get_envs()
                        .find(|(key, _)| *key == OsStr::new(DISABLE_ACCOUNT_DIALOG))
                        .map(|(_, value)| value),
                    Some(Some(OsStr::new("1"))),
                );
                let out = Provider::Claude
                    .command_with_bin(profile, Some(Path::new("sh")))
                    .args([
                        "-c",
                        "printf %s \"${CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG-<unset>}\"",
                    ])
                    .output()
                    .unwrap();
                assert!(out.status.success());
                assert_eq!(String::from_utf8_lossy(&out.stdout), "1");
            }
            "claude_preserves_explicit_caller_value" => {
                let cmd = Provider::Claude.command(profile);
                assert!(
                    !cmd.get_envs()
                        .any(|(key, _)| key == OsStr::new(DISABLE_ACCOUNT_DIALOG)),
                    "explicit caller value must not be overwritten or removed"
                );
                let out = Provider::Claude
                    .command_with_bin(profile, Some(Path::new("sh")))
                    .args([
                        "-c",
                        "printf %s \"${CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG-<unset>}\"",
                    ])
                    .output()
                    .unwrap();
                assert!(out.status.success());
                assert_eq!(String::from_utf8_lossy(&out.stdout), "0");
            }
            "non_claude_providers_do_not_set_account_dialog_var" => {
                for provider in [Provider::Codex, Provider::Agy] {
                    let cmd = provider.command(profile);
                    assert!(
                        !cmd.get_envs()
                            .any(|(key, _)| key == OsStr::new(DISABLE_ACCOUNT_DIALOG)),
                        "{provider} must not set {DISABLE_ACCOUNT_DIALOG}"
                    );
                }
            }
            other => panic!("unknown child case: {other}"),
        }
    }

    #[test]
    fn claude_command_sets_disable_account_dialog_when_unset() {
        run_account_dialog_child("claude_sets_default_when_unset", None);
    }

    #[test]
    fn claude_command_preserves_explicit_disable_account_dialog() {
        run_account_dialog_child("claude_preserves_explicit_caller_value", Some("0"));
    }

    #[test]
    fn non_claude_commands_do_not_set_disable_account_dialog() {
        run_account_dialog_child("non_claude_providers_do_not_set_account_dialog_var", None);
    }
}
