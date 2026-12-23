//! A single refresh/usage owner; followers receive access-only credentials over
//! an authenticated SSH pipe. There is no credential-bearing human output.
use crate::{
    Error, Result, Safe, now,
    provider::{self, Provider},
    store::{self, Account, Store},
    usage::{self, Cached},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, IsTerminal, Read, Write},
    os::unix::process::CommandExt,
    process::{Command, Stdio},
    time::{Duration, Instant},
};
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub owner: bool,
    pub host: Option<String>,
    pub last_sync: u64,
    /// When a follower last started an exchange, successful or not. Claimed
    /// under the store lock before the SSH round trip, so concurrent
    /// processes skip instead of each running their own sync.
    pub last_attempt: u64,
    /// Consecutive failed exchanges; widens the retry interval.
    pub failures: u32,
    /// The owner's `issued_at` of the installed packet: a slower, older
    /// exchange never overwrites a newer one.
    pub last_issued: u64,
    /// The push stream keeps its own schedule so a failing or hanging
    /// stream never delays the poll fallback: no new stream before this time.
    pub watch_next: u64,
    /// Consecutive push streams that failed before delivering a packet.
    pub watch_failures: u32,
}
/// Credential-free local import policy, separate from mutable scheduling state.
/// Exact provider:label keys avoid guessing an organization from private identity.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SyncPolicy {
    allow: Option<Vec<String>>,
    deny: Vec<String>,
}
impl SyncPolicy {
    fn read(path: &std::path::Path) -> Result<Self> {
        // Declarative configuration may be a Home Manager/Nix symlink. Unlike
        // account-store data this file is never written by aswap.
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // A dangling managed symlink is a broken policy, not no policy.
                return match std::fs::symlink_metadata(path) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
                    _ => Err(Error("sync: invalid-profile-policy")),
                };
            }
            Err(_) => return Err(Error("sync: invalid-profile-policy")),
        };
        let mut bytes = Vec::new();
        file.take(65537)
            .read_to_end(&mut bytes)
            .map_err(|_| Error("sync: invalid-profile-policy"))?;
        if bytes.len() > 65536 {
            return Err(Error("sync: invalid-profile-policy"));
        }
        let policy: Self =
            serde_json::from_slice(&bytes).map_err(|_| Error("sync: invalid-profile-policy"))?;
        for key in policy.allow.iter().flatten().chain(&policy.deny) {
            let (provider, label) = key
                .split_once(':')
                .ok_or(Error("sync: invalid-profile-policy"))?;
            if !matches!(provider, "claude" | "codex") || store::label(label).is_err() {
                return Err(Error("sync: invalid-profile-policy"));
            }
        }
        Ok(policy)
    }
    fn permits(&self, account: &Account) -> bool {
        let key = format!("{}:{}", account.provider.as_str(), account.label);
        self.allow.as_ref().is_none_or(|allow| allow.contains(&key)) && !self.deny.contains(&key)
    }
    fn check_local(&self, store: &Store) -> Result<()> {
        if store.load()?.accounts.iter().any(|a| !self.permits(a)) {
            return Err(Error(
                "sync: excluded-local-profile; remove excluded profiles when idle before syncing",
            ));
        }
        Ok(())
    }
}
/// Write `value` only when the file does not already hold it: heartbeat
/// packets must leave profile auth stamps alone, or every running view would
/// resync on each heartbeat.
fn write_changed<T: Serialize>(path: &std::path::Path, value: &T) -> Result<bool> {
    let value = serde_json::to_value(value).safe("cannot encode private state")?;
    if path.exists() && store::json_read::<Value>(path).ok().as_ref() == Some(&value) {
        return Ok(false);
    }
    store::json_write(path, &value).map(|()| true)
}
/// A follower polls this long after its last delivery (poll or stream).
const POLL_EVERY: u64 = 30;
/// The longest a follower waits after a failed or still-running exchange.
/// Any sync can rotate away a revoked token, so this stays short.
const MAX_BACKOFF: u64 = 60;
/// When the next poll may start: 30s after the last delivery; after a failure
/// 30s and then 60s after the failed attempt; while an attempt is in flight
/// (claimed, not finished) 60s after its claim, so a hung exchange is retried
/// by someone else. The failure count is read but never trusted beyond that
/// cap: older releases sharing this file widen it to 300s on their own.
/// Times in the future (the clock stepped back) are ignored: clamping them to
/// now would slide the next poll forward forever.
fn next_poll(settings: &Settings, at: u64) -> u64 {
    let past = |t: u64| if t > at { 0 } else { t };
    let last_sync = past(settings.last_sync);
    let synced = last_sync.saturating_add(POLL_EVERY);
    let last_attempt = past(settings.last_attempt);
    if last_attempt <= last_sync {
        return synced;
    }
    let backoff = if settings.failures == 1 {
        POLL_EVERY
    } else {
        MAX_BACKOFF
    };
    synced.max(last_attempt.saturating_add(backoff))
}
fn due(settings: &Settings, at: u64) -> bool {
    at >= next_poll(settings, at)
}
/// Private, size-capped sync event log: one JSON line per event with the
/// schedule fields. Only fixed application codes, counts and times; never a
/// packet, token, label, email, host or path.
const LOG: &str = "sync.log";
const LOG_LIMIT: u64 = 1024 * 1024;
fn code(error: &Error) -> &'static str {
    let text = error.0.strip_prefix("sync: ").unwrap_or(error.0);
    text.split(';').next().unwrap_or(text)
}
fn log(store: &Store, kind: &str, event: &str, code: Option<&str>, profiles: Option<usize>) {
    let at = now();
    let s = settings(store).unwrap_or_default();
    let line = json!({
        "at": at,
        "pid": std::process::id(),
        "kind": kind,
        "event": event,
        "code": code,
        "profiles": profiles,
        "last_sync": s.last_sync,
        "last_attempt": s.last_attempt,
        "failures": s.failures,
        "next_poll": next_poll(&s, at),
        "watch_next": s.watch_next,
        "watch_failures": s.watch_failures,
    });
    let _ = append_log(&store.root.join(LOG), &line);
}
fn append_log(path: &std::path::Path, line: &Value) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    store::no_links(path)?;
    if std::fs::metadata(path).is_ok_and(|m| m.len() >= LOG_LIMIT) {
        let old = path.with_extension("log.1");
        store::no_links(&old)?;
        std::fs::rename(path, &old).safe("cannot rotate sync log")?;
    }
    let mut bytes = serde_json::to_vec(line).safe("cannot encode sync log")?;
    bytes.push(b'\n');
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .safe("cannot open sync log")?;
    // One write per line: concurrent appenders never interleave a line.
    file.write_all(&bytes).safe("cannot write sync log")
}
/// The newest `count` sync events, oldest first, for `status --json`.
pub fn recent_events(store: &Store, count: usize) -> Vec<Value> {
    let Ok(bytes) = store::read_private(&store.root.join(LOG)) else {
        return Vec::new();
    };
    let mut events: Vec<Value> = bytes
        .split(|b| *b == b'\n')
        .rev()
        .filter_map(|line| serde_json::from_slice(line).ok())
        .take(count)
        .collect();
    events.reverse();
    events
}
/// The follower schedule and recent events for `status --json`.
pub fn status(store: &Store) -> Result<Value> {
    let s = settings(store)?;
    let at = now();
    Ok(json!({
        "last_sync": s.last_sync,
        "last_attempt": s.last_attempt,
        "failures": s.failures,
        "next_poll": s.host.is_some().then(|| next_poll(&s, at)),
        "watch_next": s.watch_next,
        "watch_failures": s.watch_failures,
        "events": recent_events(store, 10),
    }))
}
pub fn settings(store: &Store) -> Result<Settings> {
    let path = store.root.join("coordination.json");
    if path.exists() {
        store::json_read(&path)
    } else {
        Ok(Settings::default())
    }
}
pub fn is_owner(store: &Store) -> Result<bool> {
    Ok(settings(store)?.owner)
}
pub fn follower(store: &Store) -> Result<bool> {
    Ok(settings(store)?.host.is_some())
}
fn idle_profiles(store: &Store) -> Result<Vec<store::Guard>> {
    store
        .load()?
        .accounts
        .iter()
        .map(|a| {
            store
                .lease_label(a)
                .map_err(|_| Error("stop running profiles before changing refresh ownership"))
        })
        .collect()
}
pub fn owner(store: &Store) -> Result<()> {
    let _lock = store.lock()?;
    let _idle = if settings(store)?.host.is_some() {
        idle_profiles(store)?
    } else {
        Vec::new()
    };
    store::json_write(
        &store.root.join("coordination.json"),
        &Settings {
            owner: true,
            ..Settings::default()
        },
    )
}
pub fn off(store: &Store) -> Result<()> {
    let _lock = store.lock()?;
    let _idle = if settings(store)?.host.is_some() {
        idle_profiles(store)?
    } else {
        Vec::new()
    };
    store::json_write(&store.root.join("coordination.json"), &Settings::default())
}
fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 128
        && !host.starts_with('-')
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}
pub fn configure(store: &Store, host: &str) -> Result<usize> {
    if !valid_host(host) {
        return Err(Error("sync requires a plain SSH host alias"));
    }
    {
        let _lock = store.lock()?;
        let current = settings(store)?;
        if current.owner {
            return Err(Error(
                "sync: owner-role-conflict; use sync --off before becoming a follower",
            ));
        }
        // Repeating the same alias is an explicit poll. Keep its retry history
        // and packet ordering even if the exchange fails.
        // Adopting a refresh owner from an unconfigured/off state only pulls
        // access-only tokens atomically and is safe while profiles are running.
        if current.host.as_deref() != Some(host) {
            store::json_write(
                &store.root.join("coordination.json"),
                &Settings {
                    owner: false,
                    host: Some(host.into()),
                    ..Settings::default()
                },
            )?;
        }
    }
    poll(store, None, true)
}
// These are transport-only types. Never derive Debug, format packets in errors,
// store them in logs, or return them from an ordinary CLI JSON command.
#[derive(Serialize, Deserialize)]
struct Request {
    protocol: u8,
    force: Option<Account>,
    /// With `force`: a follower's id for this request. The owner echoes it
    /// on that profile (`Profile::answered`) only when it read the account
    /// from the provider for THIS request (older owners never do).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nonce: Option<String>,
}
#[derive(Serialize, Deserialize)]
struct Profile {
    account: Account,
    auth: Value,
    config: Value,
    #[serde(with = "packet_cache")]
    cache: Cached,
    /// The request nonce this profile's reading answers (see Request).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    answered: Option<String>,
    /// Set by the owner only when `cache.is_auth_expired()` carries a non-empty
    /// `auth_digest` matching the owner's current credentials for the exported
    /// access token (never set for legacy digestless cache rows).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    auth_error_verified: bool,
}

mod packet_cache {
    use crate::usage::{Cached, UnverifiedLimit};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    const UNVERIFIED: &str = "usage-unverified";

    #[derive(Serialize, Deserialize)]
    struct WireCache {
        #[serde(flatten)]
        cache: Cached,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        retained_limits: Vec<UnverifiedLimit>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        named_codex_slots: Vec<Option<u8>>,
    }

    pub(super) fn serialize<S: Serializer>(
        cache: &Cached,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        // The owner's login hash and re-login mark mean nothing to a
        // follower (it holds an access-only copy) and stay on the owner.
        if cache.auth_digest.is_some() || cache.login_changed {
            let mut local = cache.clone();
            local.auth_digest = None;
            local.login_changed = false;
            return serialize(&local, serializer);
        }
        let has_named_slots = cache
            .usage
            .windows
            .iter()
            .any(|window| window.duration_minutes.is_some() && window.codex_slot.is_some());
        if cache.unverified_limits.is_empty() && !has_named_slots {
            return cache.serialize(serializer);
        }
        let mut cache = cache.clone();
        // Protocol 1 readers disagree on the shape of unverified_limits.
        // Older peers can all decode the base cache and block on an error.
        let retained_limits = std::mem::take(&mut cache.unverified_limits);
        if !retained_limits.is_empty() {
            cache.error.get_or_insert_with(|| UNVERIFIED.into());
        }
        // Older readers match named windows with a missing slot. Carry the
        // newly available identities separately in the same protocol.
        let named_codex_slots = if has_named_slots {
            cache
                .usage
                .windows
                .iter_mut()
                .map(|window| {
                    if window.duration_minutes.is_some() {
                        window.codex_slot.take()
                    } else {
                        None
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        WireCache {
            cache,
            retained_limits,
            named_codex_slots,
        }
        .serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Cached, D::Error> {
        let WireCache {
            mut cache,
            retained_limits,
            named_codex_slots,
        } = WireCache::deserialize(deserializer)?;
        if !retained_limits.is_empty() {
            if cache.error.as_deref() == Some(UNVERIFIED) {
                cache.error = None;
            }
            cache.unverified_limits.extend(retained_limits);
        }
        for (window, slot) in cache.usage.windows.iter_mut().zip(named_codex_slots) {
            if slot.is_some() {
                window.codex_slot = slot;
            }
        }
        Ok(cache)
    }
}

#[derive(Serialize, Deserialize)]
struct Packet {
    protocol: u8,
    issued_at: u64,
    /// Profiles of providers this version doesn't know are skipped, so a
    /// newer owner never breaks an older follower's whole sync.
    #[serde(deserialize_with = "known_profiles")]
    profiles: Vec<Profile>,
}
fn known_profiles<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<Profile>, D::Error> {
    use serde::de::Error as _;
    let raw: Vec<Value> = Vec::deserialize(deserializer)?;
    let mut profiles = Vec::new();
    for profile in raw {
        let provider = profile.pointer("/account/provider").and_then(Value::as_str);
        let known = provider.is_none_or(|name| {
            serde_json::from_value::<crate::provider::Provider>(Value::String(name.to_owned()))
                .is_ok()
        });
        if known {
            profiles.push(serde_json::from_value(profile).map_err(D::Error::custom)?);
        }
    }
    Ok(profiles)
}
fn packet(store: &Store, request: &Request) -> Result<Packet> {
    packet_with(
        store,
        request,
        |account| usage::fresh_read(store, account),
        |account, force| usage::cached_force(store, account, force),
    )
}
/// `packet` with the two usage paths supplied (tests).
fn packet_with(
    store: &Store,
    request: &Request,
    fresh_read: impl Fn(&Account) -> Option<usage::Usage>,
    ordinary_read: impl Fn(&Account, bool) -> Result<Cached>,
) -> Result<Packet> {
    if request.protocol != 1 {
        return Err(Error("sync: version-mismatch"));
    }
    if !is_owner(store)? || follower(store)? {
        return Err(Error(
            "sync: owner-not-configured; run sync --owner on the server using its service store",
        ));
    }
    let accounts = {
        let _lock = store.lock()?;
        store.load()?.accounts
    };
    // agy logins are refresh-capable (agy refreshes them itself), so they
    // never leave this machine; older followers couldn't parse them anyway.
    let accounts = accounts.into_iter().filter(|a| a.provider != Provider::Agy);
    let mut profiles = Vec::new();
    for account in accounts {
        let force = request
            .force
            .as_ref()
            .is_some_and(|a| same_label(a, &account));
        let reading = request
            .nonce
            .as_ref()
            .filter(|_| force)
            .and_then(|nonce| fresh_read(&account).map(|usage| (nonce.clone(), usage)));
        let ordinary = request
            .nonce
            .is_none()
            .then(|| ordinary_read(&account, force))
            .transpose()?;
        let _lock = store.lock()?;
        let path = store.profile(account.provider, &account.label)?;
        // A nonce exchange has one provider read. Carry the persisted caches
        // in its full sync packet without polling any other account or
        // retrying the target through the ordinary sync path.
        let mut cache = match ordinary {
            Some(cache) => cache,
            None => {
                let cache_path = path.join("usage-cache.json");
                if cache_path.exists() {
                    store::json_read(&cache_path)?
                } else {
                    Cached::default()
                }
            }
        };
        let answered = reading.map(|(nonce, usage)| {
            // Keep the stored bookkeeping and echo the raw reading for this request.
            cache.usage = usage;
            nonce
        });
        let auth: Value = store::json_read(&path.join(account.provider.auth_file()))?;
        let auth_error_verified = cache.is_auth_expired()
            && matches!(
                (&cache.auth_digest, crate::usage::credential_digest_from_value(account.provider, &auth)),
                (Some(recorded), Some(current)) if recorded == &current
            );
        let config = if account.provider == Provider::Claude && path.join(".claude.json").exists() {
            crate::shared::account_config(&store::json_read(&path.join(".claude.json"))?)
        } else {
            json!({})
        };
        profiles.push(Profile {
            auth: crate::refresh::access_only(account.provider, &auth),
            account,
            config,
            cache,
            answered,
            auth_error_verified,
        });
    }
    Ok(Packet {
        protocol: 1,
        issued_at: now(),
        profiles,
    })
}
fn same_label(left: &Account, right: &Account) -> bool {
    left.provider == right.provider && left.label == right.label
}
#[cfg(test)]
fn install(store: &Store, packet: Packet, settings: &mut Settings) -> Result<(usize, bool)> {
    let policy = SyncPolicy::read(&store.sync_policy_path)?;
    policy.check_local(store)?;
    install_permitted(store, packet, settings, &policy)
}
fn install_permitted(
    store: &Store,
    mut packet: Packet,
    settings: &mut Settings,
    policy: &SyncPolicy,
) -> Result<(usize, bool)> {
    if packet.protocol != 1 {
        return Err(Error("sync: version-mismatch"));
    }
    if packet.profiles.len() > 128 {
        return Err(Error("sync: bad-response"));
    }
    let mut state = store.load()?;
    let original = serde_json::to_value(&state).safe("cannot encode private state")?;
    let mut seen = std::collections::BTreeSet::new();
    // Validate the whole packet before writing any account.
    for p in &packet.profiles {
        store::label(&p.account.label).map_err(|_| Error("sync: invalid-label"))?;
        if !seen.insert((p.account.provider, p.account.label.clone())) {
            return Err(Error(
                "sync: label-conflict; duplicate provider/label in owner packet",
            ));
        }
    }
    packet.profiles.retain(|p| policy.permits(&p.account));
    // Denied profiles never participate in auth/identity checks or writes.
    for p in &packet.profiles {
        provider::validate_auth(
            p.account.provider,
            &serde_json::to_vec(&p.auth).safe("invalid owner authentication")?,
        )
        .map_err(|_| Error("sync: bad-response; invalid owner authentication"))?;
        let path = store.profile(p.account.provider, &p.account.label)?;
        if path.join(p.account.provider.auth_file()).exists() {
            let local = crate::identity::read(p.account.provider, &path).unwrap_or_default();
            let remote = crate::identity::from_values(p.account.provider, &p.auth, &p.config);
            if local.known() && remote.known() && !crate::identity::same(&local, &remote) {
                return Err(Error(
                    "sync: identity-conflict; same label has a different account; align labels first",
                ));
            }
        }
    }
    let count = packet.profiles.len();
    let mut changed = false;
    for mut p in packet.profiles {
        let path = store.profile(p.account.provider, &p.account.label)?;
        store::private_dir(&path)?;
        let auth = crate::refresh::access_only(p.account.provider, &p.auth);
        let auth_path = path.join(p.account.provider.auth_file());
        let old_access = crate::usage::access_token_digest(p.account.provider, &auth_path);
        let auth_changed = write_changed(&auth_path, &auth)?;
        if auth_changed {
            // The owner's refresh already revoked the old token here too.
            crate::shared::hand_out(store, &p.account, &auth);
            changed = true;
        }
        let new_access = crate::usage::access_token_digest(p.account.provider, &auth_path);
        let token_rotated = old_access != new_access;
        if p.account.provider == Provider::Claude {
            write_changed(
                &path.join(".claude.json"),
                &crate::shared::account_config(&p.config),
            )?;
        }
        let cache_path = path.join("usage-cache.json");
        if p.auth_error_verified && p.cache.is_auth_expired() && p.cache.auth_digest.is_none() {
            p.cache.auth_digest =
                crate::usage::credential_digest_from_value(p.account.provider, &auth);
        }
        if let Ok(old) = store::json_read(&cache_path) {
            p.cache.preserve_limits(&old);
            if !token_rotated {
                p.cache.preserve_auth_expired(&old);
            }
        }
        write_changed(&cache_path, &p.cache)?;
        if !state
            .accounts
            .iter()
            .any(|a| a.provider == p.account.provider && a.label == p.account.label)
        {
            state.accounts.push(p.account.clone());
        }
        state
            .active
            .entry(p.account.provider)
            .or_insert(p.account.label);
    }
    for account in &state.accounts {
        // agy accounts are local on every machine; the owner never sends them.
        if account.provider != Provider::Agy
            && !seen.contains(&(account.provider, account.label.clone()))
        {
            let path = store
                .profile(account.provider, &account.label)?
                .join("usage-cache.json");
            let mut cache: Cached = if path.exists() {
                store::json_read(&path)?
            } else {
                Cached::default()
            };
            cache.error = Some("owner-profile-missing".into());
            cache.http_status = None;
            write_changed(&path, &cache)?;
        }
    }
    if serde_json::to_value(&state).safe("cannot encode private state")? != original {
        store.save(&state)?;
    }
    // Peer scheduling uses the local clock, never the owner's clock as proof
    // of credential validity or freshness. SSH pulls are serialized locally.
    settings.last_sync = now();
    store::json_write(&store.root.join("coordination.json"), settings)?;
    Ok((count, changed))
}
// Only exact, application-owned messages survive the first-line filter. This is
// deliberately not token-pattern replacement: an unknown diagnostic could contain
// an email, path, token, terminal controls or an entire credential JSON object.
fn remote_line(bytes: &[u8]) -> &'static str {
    let Ok(line) = std::str::from_utf8(bytes) else {
        return "redacted-unrecognized";
    };
    let line = line.trim_end_matches(['\r', '\n']);
    match line {
        "aswap: sync server requires the configured refresh owner"
        | "aswap: sync: owner-not-configured; run sync --owner on the server using its service store" => {
            "owner-not-configured"
        }
        "aswap: sync: version-mismatch" => "version-mismatch",
        "aswap: invalid sync request" | "aswap: sync: invalid-request" => "invalid-request",
        "aswap: sync transport is restricted to an SSH pipe" => "transport-restricted",
        "aswap: owner profile identity mismatch; align profile labels first"
        | "aswap: sync: identity-conflict; same label has a different account; align labels first" => {
            "identity-conflict"
        }
        "aswap: duplicate account in owner packet"
        | "aswap: sync: label-conflict; duplicate provider/label in owner packet" => {
            "label-conflict"
        }
        "aswap: cannot read private file"
        | "aswap: invalid private JSON; contents redacted"
        | "aswap: cannot encode private state"
        | "aswap: cannot secure directory"
        | "aswap: cannot create private directory"
        | "aswap: cannot inspect private path"
        | "aswap: private file exceeds size limit"
        | "aswap: expected a regular private file"
        | "aswap: sync: owner-store-error" => "owner-store-error",
        "aswap: refusing a symlink or managed file" => "owner-managed-path",
        "aswap: unsupported or missing credentials; use a file-based provider login first"
        | "aswap: invalid credential JSON; contents redacted" => "owner-auth-invalid",
        "aswap: sync: timeout" => "timeout",
        "aswap: sync: bad-response" => "bad-response",
        "aswap: cannot send owner packet" => "owner-write-failed",
        "aswap: sync request too large" => "request-too-large",
        "aswap: cannot read sync request" => "owner-read-failed",
        _ => "redacted-unrecognized",
    }
}
fn remote_error(status: std::process::ExitStatus, first: &'static str) -> Error {
    if let Some(code) = status.code() {
        eprintln!("aswap sync: remote-exit-{code}; remote-stderr-first-line: {first}");
    } else {
        eprintln!("aswap sync: remote-signaled; remote-stderr-first-line: {first}");
    }
    Error(match first {
        "owner-not-configured" => {
            "sync: owner-not-configured; check the SSH user's role/store; run sync --owner there"
        }
        "version-mismatch" => "sync: version-mismatch",
        "identity-conflict" => "sync: identity-conflict",
        "label-conflict" => "sync: label-conflict",
        "invalid-request" => "sync: invalid-request",
        "owner-store-error" => "sync: owner-store-error",
        "owner-managed-path" => "sync: owner-managed-path",
        "owner-auth-invalid" => "sync: owner-auth-invalid",
        "transport-restricted" => "sync: transport-restricted",
        "timeout" => "sync: timeout",
        "bad-response" => "sync: bad-response",
        _ => "sync: remote-exit; see classified remote stderr above",
    })
}
const EXCHANGE_WAIT: Duration = Duration::from_secs(90);
/// Give the exchange time to finish, including draining its response and
/// acquiring the follower's store lock to accept the packet.
pub(crate) const FRESH_REPLY_WAIT: Duration = EXCHANGE_WAIT.saturating_add(Duration::from_secs(15));

fn exchange(host: &str, request: &Request) -> Result<Packet> {
    exchange_command(ssh(host, "aswap sync --serve")?, request, EXCHANGE_WAIT)
}
fn exchange_command(mut command: Command, request: &Request, timeout: Duration) -> Result<Packet> {
    let mut child = command
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .safe("sync: ssh-start-failed")?;
    let result = (|| {
        let mut input = child
            .stdin
            .take()
            .ok_or(Error("sync: request-write-failed"))?;
        let sent =
            serde_json::to_writer(&mut input, request).is_ok() && input.write_all(b"\n").is_ok();
        drop(input);
        let output = child.stdout.take().ok_or(Error("sync: bad-response"))?;
        let err_rx = stderr_filter(child.stderr.take().ok_or(Error("sync: bad-response"))?);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let result = output.take(4 * 1024 * 1024 + 1).read_to_end(&mut bytes);
            let _ = tx.send((result.is_ok(), bytes));
        });
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait().safe("sync: ssh-wait-failed")? {
                if !status.success() {
                    return Err(remote_error(
                        status,
                        err_rx
                            .recv_timeout(Duration::from_secs(1))
                            .unwrap_or("unavailable"),
                    ));
                }
                // Judge the response first: a peer that exits without reading
                // stdin races the request write (EPIPE).
                let (ok, bytes) = rx
                    .recv_timeout(Duration::from_secs(1))
                    .safe("sync: bad-response; incomplete SSH output")?;
                if !ok || bytes.len() > 4 * 1024 * 1024 {
                    return Err(Error("sync: bad-response; invalid response size"));
                }
                // A complete packet is authoritative (protocol checks follow);
                // a failed write only explains a peer that said nothing.
                if bytes.is_empty() && !sent {
                    return Err(Error("sync: request-write-failed"));
                }
                return serde_json::from_slice(&bytes)
                    .safe("sync: bad-response; invalid protocol JSON");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        Err(Error("sync: timeout"))
    })();
    if result.is_err() || child.try_wait().ok().flatten().is_none() {
        // SAFETY: this child was created as the owner of a private process group.
        // Also stop surviving descendants holding pipes after the SSH child exits.
        unsafe {
            libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
        }
    }
    let _ = child.wait();
    result
}
#[cfg(test)]
fn duplicate_count(packet: &Packet) -> usize {
    duplicate_count_permitted(packet, &SyncPolicy::default())
}
fn duplicate_count_permitted(packet: &Packet, policy: &SyncPolicy) -> usize {
    let mut seen: Vec<(Provider, crate::identity::Identity)> = Vec::new();
    let mut count = 0;
    for p in packet
        .profiles
        .iter()
        .filter(|p| policy.permits(&p.account))
    {
        let identity = crate::identity::from_values(p.account.provider, &p.auth, &p.config);
        if seen.iter().any(|(provider, prior)| {
            *provider == p.account.provider && crate::identity::same(prior, &identity)
        }) {
            count += 1;
        } else {
            seen.push((p.account.provider, identity));
        }
    }
    count
}
/// One peer sync every 30s; all peers consume the owner's single persisted cache.
/// Caller must not already hold the store lock. The store lock is never held
/// across the SSH exchange: the attempt is claimed under it, the exchange runs
/// unlocked, and the packet is re-checked and installed under it.
pub fn poll(store: &Store, force: Option<&Account>, immediate: bool) -> Result<usize> {
    poll_with(store, force, immediate, exchange)
}
/// A follower's fresh read of `account`: the owner reads it from the
/// provider for this request (a nonce it must echo) and the follower takes
/// that reading only. None: the owner couldn't, or is an older version.
pub fn poll_fresh(store: &Store, account: &Account) -> Result<Option<usage::Usage>> {
    poll_fresh_with(store, account, exchange)
}
fn poll_fresh_with(
    store: &Store,
    account: &Account,
    exchange: impl FnOnce(&str, &Request) -> Result<Packet>,
) -> Result<Option<usage::Usage>> {
    let nonce = {
        let mut bytes = [0u8; 16];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
            .map_err(|_| Error("cannot make a sync request id"))?;
        bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
    };
    let mut answered = None;
    poll_inner(
        store,
        Some(account),
        true,
        Some(&nonce),
        &mut answered,
        exchange,
    )?;
    Ok(answered)
}
fn poll_with(
    store: &Store,
    force: Option<&Account>,
    immediate: bool,
    exchange: impl FnOnce(&str, &Request) -> Result<Packet>,
) -> Result<usize> {
    poll_inner(store, force, immediate, None, &mut None, exchange)
}
fn poll_inner(
    store: &Store,
    force: Option<&Account>,
    immediate: bool,
    nonce: Option<&str>,
    answered: &mut Option<usage::Usage>,
    exchange: impl FnOnce(&str, &Request) -> Result<Packet>,
) -> Result<usize> {
    let bypass = immediate || force.is_some();
    let Some((host, failures)) = claim(store, |s, at| bypass || due(s, at))? else {
        return Ok(0);
    };
    log(store, "poll", "claim", None, None);
    let result = exchange(
        &host,
        &Request {
            protocol: 1,
            force: force.cloned(),
            nonce: nonce.map(str::to_owned),
        },
    );
    let _lock = store.lock()?;
    if settings(store)?.host.as_deref() != Some(host.as_str()) {
        return Err(Error("sync: configuration changed during sync"));
    }
    match result.and_then(|packet| accept_answer(store, packet, force.zip(nonce))) {
        Ok(done) => {
            *answered = done.answer;
            log(store, "poll", done.event, None, Some(done.count));
            if immediate && done.duplicates > 0 {
                eprintln!(
                    "aswap sync: duplicate-login warning: {} duplicate profile(s); aliases retained",
                    done.duplicates
                );
            }
            Ok(done.count)
        }
        Err(err) => {
            record_failure(store, failures)?;
            log(store, "poll", "fail", Some(code(&err)), None);
            Err(err)
        }
    }
}
/// Claim an exchange under the store lock when `ready` says one may start:
/// returns the owner host and the failure count before this attempt.
fn claim(store: &Store, ready: impl Fn(&Settings, u64) -> bool) -> Result<Option<(String, u32)>> {
    let initial = settings(store)?;
    if initial.host.is_none() || !ready(&initial, now()) {
        return Ok(None);
    }
    let _lock = store.lock()?;
    let mut settings = settings(store)?;
    let Some(host) = settings.host.clone() else {
        return Ok(None);
    };
    if !ready(&settings, now()) {
        return Ok(None);
    }
    settings.last_attempt = now();
    store::json_write(&store.root.join("coordination.json"), &settings)?;
    Ok(Some((host, settings.failures)))
}
/// What a delivered packet did: `event` is installed (some auth changed),
/// unchanged, or stale (a newer packet had already landed).
struct Accepted {
    count: usize,
    duplicates: usize,
    event: &'static str,
    answer: Option<usage::Usage>,
}
/// Two overlapping exchanges are at most this far apart on the owner's clock.
/// A packet older than the installed one by more than this means the owner's
/// clock stepped back; it is installed rather than skipped forever.
const OVERLAP: u64 = 300;
/// Caller holds the store lock and has checked the host. Installs a packet
/// unless a newer one already landed.
fn accept(store: &Store, packet: Packet) -> Result<Accepted> {
    accept_answer(store, packet, None)
}

fn accept_answer(
    store: &Store,
    packet: Packet,
    request: Option<(&Account, &str)>,
) -> Result<Accepted> {
    let policy = SyncPolicy::read(&store.sync_policy_path)?;
    policy.check_local(store)?;
    let mut settings = settings(store)?;
    if packet.issued_at < settings.last_issued && settings.last_issued - packet.issued_at <= OVERLAP
    {
        // The owner answered and something at least as new is installed:
        // that is a delivery, not an attempt still in flight.
        settings.failures = 0;
        settings.last_sync = now();
        store::json_write(&store.root.join("coordination.json"), &settings)?;
        return Ok(Accepted {
            count: packet
                .profiles
                .iter()
                .filter(|p| policy.permits(&p.account))
                .count(),
            duplicates: 0,
            event: "stale",
            answer: None,
        });
    }
    let answer = request.and_then(|(account, nonce)| {
        packet.profiles.iter().find_map(|p| {
            (same_label(account, &p.account)
                && account.provider != Provider::Agy
                && policy.permits(account)
                && p.answered.as_deref() == Some(nonce))
            .then(|| p.cache.usage.clone())
        })
    });
    let duplicates = duplicate_count_permitted(&packet, &policy);
    settings.failures = 0;
    settings.last_issued = packet.issued_at;
    let (count, changed) = install_permitted(store, packet, &mut settings, &policy)?;
    Ok(Accepted {
        count,
        duplicates,
        event: if changed { "installed" } else { "unchanged" },
        answer,
    })
}
/// Caller holds the store lock.
fn record_failure(store: &Store, failures: u32) -> Result<()> {
    let mut settings = settings(store)?;
    settings.failures = failures.saturating_add(1);
    settings.last_attempt = now();
    store::json_write(&store.root.join("coordination.json"), &settings)
}
/// Request protocol of the push stream (`sync --serve --watch`): the owner
/// answers with newline-separated protocol-1 packets, one at start, one after
/// every profile auth change and a heartbeat every `HEARTBEAT`.
const WATCH_PROTOCOL: u8 = 2;
const HEARTBEAT: Duration = Duration::from_secs(20);
/// A stream that stays silent for this long (three heartbeats) is dead.
const STREAM_IDLE: Duration = Duration::from_secs(60);
const PACKET_LIMIT: usize = 4 * 1024 * 1024;
fn ssh(host: &str, remote: &str) -> Result<Command> {
    if !valid_host(host) {
        return Err(Error("invalid sync host alias"));
    }
    let mut command = Command::new("ssh");
    command.args([
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=5",
        "-o",
        "ServerAliveInterval=10",
        "-o",
        "ServerAliveCountMax=2",
        "--",
        host,
        remote,
    ]);
    Ok(command)
}
/// Classify the first stderr line on a helper thread and drain the rest, so
/// verbose SSH/provider errors cannot deadlock the pipe.
fn stderr_filter(stderr: std::process::ChildStderr) -> std::sync::mpsc::Receiver<&'static str> {
    let (err_tx, err_rx) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut first = Vec::new();
        let ok = reader
            .by_ref()
            .take(4097)
            .read_until(b'\n', &mut first)
            .is_ok();
        let filtered = if !ok || first.len() > 4096 {
            "redacted-unrecognized"
        } else if first.is_empty() {
            "empty"
        } else {
            remote_line(&first)
        };
        let _ = err_tx.send(filtered);
        let _ = std::io::copy(&mut reader, &mut std::io::sink());
    });
    err_rx
}
enum Frame {
    Line(Vec<u8>),
    End,
    Bad,
}
/// Read one owner stream. Each packet goes to `on_packet` as it arrives;
/// `stop` ends the stream early. Returns how many packets were accepted and
/// how the stream ended. The child is always killed and reaped.
fn stream_command(
    mut command: Command,
    request: &Request,
    first: Duration,
    idle: Duration,
    mut on_packet: impl FnMut(Packet) -> Result<()>,
    mut stop: impl FnMut() -> bool,
) -> (usize, Result<()>) {
    // SAFETY: prctl is async-signal-safe. The stream outlives no watcher: if
    // this process dies, the SSH child (and its pipes) die with it. Without
    // Linux's parent-death signal (macOS), a killed watcher's SSH child ends
    // only when the owner sees its stdin close and ends the stream.
    #[cfg(target_os = "linux")]
    unsafe {
        command.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = match command
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return (0, Err(Error("sync: ssh-start-failed"))),
    };
    let mut accepted = 0;
    let result = (|| {
        // Keep stdin open: the owner ends its stream when it reaches EOF.
        let mut input = child
            .stdin
            .take()
            .ok_or(Error("sync: request-write-failed"))?;
        serde_json::to_writer(&mut input, request).safe("sync: request-write-failed")?;
        input.write_all(b"\n").safe("sync: request-write-failed")?;
        input.flush().safe("sync: request-write-failed")?;
        let output = child.stdout.take().ok_or(Error("sync: bad-response"))?;
        let err_rx = stderr_filter(child.stderr.take().ok_or(Error("sync: bad-response"))?);
        // Bounded: the reader waits for each packet to be installed.
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let mut reader = BufReader::new(output);
            loop {
                let mut line = Vec::new();
                let frame = match reader
                    .by_ref()
                    .take(PACKET_LIMIT as u64 + 2)
                    .read_until(b'\n', &mut line)
                {
                    Ok(0) => Frame::End,
                    Ok(_) if line.len() > PACKET_LIMIT + 1 || line.last() != Some(&b'\n') => {
                        Frame::Bad
                    }
                    Ok(_) => Frame::Line(line),
                    Err(_) => Frame::Bad,
                };
                let last = !matches!(frame, Frame::Line(_));
                if tx.send(frame).is_err() || last {
                    return;
                }
            }
        });
        let mut heard = Instant::now();
        loop {
            if stop() {
                return Ok(());
            }
            match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(Frame::Line(bytes)) => {
                    let packet: Packet = serde_json::from_slice(&bytes)
                        .safe("sync: bad-response; invalid protocol JSON")?;
                    on_packet(packet)?;
                    accepted += 1;
                    heard = Instant::now();
                }
                Ok(Frame::Bad) => return Err(Error("sync: bad-response; invalid stream frame")),
                Ok(Frame::End) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    let deadline = Instant::now() + Duration::from_secs(1);
                    while Instant::now() < deadline {
                        if let Some(status) = child.try_wait().safe("sync: ssh-wait-failed")? {
                            if !status.success() {
                                return Err(remote_error(
                                    status,
                                    err_rx
                                        .recv_timeout(Duration::from_secs(1))
                                        .unwrap_or("unavailable"),
                                ));
                            }
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    return Err(Error("sync: stream-ended"));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if accepted == 0 && heard.elapsed() >= first {
                        return Err(Error(NO_STREAM));
                    }
                    if heard.elapsed() >= idle {
                        return Err(Error("sync: timeout"));
                    }
                }
            }
        }
    })();
    // SAFETY: this child was created as the owner of a private process group.
    unsafe {
        libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
    }
    let _ = child.wait();
    (accepted, result)
}
/// An owner that sends nothing this long after connecting cannot stream
/// (an older release waits for stdin EOF that never comes).
/// A current owner under load can take seconds to build its first packet
/// (it reads every profile's usage cache); don't mistake that for an old one.
const FIRST_PACKET: Duration = Duration::from_secs(30);
const NO_STREAM: &str = "sync: no-stream; owner sent no first packet";
/// One follower connection to the owner's push stream. It has its own
/// schedule (`watch_next`, `watch_failures`) and never touches the poll's
/// `last_attempt`/`failures`, so the 30s poll fallback keeps its cadence
/// however the stream fares. Packets are installed under the store lock as
/// they arrive; the lock is never held while waiting on the network. A
/// delivered packet counts as a sync (last_sync, last_issued, poll failures).
fn watch_session(
    store: &Store,
    command: impl FnOnce(&str) -> Result<Command>,
    first: Duration,
    idle: Duration,
) -> Result<Option<usize>> {
    let host = {
        let _lock = store.lock()?;
        let mut settings = settings(store)?;
        let Some(host) = settings.host.clone() else {
            return Ok(None);
        };
        if now() < settings.watch_next {
            return Ok(None);
        }
        // A flapping owner gets at most one new stream per poll interval.
        settings.watch_next = now().saturating_add(30);
        store::json_write(&store.root.join("coordination.json"), &settings)?;
        log(store, "stream", "connect", None, None);
        host
    };
    let moved = || settings(store).map_or(true, |s| s.host.as_deref() != Some(host.as_str()));
    let mut refused = false;
    let (accepted, result) = match command(&host) {
        Ok(command) => stream_command(
            command,
            &Request {
                protocol: WATCH_PROTOCOL,
                force: None,
                nonce: None,
            },
            first,
            idle,
            |packet| {
                let _lock = store.lock()?;
                if moved() {
                    return Err(Error("sync: configuration changed during sync"));
                }
                accept(store, packet)
                    .map(|done| {
                        // Heartbeats every 20s would flood the log: record
                        // only packets that changed something.
                        if done.event != "unchanged" {
                            log(store, "stream", done.event, None, Some(done.count));
                        }
                    })
                    .inspect_err(|_| refused = true)
            },
            moved,
        ),
        Err(err) => (0, Err(err)),
    };
    let _lock = store.lock()?;
    if moved() {
        return Ok(Some(accepted));
    }
    let mut settings = settings(store)?;
    match result {
        Err(err) if accepted == 0 || refused => {
            settings.watch_failures = settings.watch_failures.saturating_add(1);
            let delay = if err.0 == NO_STREAM {
                600
            } else {
                (60u64 << settings.watch_failures.min(4)).min(600)
            };
            settings.watch_next = settings.watch_next.max(now().saturating_add(delay));
            store::json_write(&store.root.join("coordination.json"), &settings)?;
            log(store, "stream", "fail", Some(code(&err)), Some(accepted));
            Err(err)
        }
        result => {
            settings.watch_failures = 0;
            store::json_write(&store.root.join("coordination.json"), &settings)?;
            let code = result.err().map(|e| code(&e));
            log(store, "stream", "end", code, Some(accepted));
            Ok(Some(accepted))
        }
    }
}
/// Keep the owner's push stream open for this follower store until it stops
/// being a follower. Only one process per store streams; the others return
/// at once and rely on the 30s poll, which stays the fallback.
pub fn watch(store: &Store) -> Result<()> {
    let Some(_watching) = store.watch_lock()? else {
        return Ok(());
    };
    while follower(store)? {
        // Stay quiet: this runs beside a provider's terminal UI; the stream
        // schedules its own retries in coordination.json.
        let _ = watch_session(
            store,
            |host| ssh(host, "aswap sync --serve --watch"),
            FIRST_PACKET,
            STREAM_IDLE,
        );
        std::thread::sleep(Duration::from_secs(1));
    }
    Ok(())
}
/// How often the fallback poller checks whether a poll is due.
const POLL_CHECK: Duration = Duration::from_secs(5);
/// Start a follower's sync helpers: the push stream (whoever takes the watch
/// lock first streams; the others keep trying so the stream moves to a
/// survivor when that process exits) and the fallback poller. Every caller
/// runs a poller, and `due()` plus the claim under the store lock make one
/// of them poll 30s after the last delivery, so a stream that is down,
/// flapping or silent never leaves the follower waiting on the monitor's
/// slow usage tick or on older releases' backoff.
pub fn spawn_sync(store: &Store) {
    if !follower(store).unwrap_or(false) {
        return;
    }
    let (watching, polling) = (store.clone(), store.clone());
    std::thread::spawn(move || {
        while follower(&watching).unwrap_or(false) {
            let _ = watch(&watching);
            std::thread::sleep(Duration::from_secs(5));
        }
    });
    std::thread::spawn(move || poll_loop(&polling, POLL_CHECK, || poll(&polling, None, false)));
}
/// Run `poll` every `every` while this store is a follower. `poll` only
/// exchanges when one is due, so this costs a file read per tick otherwise.
fn poll_loop(store: &Store, every: Duration, mut poll: impl FnMut() -> Result<usize>) {
    while follower(store).unwrap_or(false) {
        let _ = poll();
        std::thread::sleep(every);
    }
}
/// Hidden SSH-only transport; refuse credential output to a terminal or a local
/// invocation. Normal `sync --json` returns counts/role, never this packet.
pub fn serve(store: &Store, watch: bool) -> Result<()> {
    if std::io::stdout().is_terminal()
        || std::io::stdin().is_terminal()
        || std::env::var_os("SSH_CONNECTION").is_none()
    {
        return Err(Error("sync transport is restricted to an SSH pipe"));
    }
    if watch {
        return serve_watch(store);
    }
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(8193)
        .read_to_end(&mut bytes)
        .safe("cannot read sync request")?;
    if bytes.len() > 8192 {
        return Err(Error("sync request too large"));
    }
    let request: Request = serde_json::from_slice(&bytes).safe("sync: invalid-request")?;
    let packet = packet(store, &request).map_err(owner_packet_error)?;
    let mut output = std::io::stdout().lock();
    serde_json::to_writer(&mut output, &packet).safe("cannot send owner packet")?;
    output.flush().safe("cannot send owner packet")
}
fn owner_packet_error(e: Error) -> Error {
    if e.0.starts_with("sync:") {
        e
    } else {
        Error("sync: owner-store-error")
    }
}
/// What a follower's packet depends on: the account list and every
/// profile's auth file. Stats only; no store lock and no file contents.
fn auth_print(store: &Store) -> Vec<Option<crate::shared::Stamp>> {
    let mut print = vec![crate::shared::stamp(&store.root.join("state.json"))];
    for account in store.load().map(|s| s.accounts).unwrap_or_default() {
        print.push(
            store
                .profile(account.provider, &account.label)
                .ok()
                .and_then(|p| crate::shared::stamp(&p.join(account.provider.auth_file()))),
        );
    }
    print
}
/// The push stream: one packet per line at start, within a tick of any
/// profile auth change (a refresh revokes the old access token at once), and
/// a heartbeat every `HEARTBEAT`. Ends when the follower closes stdin or the
/// pipe breaks.
fn serve_watch(store: &Store) -> Result<()> {
    let mut input = BufReader::new(std::io::stdin());
    let mut line = Vec::new();
    input
        .by_ref()
        .take(8193)
        .read_until(b'\n', &mut line)
        .safe("cannot read sync request")?;
    if line.len() > 8192 {
        return Err(Error("sync request too large"));
    }
    let request: Request = serde_json::from_slice(&line).safe("sync: invalid-request")?;
    if request.protocol != WATCH_PROTOCOL || request.force.is_some() {
        return Err(Error("sync: version-mismatch"));
    }
    let closed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let closed = closed.clone();
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut input, &mut std::io::sink());
            closed.store(true, std::sync::atomic::Ordering::SeqCst);
        });
    }
    let single = Request {
        protocol: 1,
        force: None,
        nonce: None,
    };
    let mut sent: Option<(Vec<Option<crate::shared::Stamp>>, Instant)> = None;
    while !closed.load(std::sync::atomic::Ordering::SeqCst) {
        // Stamp before building: a change during the build sends again.
        let print = auth_print(store);
        if sent
            .as_ref()
            .is_none_or(|(last, at)| *last != print || at.elapsed() >= HEARTBEAT)
        {
            let packet = packet(store, &single).map_err(owner_packet_error)?;
            let mut bytes = serde_json::to_vec(&packet).safe("cannot send owner packet")?;
            drop(packet);
            bytes.push(b'\n');
            let mut output = std::io::stdout().lock();
            match output.write_all(&bytes).and_then(|_| output.flush()) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => return Ok(()),
                Err(_) => return Err(Error("cannot send owner packet")),
            }
            sent = Some((print, Instant::now()));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    /// The owner's local bookkeeping stays on the owner: a follower holds
    /// another copy of the login, so its hash and re-login mark mean nothing
    /// there.
    #[test]
    fn owner_only_cache_fields_stay_off_the_wire() {
        #[derive(Serialize)]
        struct Wire<'a>(#[serde(with = "packet_cache")] &'a Cached);
        let cache = Cached {
            auth_digest: Some("0011223344556677".into()),
            login_changed: true,
            usage_retry_until: 9000,
            ..Default::default()
        };
        let wire = serde_json::to_value(Wire(&cache)).unwrap();
        assert!(wire.get("auth_digest").is_none(), "{wire}");
        assert!(wire.get("login_changed").is_none(), "{wire}");
        assert_eq!(wire["usage_retry_until"], 9000);
    }
    fn seed() -> (tempfile::TempDir, Store) {
        let t = tempfile::tempdir().unwrap();
        let mut store = Store::open(t.path().join("store")).unwrap();
        store.sync_policy_path = t.path().join("sync-policy.json");
        let a = Account {
            provider: Provider::Claude,
            label: "one".into(),
        };
        let mut state = store.load().unwrap();
        state.accounts.push(a.clone());
        store.save(&state).unwrap();
        let profile = store.profile(a.provider, &a.label).unwrap();
        store::json_write(&profile.join(".credentials.json"),&json!({"claudeAiOauth":{"accessToken":"synthetic-owner-access","refreshToken":"synthetic-owner-refresh","expiresAt":9999999999999u64}})).unwrap();
        store::json_write(&profile.join(".claude.json"),&json!({"oauthAccount":{"accountUuid":"synthetic-owner"},"projects":{"synthetic-private-project":true}})).unwrap();
        let cached = Cached {
            usage: usage::Usage {
                windows: vec![usage::Window {
                    name: "five_hour".into(),
                    used_percent: 42.0,
                    resets_at: None,
                    duration_minutes: Some(300),
                    codex_slot: None,
                }],
                ..Default::default()
            },
            fetched_at: now(),
            next_poll_at: now() + 3600,
            ..Default::default()
        };
        store::json_write(&profile.join("usage-cache.json"), &cached).unwrap();
        owner(&store).unwrap();
        (t, store)
    }
    #[test]
    fn owner_packets_share_one_cache_and_never_export_refresh_capability_or_project_state() {
        let (_t, store) = seed();
        let request = Request {
            protocol: 1,
            force: None,
            nonce: None,
        };
        let one = packet(&store, &request).unwrap();
        let two = packet(&store, &request).unwrap();
        assert_eq!(
            one.profiles[0].cache.fetched_at,
            two.profiles[0].cache.fetched_at
        );
        let encoded = serde_json::to_vec(&one).unwrap();
        let text = String::from_utf8(encoded.clone()).unwrap();
        assert!(!text.contains("synthetic-owner-refresh"));
        assert!(!text.contains("synthetic-private-project"));
        let t = tempfile::tempdir().unwrap();
        let peer = Store::open(t.path().join("peer")).unwrap();
        let mut cfg = Settings {
            host: Some("synthetic-owner".into()),
            ..Default::default()
        };
        assert_eq!(
            install(&peer, serde_json::from_slice(&encoded).unwrap(), &mut cfg)
                .unwrap()
                .0,
            1
        );
        let auth: Value = store::json_read(
            &peer
                .profile(Provider::Claude, "one")
                .unwrap()
                .join(".credentials.json"),
        )
        .unwrap();
        assert!(auth["claudeAiOauth"].get("refreshToken").is_none());
        assert!(!is_owner(&peer).unwrap());
        let a = Account {
            provider: Provider::Claude,
            label: "one".into(),
        };
        let cache = usage::cached_force(&peer, &a, false).unwrap();
        assert_eq!(cache.used(now()), Some(42.0));
        // Followers consume imported cached quota and never invoke HTTP/refresh.
        assert!(
            !crate::refresh::refresh_with(&peer, &a, 99999999999, true, |_, _| panic!(
                "follower must never rotate"
            ))
            .unwrap()
        );
        let mut collision = packet(&store, &request).unwrap();
        collision.profiles[0].config =
            json!({"oauthAccount":{"accountUuid":"synthetic-different"}});
        assert!(install(&peer, collision, &mut cfg).is_err());
    }

    #[test]
    fn protocol_one_packets_keep_unverified_quota_blocked_across_versions() {
        let (_temp, store) = seed();
        let at = now();
        let request = Request {
            protocol: 1,
            force: None,
            nonce: None,
        };
        let mut packet = packet(&store, &request).unwrap();
        let profile = &mut packet.profiles[0];
        let full = usage::parse_claude(&json!({"seven_day":{"utilization":100}})).unwrap();
        let old = usage::updated(Cached::default(), Ok(full), at - 10);
        profile.cache = usage::updated(old, Ok(profile.cache.usage.clone()), at);
        let wire = serde_json::to_value(&packet).unwrap();
        let legacy_view = &wire["profiles"][0]["cache"];
        // Older readers ignore retained_limits and use the base cache error
        // to keep the account ineligible.
        assert!(legacy_view.get("unverified_limits").is_none());
        let legacy_cache: Cached = serde_json::from_value(legacy_view.clone()).unwrap();
        assert_eq!(legacy_cache.error.as_deref(), Some("usage-unverified"));
        assert_eq!(legacy_cache.used(at), None);

        let current: Packet = serde_json::from_value(wire.clone()).unwrap();
        let cache = &current.profiles[0].cache;
        assert!(cache.error.is_none());
        assert_eq!(cache.used(at), None);
        assert_eq!(cache.unverified_limits.len(), 1);

        let mut earlier = wire;
        let earlier_cache = &mut earlier["profiles"][0]["cache"];
        let retained = earlier_cache
            .as_object_mut()
            .unwrap()
            .remove("retained_limits")
            .unwrap();
        earlier_cache["unverified_limits"] = json!([retained[0]["window"]]);
        earlier_cache["error"] = Value::Null;
        let earlier: Packet = serde_json::from_value(earlier).unwrap();
        let cache = &earlier.profiles[0].cache;
        assert!(cache.error.is_none());
        assert_eq!(cache.used(at), None);
        assert_eq!(cache.unverified_limits.len(), 1);

        let named = usage::parse_codex(&json!({"rateLimits":{
            "secondary":{"usedPercent":7,"windowDurationMins":10080}
        }}))
        .unwrap();
        packet.profiles[0].cache = usage::updated(Cached::default(), Ok(named), at);
        let named_wire = serde_json::to_value(&packet).unwrap();
        let legacy_cache: Cached =
            serde_json::from_value(named_wire["profiles"][0]["cache"].clone()).unwrap();
        assert_eq!(legacy_cache.usage.windows[0].codex_slot, None);
        assert_eq!(legacy_cache.used(at), Some(7.0));
        let current: Packet = serde_json::from_value(named_wire).unwrap();
        assert_eq!(
            current.profiles[0].cache.usage.windows[0].codex_slot,
            Some(1)
        );
    }

    #[test]
    fn hosts_and_transport_cannot_be_injected_or_used_as_human_credential_output() {
        for bad in [
            "",
            "-oProxyCommand=synthetic",
            "synthetic;touch",
            "synthetic user",
            "user@example.com",
            "x\ncommand",
        ] {
            assert!(!valid_host(bad));
        }
        assert!(valid_host("synthetic-owner"));
        let (_t, store) = seed();
        assert!(serve(&store, false).is_err());
        assert!(serve(&store, true).is_err());
    }
    #[test]
    fn duplicate_identities_are_aliases_but_duplicate_labels_and_identity_changes_are_conflicts() {
        let (_t, store) = seed();
        let source = store.profile(Provider::Claude, "one").unwrap();
        let target = store.profile(Provider::Claude, "alias").unwrap();
        for file in [".credentials.json", ".claude.json", "usage-cache.json"] {
            let value: Value = store::json_read(&source.join(file)).unwrap();
            store::json_write(&target.join(file), &value).unwrap();
        }
        let mut state = store.load().unwrap();
        state.accounts.push(Account {
            provider: Provider::Claude,
            label: "alias".into(),
        });
        store.save(&state).unwrap();
        let request = Request {
            protocol: 1,
            force: None,
            nonce: None,
        };
        let p = packet(&store, &request).unwrap();
        assert_eq!(duplicate_count(&p), 1);
        let peer_dir = tempfile::tempdir().unwrap();
        let peer = Store::open(peer_dir.path().join("peer")).unwrap();
        let mut config = Settings::default();
        assert_eq!(install(&peer, p, &mut config).unwrap().0, 2);
        assert_eq!(peer.load().unwrap().accounts.len(), 2);
        let mut p = packet(&store, &request).unwrap();
        p.profiles[1].account.label = p.profiles[0].account.label.clone();
        assert!(
            install(&peer, p, &mut config)
                .unwrap_err()
                .0
                .contains("label-conflict")
        );
        let mut p = packet(&store, &request).unwrap();
        p.profiles[1].config = json!({"oauthAccount":{"accountUuid":"synthetic-other"}});
        assert!(
            install(&peer, p, &mut config)
                .unwrap_err()
                .0
                .contains("identity-conflict")
        );
        // Preflight failures do not replace either alias's credentials.
        let current = crate::identity::read(
            Provider::Claude,
            &peer.profile(Provider::Claude, "alias").unwrap(),
        )
        .unwrap();
        let original = crate::identity::read(Provider::Claude, &source).unwrap();
        assert!(crate::identity::same(&current, &original));
    }
    #[test]
    fn owner_role_and_protocol_are_distinct_and_owner_cannot_be_silently_demoted() {
        let (_t, store) = seed();
        let err = packet(
            &store,
            &Request {
                protocol: 2,
                force: None,
                nonce: None,
            },
        )
        .err()
        .unwrap();
        assert_eq!(err.0, "sync: version-mismatch");
        assert!(
            configure(&store, "synthetic-peer")
                .unwrap_err()
                .0
                .contains("owner-role-conflict")
        );
        assert!(is_owner(&store).unwrap());
        off(&store).unwrap();
        let err = packet(
            &store,
            &Request {
                protocol: 1,
                force: None,
                nonce: None,
            },
        )
        .err()
        .unwrap();
        assert!(err.0.contains("owner-not-configured"));
    }
    #[test]
    fn first_line_filter_never_forwards_unknown_text_or_suffixes() {
        assert_eq!(
            remote_line(b"aswap: sync server requires the configured refresh owner\n"),
            "owner-not-configured"
        );
        assert_eq!(
            remote_line(b"aswap: sync: version-mismatch\r\n"),
            "version-mismatch"
        );
        for bad in [
            "synthetic-private-token alice@example.com",
            "aswap: sync server requires the configured refresh owner alice@example.com",
            "aswap: sync: version-mismatch\x1b[31m",
            "{\"access_token\":\"synthetic-private-token\"}",
            "aswap: sync: version-mismatch\nsynthetic-second-line",
        ] {
            assert_eq!(remote_line(bad.as_bytes()), "redacted-unrecognized");
        }
        assert_eq!(remote_line(&[255, 254]), "redacted-unrecognized");
    }
    #[test]
    fn exchange_timeout_bad_response_and_stderr_drain_are_bounded() {
        let request = Request {
            protocol: 1,
            force: None,
            nonce: None,
        };
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 10"]);
        let start = Instant::now();
        let error = exchange_command(command, &request, Duration::from_millis(50))
            .err()
            .unwrap();
        assert_eq!(error.0, "sync: timeout");
        assert!(start.elapsed() < Duration::from_secs(2));
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "printf 'not-json'; printf 'synthetic-private-stderr' >&2",
        ]);
        let error = exchange_command(command, &request, Duration::from_secs(2))
            .err()
            .unwrap();
        assert!(error.0.contains("bad-response"));
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "printf 'aswap: sync: version-mismatch\\n' >&2; head -c 100000 /dev/zero >&2; exit 1",
        ]);
        let error = exchange_command(command, &request, Duration::from_secs(2))
            .err()
            .unwrap();
        assert_eq!(error.0, "sync: version-mismatch");
    }
    #[test]
    fn the_owner_sends_the_providers_answer_for_the_request_never_its_cache() {
        // agy.6 review: the nonce labels the provider's own answer.
        let (_t, owner) = seed();
        let account = owner.load().unwrap().accounts[0].clone();
        let sibling = Account {
            provider: Provider::Claude,
            label: "other".into(),
        };
        let mut state = owner.load().unwrap();
        state.accounts.insert(0, sibling.clone());
        owner.save(&state).unwrap();
        let sibling_path = owner.profile(sibling.provider, &sibling.label).unwrap();
        store::json_write(
            &sibling_path.join(sibling.provider.auth_file()),
            &json!({"claudeAiOauth":{"accessToken":"synthetic-sibling"}}),
        )
        .unwrap();
        store::json_write(
            &sibling_path.join("usage-cache.json"),
            &Cached {
                last_attempt: 42,
                ..Cached::default()
            },
        )
        .unwrap();
        // The owner's cache says 100%, the provider answers 20% now.
        let path = owner
            .profile(account.provider, &account.label)
            .unwrap()
            .join("usage-cache.json");
        let mut stale: Cached = store::json_read(&path).unwrap_or_default();
        stale.error = Some("provider-limit".into());
        stale.usage.windows = vec![usage::Window {
            name: "weekly".into(),
            used_percent: 100.0,
            resets_at: Some(now() + 3600),
            duration_minutes: Some(10080),
            codex_slot: None,
        }];
        store::json_write(&path, &stale).unwrap();
        let mut answer = stale.usage.clone();
        answer.windows[0].used_percent = 20.0;
        let request = Request {
            protocol: 1,
            force: Some(account.clone()),
            nonce: Some("synthetic-request".into()),
        };
        let ordinary_read = |_: &Account, _| panic!("nonce exchange must not run ordinary reads");
        let sent = packet_with(
            &owner,
            &request,
            |target| {
                assert!(same_label(target, &account));
                Some(answer.clone())
            },
            ordinary_read,
        )
        .unwrap();
        assert_eq!(sent.profiles.len(), 2);
        let sibling = &sent.profiles[0];
        assert_eq!(sibling.account.label, "other");
        assert_eq!(sibling.cache.last_attempt, 42);
        assert!(sibling.answered.is_none());
        let profile = sent
            .profiles
            .iter()
            .find(|p| p.account.label == account.label && p.account.provider == account.provider)
            .unwrap();
        assert_eq!(profile.answered.as_deref(), Some("synthetic-request"));
        assert_eq!(profile.cache.usage.windows[0].used_percent, 20.0);
        // The owner's bookkeeping goes with the answer (agy.7 review L1).
        assert_eq!(profile.cache.error.as_deref(), Some("provider-limit"));
        // No provider answer (or no commit): no label, whatever the cache.
        let sent = packet_with(
            &owner,
            &request,
            |target| {
                assert!(same_label(target, &account));
                None
            },
            ordinary_read,
        )
        .unwrap();
        let profile = sent
            .profiles
            .iter()
            .find(|p| p.account.label == account.label && p.account.provider == account.provider)
            .unwrap();
        assert!(profile.answered.is_none());
    }
    #[test]
    fn a_follower_takes_only_the_owners_reading_for_its_own_request() {
        // agy.5 review: provenance by request id, not timestamps.
        let account = Account {
            provider: Provider::Codex,
            label: "work".into(),
        };
        let at = now();
        let reading = |used: f64| Cached {
            usage: usage::Usage {
                windows: vec![usage::Window {
                    name: "weekly".into(),
                    used_percent: used,
                    resets_at: Some(at + 3600),
                    duration_minutes: Some(10080),
                    codex_slot: None,
                }],
                ..Default::default()
            },
            fetched_at: at,
            next_poll_at: at + 180,
            last_attempt: at,
            ..Default::default()
        };
        let packet = |answered: Option<String>, used: f64| Packet {
            protocol: 1,
            issued_at: now(),
            profiles: vec![Profile {
                account: account.clone(),
                auth: json!({"tokens":{"access_token":"synthetic-access","account_id":"synthetic"}}),
                config: json!({}),
                cache: reading(used),
                answered,
                auth_error_verified: false,
            }],
        };
        // The owner read it for this request: taken.
        let (_t, follower) = follower_store();
        let fresh = poll_fresh_with(&follower, &account, |_, request| {
            assert_eq!(
                request.force.as_ref().map(|a| a.label.as_str()),
                Some("work")
            );
            Ok(packet(request.nonce.clone(), 100.0))
        })
        .unwrap();
        assert_eq!(fresh.unwrap().windows[0].used_percent, 100.0);
        // An older owner (no echo), or another request's answer: not taken,
        // however new its timestamps look.
        for answered in [None, Some("another-request".to_owned())] {
            let (_t, follower) = follower_store();
            let fresh = poll_fresh_with(&follower, &account, |_, _| {
                Ok(packet(answered.clone(), 100.0))
            })
            .unwrap();
            assert!(fresh.is_none(), "{answered:?}");
        }
        let (_t, follower) = follower_store();
        let fresh = poll_fresh_with(&follower, &account, |_, request| {
            let mut response = packet(request.nonce.clone(), 100.0);
            response.profiles[0].account.label = "other".into();
            Ok(response)
        })
        .unwrap();
        assert!(fresh.is_none());

        let (_t, follower) = follower_store();
        policy(&follower, json!({"deny":["codex:work"]}));
        let fresh = poll_fresh_with(&follower, &account, |_, request| {
            Ok(packet(request.nonce.clone(), 100.0))
        })
        .unwrap();
        assert!(fresh.is_none());

        let (_t, follower) = follower_store();
        poll_with(&follower, None, true, |_, _| Ok(packet(None, 20.0))).unwrap();
        let last_issued = settings(&follower).unwrap().last_issued;
        let fresh = poll_fresh_with(&follower, &account, |_, request| {
            let mut response = packet(request.nonce.clone(), 100.0);
            response.issued_at = last_issued - 1;
            Ok(response)
        })
        .unwrap();
        assert!(fresh.is_none());
        // The owner can't be reached: none.
        let (_t, follower) = follower_store();
        assert!(
            poll_fresh_with(&follower, &account, |_, _| Err(Error("sync: unreachable"))).is_err()
        );
    }
    fn follower_store() -> (tempfile::TempDir, Store) {
        let t = tempfile::tempdir().unwrap();
        let mut store = Store::open(t.path().join("follower")).unwrap();
        store.sync_policy_path = t.path().join("sync-policy.json");
        store::json_write(
            &store.root.join("coordination.json"),
            &Settings {
                host: Some("synthetic-owner".into()),
                ..Settings::default()
            },
        )
        .unwrap();
        (t, store)
    }
    fn owner_packet(owner: &Store) -> Packet {
        packet(
            owner,
            &Request {
                protocol: 1,
                force: None,
                nonce: None,
            },
        )
        .unwrap()
    }
    fn policy(store: &Store, value: Value) {
        std::fs::write(&store.sync_policy_path, serde_json::to_vec(&value).unwrap()).unwrap();
    }
    #[test]
    fn profile_policy_defaults_exact_keys_deny_precedence_and_invalid_files() {
        let (_f, store) = follower_store();
        let a = Account {
            provider: Provider::Claude,
            label: "one".into(),
        };
        assert!(
            SyncPolicy::read(&store.sync_policy_path)
                .unwrap()
                .permits(&a)
        );
        for (value, allowed) in [
            (json!({"allow":null}), true),
            (json!({"allow":[]}), false),
            (json!({"allow":["codex:one"]}), false),
            (json!({"allow":["claude:One"]}), false),
            (json!({"allow":["claude:one"]}), true),
            (json!({"allow":["claude:one"],"deny":["claude:one"]}), false),
        ] {
            policy(&store, value);
            assert_eq!(
                SyncPolicy::read(&store.sync_policy_path)
                    .unwrap()
                    .permits(&a),
                allowed
            );
        }
        for value in [
            json!({"allow":["one"]}),
            json!({"allow":["other:one"]}),
            json!({"deny":["claude:../one"]}),
            json!({"allow":false}),
            json!({"deny":null}),
            json!({"typo":[]}),
        ] {
            policy(&store, value);
            assert_eq!(
                SyncPolicy::read(&store.sync_policy_path).err().unwrap().0,
                "sync: invalid-profile-policy"
            );
        }
        std::fs::write(&store.sync_policy_path, b"{").unwrap();
        assert!(SyncPolicy::read(&store.sync_policy_path).is_err());
        std::fs::write(&store.sync_policy_path, vec![b' '; 65537]).unwrap();
        assert!(SyncPolicy::read(&store.sync_policy_path).is_err());
        std::fs::remove_file(&store.sync_policy_path).unwrap();
        std::os::unix::fs::symlink(store.root.join("missing"), &store.sync_policy_path).unwrap();
        assert!(SyncPolicy::read(&store.sync_policy_path).is_err());
    }
    #[test]
    fn policy_filters_before_auth_checks_and_reload_applies_to_stale_packets() {
        let (_o, owner) = seed();
        let (_f, store) = follower_store();
        policy(&store, json!({"allow":[]}));
        let mut packet = owner_packet(&owner);
        packet.profiles[0].auth = json!({"invalid":"synthetic"});
        assert_eq!(accept(&store, packet).unwrap().count, 0);
        assert!(store.load().unwrap().accounts.is_empty());
        assert!(!store.profile(Provider::Claude, "one").unwrap().exists());
        // Role configuration does not own/overwrite the policy file.
        off(&store).unwrap();
        assert!(
            !SyncPolicy::read(&store.sync_policy_path)
                .unwrap()
                .permits(&owner.load().unwrap().accounts[0])
        );
        policy(&store, json!({"allow":["claude:one"]}));
        assert_eq!(accept(&store, owner_packet(&owner)).unwrap().count, 1);
        let before = std::fs::read(store.root.join("state.json")).unwrap();
        let auth = store
            .profile(Provider::Claude, "one")
            .unwrap()
            .join(".credentials.json");
        let old_auth = std::fs::read(&auth).unwrap();
        policy(&store, json!({"allow":[]}));
        let mut stale = owner_packet(&owner);
        stale.issued_at = settings(&store).unwrap().last_issued - 1;
        assert!(
            accept(&store, stale)
                .err()
                .unwrap()
                .0
                .starts_with("sync: excluded-local-profile")
        );
        assert_eq!(
            std::fs::read(store.root.join("state.json")).unwrap(),
            before
        );
        assert_eq!(std::fs::read(&auth).unwrap(), old_auth);
    }
    #[test]
    fn policy_rejects_existing_idle_active_and_busy_profiles_without_partial_install() {
        let (_o, owner) = seed();
        for busy in [false, true] {
            let (_f, store) = follower_store();
            accept(&store, owner_packet(&owner)).unwrap();
            let a = store.load().unwrap().accounts[0].clone();
            let lease = busy.then(|| store.lease(&a).unwrap());
            let before = std::fs::read(store.root.join("state.json")).unwrap();
            let auth = store
                .profile(a.provider, &a.label)
                .unwrap()
                .join(a.provider.auth_file());
            let bytes = std::fs::read(&auth).unwrap();
            policy(&store, json!({"deny":["claude:one"]}));
            let mut reply = owner_packet(&owner);
            reply.profiles[0].account.label = "two".into();
            assert!(
                accept(&store, reply)
                    .err()
                    .unwrap()
                    .0
                    .starts_with("sync: excluded-local-profile")
            );
            assert_eq!(
                std::fs::read(store.root.join("state.json")).unwrap(),
                before
            );
            assert_eq!(std::fs::read(&auth).unwrap(), bytes);
            assert!(!store.profile(Provider::Claude, "two").unwrap().exists());
            if busy {
                assert!(provider::remove(&store, a.provider, &a.label).is_err());
            }
            drop(lease);
            provider::remove(&store, a.provider, &a.label).unwrap();
            assert_eq!(accept(&store, owner_packet(&owner)).unwrap().count, 0);
        }
    }
    #[test]
    fn poll_and_watch_both_enforce_the_declarative_policy() {
        let (_o, owner) = seed();
        let (f, store) = follower_store();
        policy(&store, json!({"allow":[]}));
        assert_eq!(
            poll_with(&store, None, true, |_, _| Ok(owner_packet(&owner))).unwrap(),
            0
        );
        let reply = f.path().join("reply.json");
        std::fs::write(
            &reply,
            format!(
                "{}\n",
                serde_json::to_string(&owner_packet(&owner)).unwrap()
            ),
        )
        .unwrap();
        let watch = || {
            watch_session(
                &store,
                |_| {
                    let mut c = Command::new("sh");
                    c.args([
                        "-c",
                        &format!("head -n 1 >/dev/null; cat '{}'", reply.display()),
                    ]);
                    Ok(c)
                },
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
        };
        assert_eq!(watch().unwrap(), Some(1));
        assert!(store.load().unwrap().accounts.is_empty());
        // An atomic Home Manager symlink is supported and reread next packet.
        let managed = f.path().join("managed.json");
        std::fs::write(&managed, br#"{"allow":["claude:one"]}"#).unwrap();
        std::fs::remove_file(&store.sync_policy_path).unwrap();
        std::os::unix::fs::symlink(&managed, &store.sync_policy_path).unwrap();
        let mut cfg = settings(&store).unwrap();
        cfg.watch_next = 0;
        store::json_write(&store.root.join("coordination.json"), &cfg).unwrap();
        assert_eq!(watch().unwrap(), Some(1));
        assert_eq!(store.load().unwrap().accounts.len(), 1);
    }
    #[test]
    fn a_slow_exchange_never_holds_the_store_lock_or_starts_twice() {
        let (_o, owner) = seed();
        let (_f, store) = follower_store();
        let reply = owner_packet(&owner);
        let (started_tx, started) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        let slow = {
            let store = Store::open(store.root.clone()).unwrap();
            std::thread::spawn(move || {
                poll_with(&store, None, false, move |host, _| {
                    assert_eq!(host, "synthetic-owner");
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok(reply)
                })
            })
        };
        started.recv().unwrap();
        // Another launch takes the store lock at once while the exchange runs,
        let start = Instant::now();
        drop(store.lock().unwrap());
        assert!(start.elapsed() < Duration::from_secs(1));
        // and does not start a second exchange of its own.
        assert_eq!(
            poll_with(&store, None, false, |_, _| panic!("second exchange")).unwrap(),
            0
        );
        release.send(()).unwrap();
        assert_eq!(slow.join().unwrap().unwrap(), 1);
        let after = settings(&store).unwrap();
        assert!(after.last_sync > 0 && after.failures == 0);
        assert_eq!(store.load().unwrap().accounts.len(), 1);
    }
    #[test]
    fn a_failed_exchange_records_backoff_so_peers_do_not_retry() {
        let (_f, store) = follower_store();
        let error = poll_with(&store, None, false, |_, _| Err(Error("sync: timeout")))
            .err()
            .unwrap();
        assert_eq!(error.0, "sync: timeout");
        let after = settings(&store).unwrap();
        assert_eq!(after.failures, 1);
        assert!(after.last_attempt > 0 && after.last_sync == 0);
        // One failure retries 30s later; never the old 120-300s. Measured
        // from the recorded attempt, not a clock that may have ticked since.
        let attempt = after.last_attempt;
        assert!(!due(&after, attempt));
        assert!(!due(&after, attempt + 29));
        assert!(due(&after, attempt + 30));
        assert_eq!(
            poll_with(&store, None, false, |_, _| panic!("retried inside backoff")).unwrap(),
            0
        );
        // An explicit sync still goes through, and success clears the backoff.
        let (_o, owner) = seed();
        let reply = owner_packet(&owner);
        assert_eq!(poll_with(&store, None, true, |_, _| Ok(reply)).unwrap(), 1);
        let after = settings(&store).unwrap();
        assert_eq!(after.failures, 0);
        assert!(!due(&after, now()));
        assert!(due(&after, now() + 31));
    }
    #[test]
    fn a_follower_watch_installs_a_second_packet_pushed_after_the_first() {
        let (o, owner) = seed();
        let (f, store) = follower_store();
        let profile = owner.profile(Provider::Claude, "one").unwrap();
        let rotate = |token: &str| {
            store::json_write(&profile.join(".credentials.json"),&json!({"claudeAiOauth":{"accessToken":token,"refreshToken":"synthetic-owner-refresh","expiresAt":9999999999999u64}})).unwrap();
        };
        // The owner notices its own rotation from file stamps alone.
        let before = auth_print(&owner);
        rotate("synthetic-first-access");
        assert!(auth_print(&owner) != before);
        let first = o.path().join("first.json");
        std::fs::write(
            &first,
            [
                serde_json::to_vec(&owner_packet(&owner)).unwrap(),
                b"\n".to_vec(),
            ]
            .concat(),
        )
        .unwrap();
        rotate("synthetic-second-access");
        let second = o.path().join("second.json");
        std::fs::write(
            &second,
            [
                serde_json::to_vec(&owner_packet(&owner)).unwrap(),
                b"\n".to_vec(),
            ]
            .concat(),
        )
        .unwrap();
        let installed = store
            .profile(Provider::Claude, "one")
            .unwrap()
            .join(".credentials.json");
        let marker = f.path().join("request.json");
        // A fake owner: read the request line, push the first packet, wait
        // until the follower installed it, then push the rotation on the
        // same open stream.
        let script = format!(
            "head -n 1 > '{m}'; cat '{a}'; i=0; until grep -q synthetic-first-access '{p}' 2>/dev/null; do i=$((i+1)); [ $i -gt 200 ] && exit 3; sleep 0.02; done; cat '{b}'",
            m = marker.display(),
            a = first.display(),
            b = second.display(),
            p = installed.display(),
        );
        let start = Instant::now();
        let accepted = watch_session(
            &store,
            |host| {
                assert_eq!(host, "synthetic-owner");
                let mut command = Command::new("sh");
                command.args(["-c", &script]);
                Ok(command)
            },
            Duration::from_secs(5),
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(accepted, Some(2));
        assert!(start.elapsed() < Duration::from_secs(3));
        let request: Value = serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
        assert_eq!(request["protocol"], WATCH_PROTOCOL);
        let auth: Value = store::json_read(&installed).unwrap();
        assert_eq!(
            auth["claudeAiOauth"]["accessToken"],
            "synthetic-second-access"
        );
        assert!(auth["claudeAiOauth"].get("refreshToken").is_none());
        // A stream that delivered and then ended is not a failure.
        let after = settings(&store).unwrap();
        assert_eq!(after.failures, 0);
        assert!(after.last_sync >= after.last_attempt);
        // Only one process per store streams.
        let held = store.watch_lock().unwrap().unwrap();
        assert!(store.watch_lock().unwrap().is_none());
        watch(&store).unwrap();
        drop(held);
    }
    #[test]
    fn a_failed_or_hanging_watch_backs_off_itself_but_never_the_poll() {
        let (_f, store) = follower_store();
        let poll_state = |s: &Settings| (s.last_sync, s.last_attempt, s.failures);
        let before = settings(&store).unwrap();
        let fail = |script: &'static str, first: Duration| {
            watch_session(
                &store,
                move |_| {
                    let mut command = Command::new("sh");
                    command.args(["-c", script]);
                    Ok(command)
                },
                first,
                Duration::from_secs(5),
            )
            .unwrap_err()
        };
        // An owner that refuses the stream. It reads the request first, as
        // the real owner does: exiting before then races the follower's
        // write and reports request-write-failed instead.
        let error = fail(
            "IFS= read -r request || exit 2; printf 'aswap: sync: version-mismatch\\n' >&2; exit 1",
            Duration::from_secs(5),
        );
        assert_eq!(error.0, "sync: version-mismatch");
        let after = settings(&store).unwrap();
        assert_eq!(after.watch_failures, 1);
        assert!(after.watch_next >= now() + 110);
        assert!(poll_state(&after) == poll_state(&before));
        for at in [now(), now() + 31, now() + 300] {
            assert_eq!(due(&after, at), due(&before, at));
        }
        assert_eq!(
            watch_session(
                &store,
                |_| panic!("reconnected inside backoff"),
                Duration::from_secs(5),
                Duration::from_secs(5)
            )
            .unwrap(),
            None
        );
        // An older owner that waits for stdin EOF and never sends a packet:
        // give up quickly and leave it alone for ten minutes.
        let mut s = settings(&store).unwrap();
        s.watch_next = 0;
        store::json_write(&store.root.join("coordination.json"), &s).unwrap();
        let start = Instant::now();
        let error = fail("cat > /dev/null", Duration::from_millis(300));
        assert_eq!(error.0, NO_STREAM);
        assert!(start.elapsed() < Duration::from_secs(3));
        let after = settings(&store).unwrap();
        assert!(after.watch_next >= now() + 590);
        assert!(poll_state(&after) == poll_state(&before));
        for at in [now(), now() + 31, now() + 300] {
            assert_eq!(due(&after, at), due(&before, at));
        }
        // The poll fallback still runs on its own schedule.
        let (_o, owner) = seed();
        let reply = owner_packet(&owner);
        assert_eq!(poll_with(&store, None, false, |_, _| Ok(reply)).unwrap(), 1);
    }
    #[test]
    fn an_unchanged_heartbeat_leaves_installed_files_alone() {
        let (_o, owner) = seed();
        let (_f, store) = follower_store();
        let profile = store.profile(Provider::Claude, "one").unwrap();
        let first = owner_packet(&owner);
        {
            let _lock = store.lock().unwrap();
            accept(&store, first).unwrap();
        }
        let auth = crate::shared::stamp(&profile.join(".credentials.json"));
        let config = crate::shared::stamp(&profile.join(".claude.json"));
        let state = crate::shared::stamp(&store.root.join("state.json"));
        assert!(auth.is_some());
        let mut heartbeat = owner_packet(&owner);
        heartbeat.issued_at += 20;
        let heartbeat_issued = heartbeat.issued_at;
        {
            let _lock = store.lock().unwrap();
            accept(&store, heartbeat).unwrap();
        }
        assert!(crate::shared::stamp(&profile.join(".credentials.json")) == auth);
        assert!(crate::shared::stamp(&profile.join(".claude.json")) == config);
        assert!(crate::shared::stamp(&store.root.join("state.json")) == state);
        let after = settings(&store).unwrap();
        assert_eq!(after.last_issued, heartbeat_issued);
        assert!(after.last_sync > 0);
        // A changed token is still written.
        store::json_write(&owner.profile(Provider::Claude, "one").unwrap().join(".credentials.json"),&json!({"claudeAiOauth":{"accessToken":"synthetic-rotated","refreshToken":"synthetic-owner-refresh","expiresAt":9999999999999u64}})).unwrap();
        install(&store, owner_packet(&owner), &mut settings(&store).unwrap()).unwrap();
        assert!(crate::shared::stamp(&profile.join(".credentials.json")) != auth);
    }
    #[test]
    fn a_follower_hands_an_installed_rotation_to_its_live_views() {
        let (_o, owner) = seed();
        let (_f, store) = follower_store();
        install(&store, owner_packet(&owner), &mut settings(&store).unwrap()).unwrap();
        let a = Account {
            provider: Provider::Claude,
            label: "one".into(),
        };
        // A running view of the account, as View::prepare leaves it.
        let view = store.root.join("runtimes/claude/one/run-synthetic");
        let profile = store.profile(Provider::Claude, "one").unwrap();
        let installed: Value = store::json_read(&profile.join(".credentials.json")).unwrap();
        store::json_write(
            &view.join(".credentials.json"),
            &crate::refresh::launch_auth(Provider::Claude, &installed),
        )
        .unwrap();
        std::fs::write(view.with_extension("lock"), "one").unwrap();
        let lease = store.lease(&a).unwrap();
        lease.view(&view).unwrap();
        store::json_write(&owner.profile(Provider::Claude, "one").unwrap().join(".credentials.json"),&json!({"claudeAiOauth":{"accessToken":"synthetic-rotated","refreshToken":"synthetic-owner-refresh","expiresAt":9999999999999u64}})).unwrap();
        let mut packet = owner_packet(&owner);
        packet.issued_at += 1;
        {
            let _lock = store.lock().unwrap();
            accept(&store, packet).unwrap();
        }
        let handed: Value = store::json_read(&view.join(".credentials.json")).unwrap();
        assert_eq!(handed["claudeAiOauth"]["accessToken"], "synthetic-rotated");
        assert_eq!(
            handed["claudeAiOauth"]["refreshToken"],
            "aswap-owner-managed"
        );
    }
    #[test]
    fn a_follower_never_refreshes_even_for_its_own_running_session() {
        let (_o, owner) = seed();
        let (_f, store) = follower_store();
        install(&store, owner_packet(&owner), &mut settings(&store).unwrap()).unwrap();
        let a = Account {
            provider: Provider::Claude,
            label: "one".into(),
        };
        // Expired, forced and as an active run: still no refresh request.
        for active in [false, true] {
            let _lock = store.lock().unwrap();
            assert!(
                !crate::refresh::refresh_inner(&store, &a, u64::MAX / 2, true, active, |_, _| {
                    panic!("a follower must never rotate")
                })
                .unwrap()
            );
        }
        let auth: Value = store::json_read(
            &store
                .profile(Provider::Claude, "one")
                .unwrap()
                .join(".credentials.json"),
        )
        .unwrap();
        assert!(auth["claudeAiOauth"].get("refreshToken").is_none());
        // Its launch views carry only the public owner-managed sentinel.
        let launch = crate::refresh::launch_auth(Provider::Claude, &auth);
        assert_eq!(
            launch["claudeAiOauth"]["refreshToken"],
            "aswap-owner-managed"
        );
    }

    /// coordination.json as an older release writes it: no watch_* fields,
    /// and its own failure count after repeated failures.
    fn old_writer(store: &Store, last_sync: u64, last_attempt: u64, failures: u32) {
        store::json_write(
            &store.root.join("coordination.json"),
            &json!({"owner":false,"host":"synthetic-owner","last_sync":last_sync,
                "last_attempt":last_attempt,"failures":failures,"last_issued":0}),
        )
        .unwrap();
    }
    #[test]
    fn the_poll_backoff_is_capped_at_a_minute_whatever_older_releases_wrote() {
        let at = now();
        let s = |last_sync, last_attempt, failures| Settings {
            host: Some("synthetic-owner".into()),
            last_sync,
            last_attempt,
            failures,
            ..Default::default()
        };
        // Delivered 30s ago: due.
        assert!(due(&s(at - 30, at - 30, 0), at));
        assert!(!due(&s(at - 29, at - 29, 0), at));
        // In flight (claimed, unfinished): someone else retries after 60s.
        assert!(!due(&s(at - 600, at - 59, 0), at));
        assert!(due(&s(at - 600, at - 60, 0), at));
        // Failed once: 30s; failed many times (an old writer's count): 60s.
        assert!(due(&s(at - 600, at - 30, 1), at));
        assert!(!due(&s(at - 600, at - 59, 9), at));
        assert!(due(&s(at - 600, at - 60, u32::MAX), at));
        // A clock stepped back never postpones the poll.
        assert!(due(&s(at + 3600, at + 3600, 0), at));
        assert!(due(&s(0, at + 3600, 2), at));
        // An old writer dropped the watch fields: still readable, same rule.
        let (_f, store) = follower_store();
        old_writer(&store, at - 600, at - 61, 9);
        let read = settings(&store).unwrap();
        assert_eq!((read.watch_next, read.watch_failures), (0, 0));
        assert!(due(&read, at));
    }
    #[test]
    fn the_fallback_poller_polls_with_no_stream_and_an_old_writers_backoff() {
        let (_o, owner) = seed();
        let (_f, store) = follower_store();
        // The stream is down and an old release recorded nine failures; its
        // own rule would wait 300s. Last delivery and attempt were 61s ago.
        old_writer(&store, now() - 120, now() - 61, 9);
        let reply = std::cell::RefCell::new(Some(owner_packet(&owner)));
        let mut calls = 0;
        poll_loop(&store, Duration::from_millis(10), || {
            calls += 1;
            let result = poll_with(&store, None, false, |_, _| {
                Ok(reply.borrow_mut().take().expect("one exchange"))
            });
            if calls == 3 {
                // Stop the loop: it runs only while this store is a follower.
                off(&store).unwrap();
            }
            result
        });
        assert_eq!(calls, 3);
        // The first tick polled and installed; the next ones were not due.
        assert!(reply.borrow().is_none());
        assert_eq!(store.load().unwrap().accounts.len(), 1);
        let events = recent_events(&store, 10);
        let names: Vec<_> = events
            .iter()
            .map(|e| (e["kind"].as_str().unwrap(), e["event"].as_str().unwrap()))
            .collect();
        assert_eq!(names, [("poll", "claim"), ("poll", "installed")]);
    }
    #[test]
    fn a_stale_packet_counts_as_contact_but_a_clock_step_back_still_installs() {
        let (_o, owner) = seed();
        let (_f, store) = follower_store();
        let first = owner_packet(&owner);
        let issued = first.issued_at;
        {
            let _lock = store.lock().unwrap();
            accept(&store, first).unwrap();
        }
        let profile = store.profile(Provider::Claude, "one").unwrap();
        let rotate = |token: &str| {
            store::json_write(&owner.profile(Provider::Claude, "one").unwrap().join(".credentials.json"),&json!({"claudeAiOauth":{"accessToken":token,"refreshToken":"synthetic-owner-refresh","expiresAt":9999999999999u64}})).unwrap();
        };
        // A slower overlapping exchange: skipped, yet the poll is not left
        // looking in flight (which would wait out the in-flight backoff).
        rotate("synthetic-overlap");
        let mut slow = owner_packet(&owner);
        slow.issued_at = issued - 10;
        let mut s = settings(&store).unwrap();
        s.last_sync = 0;
        s.last_attempt = now();
        store::json_write(&store.root.join("coordination.json"), &s).unwrap();
        let done = {
            let _lock = store.lock().unwrap();
            accept(&store, slow).unwrap()
        };
        assert_eq!(done.event, "stale");
        let after = settings(&store).unwrap();
        assert!(after.last_sync >= after.last_attempt);
        assert_eq!(after.last_issued, issued);
        let auth: Value = store::json_read(&profile.join(".credentials.json")).unwrap();
        assert_eq!(
            auth["claudeAiOauth"]["accessToken"],
            "synthetic-owner-access"
        );
        // The owner's clock stepped back by an hour: install, don't skip
        // every packet until its clock catches up.
        rotate("synthetic-after-clock-step");
        let mut stepped = owner_packet(&owner);
        stepped.issued_at = issued - 3600;
        let done = {
            let _lock = store.lock().unwrap();
            accept(&store, stepped).unwrap()
        };
        assert_eq!(done.event, "installed");
        let auth: Value = store::json_read(&profile.join(".credentials.json")).unwrap();
        assert_eq!(
            auth["claudeAiOauth"]["accessToken"],
            "synthetic-after-clock-step"
        );
    }
    #[test]
    fn the_sync_log_is_private_secret_free_capped_and_shown_in_status() {
        use std::os::unix::fs::PermissionsExt;
        let (_o, owner) = seed();
        let (_f, store) = follower_store();
        poll_with(&store, None, true, |_, _| {
            Err(Error("sync: timeout; synthetic detail"))
        })
        .unwrap_err();
        let reply = owner_packet(&owner);
        poll_with(&store, None, true, |_, _| Ok(reply)).unwrap();
        // A heartbeat that changes nothing is not logged by the stream, and
        // a poll reports it as unchanged.
        let reply = owner_packet(&owner);
        poll_with(&store, None, true, |_, _| Ok(reply)).unwrap();
        let path = store.root.join(LOG);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let text = std::fs::read_to_string(&path).unwrap();
        for secret in [
            "synthetic-owner-access",
            "synthetic-owner-refresh",
            "synthetic-owner\"",
            "synthetic detail",
            "accessToken",
        ] {
            assert!(!text.contains(secret), "{secret} leaked into the sync log");
        }
        let events = recent_events(&store, 10);
        let names: Vec<_> = events
            .iter()
            .map(|e| (e["event"].as_str().unwrap(), e["code"].as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("claim", None),
                ("fail", Some("timeout")),
                ("claim", None),
                ("installed", None),
                ("claim", None),
                ("unchanged", None),
            ]
        );
        let fail = &events[1];
        assert_eq!(fail["failures"], 1);
        assert_eq!(fail["pid"], std::process::id());
        assert!(fail["next_poll"].as_u64().unwrap() >= fail["last_attempt"].as_u64().unwrap() + 30);
        let status = status(&store).unwrap();
        assert_eq!(status["events"].as_array().unwrap().len(), 6);
        assert!(status["next_poll"].as_u64().is_some());
        // Rotated at the size cap; the previous file is kept once.
        let filler = json!({"event":"x".repeat(1000)});
        for _ in 0..1100 {
            append_log(&path, &filler).unwrap();
        }
        assert!(std::fs::metadata(&path).unwrap().len() < LOG_LIMIT + 2048);
        assert!(store.root.join("sync.log.1").exists());
        // Stream events are logged with their own kind.
        let mut s = settings(&store).unwrap();
        s.watch_next = 0;
        store::json_write(&store.root.join("coordination.json"), &s).unwrap();
        watch_session(
            &store,
            |_| {
                let mut command = Command::new("sh");
                command.args([
                    "-c",
                    "IFS= read -r request || exit 2; printf 'aswap: sync: version-mismatch\\n' >&2; exit 1",
                ]);
                Ok(command)
            },
            Duration::from_secs(5),
            Duration::from_secs(5),
        )
        .unwrap_err();
        let events = recent_events(&store, 2);
        assert_eq!(events[0]["kind"], "stream");
        assert_eq!(events[0]["event"], "connect");
        assert_eq!(events[1]["event"], "fail");
        assert_eq!(events[1]["code"], "version-mismatch");
        assert!(events[1]["watch_next"].as_u64().unwrap() > now());
    }
}
#[cfg(test)]
mod packet_compat_tests {
    use super::*;

    #[test]
    fn a_packet_profile_of_an_unknown_provider_is_skipped() {
        let known = Profile {
            account: Account {
                provider: crate::provider::Provider::Codex,
                label: "work".into(),
            },
            auth: json!({"tokens":{"access_token":"synthetic"}}),
            config: json!({}),
            cache: Cached::default(),
            answered: None,
            auth_error_verified: false,
        };
        let mut value = serde_json::to_value(Packet {
            protocol: 1,
            issued_at: 1,
            profiles: vec![known],
        })
        .unwrap();
        let mut newer = value["profiles"][0].clone();
        newer["account"]["provider"] = "futurecli".into();
        value["profiles"].as_array_mut().unwrap().insert(0, newer);
        let packet: Packet = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(packet.profiles.len(), 1);
        assert_eq!(packet.profiles[0].account.label, "work");
        // A known provider's broken profile still fails the packet.
        value["profiles"][1]["account"]["label"] = 7.into();
        assert!(serde_json::from_value::<Packet>(value).is_err());
    }

    #[test]
    fn owner_verified_auth_error_stamps_follower_digest_while_legacy_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let owner = Store::open(dir.path().join("owner")).unwrap();
        let follower = Store::open(dir.path().join("follower")).unwrap();
        let account = Account {
            provider: Provider::Claude,
            label: "chatgpt1".into(),
        };
        let at = now();
        let auth_full = json!({
            "claudeAiOauth": {
                "accessToken": "synthetic-owner-access-token",
                "refreshToken": "synthetic-owner-refresh-token",
                "expiresAt": (at + 3600) * 1000
            }
        });
        {
            let _lock = owner.lock().unwrap();
            let mut state = owner.load().unwrap();
            state.accounts.push(account.clone());
            owner.save(&state).unwrap();
            let profile = owner.profile(Provider::Claude, "chatgpt1").unwrap();
            std::fs::create_dir_all(&profile).unwrap();
            store::json_write(&profile.join(".credentials.json"), &auth_full).unwrap();
            let verified_cache = Cached {
                error: Some("http-401".into()),
                http_status: Some(401),
                auth_digest: crate::usage::credential_digest_from_value(
                    Provider::Claude,
                    &auth_full,
                ),
                last_attempt: at,
                next_poll_at: at + 900,
                ..Default::default()
            };
            store::json_write(&profile.join("usage-cache.json"), &verified_cache).unwrap();
        }
        // Mark `owner` as refresh owner, export -> wire roundtrip -> install on follower.
        super::owner(&owner).unwrap();
        let req = Request {
            protocol: 1,
            force: None,
            nonce: None,
        };
        let export = |s: &Store| {
            packet_with(
                s,
                &req,
                |_| None,
                |a, _| {
                    let p = s.profile(a.provider, &a.label)?;
                    store::json_read(&p.join("usage-cache.json"))
                },
            )
            .unwrap()
        };
        let packet = export(&owner);
        assert!(packet.profiles[0].auth_error_verified);
        let wire = serde_json::to_string(&packet).unwrap();
        let decoded: Packet = serde_json::from_str(&wire).unwrap();
        let mut settings = Settings {
            owner: false,
            host: Some("synthetic-owner".into()),
            ..Default::default()
        };
        install(&follower, decoded, &mut settings).unwrap();
        let follower_profile = follower.profile(Provider::Claude, "chatgpt1").unwrap();
        let launched = crate::usage::access_token_digest(
            Provider::Claude,
            &follower_profile.join(".credentials.json"),
        )
        .unwrap();
        assert!(
            crate::usage::cached_access_auth_expired(&follower, &account, Some(&launched), at),
            "owner-verified 401 must corroborate on follower despite stripped refresh token"
        );

        // Legacy digestless owner 401 must NOT be marked verified or backfilled.
        let owner_profile = owner.profile(Provider::Claude, "chatgpt1").unwrap();
        let legacy_cache = Cached {
            error: Some("http-401".into()),
            http_status: Some(401),
            auth_digest: None,
            last_attempt: at + 1,
            next_poll_at: at + 900,
            ..Default::default()
        };
        store::json_write(&owner_profile.join("usage-cache.json"), &legacy_cache).unwrap();
        let packet2 = export(&owner);
        assert!(!packet2.profiles[0].auth_error_verified);
        // Clear follower's verified digest to simulate a legacy digestless follower row too.
        store::json_write(&follower_profile.join("usage-cache.json"), &legacy_cache).unwrap();
        let decoded2: Packet =
            serde_json::from_str(&serde_json::to_string(&packet2).unwrap()).unwrap();
        install(&follower, decoded2, &mut settings).unwrap();
        assert!(
            !crate::usage::cached_access_auth_expired(&follower, &account, Some(&launched), at),
            "digestless legacy 401 must never be backfilled or corroborated"
        );
    }
}
