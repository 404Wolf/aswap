//! Per-run model eligibility. Never infer access from an account label or tier.
use crate::{
    Error, Result, Safe, now,
    provider::Provider,
    store::{self, Account, Store},
    usage::{self, Cached},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

#[derive(Default)]
pub struct Gate {
    pub required: Option<String>,
    pub pin: bool,
    home: PathBuf,
    overrides: Vec<String>,
    cwd: PathBuf,
    profile: Option<String>,
    // Access token fingerprint prevents reusing a catalog after login replacement.
    checked: BTreeMap<String, (Vec<u8>, u64, bool)>,
    rejected: BTreeSet<String>,
    /// An agy session's model family: its quota is judged by that family's
    /// buckets only (None: unknown model, every bucket).
    agy_family: Option<crate::agy::Family>,
}
fn request(home: &Path, overrides: &[String], method: &str, params: Value) -> Result<Value> {
    usage::codex_request(
        home,
        &std::cell::Cell::new(usage::Failure::new("codex-rpc-unavailable")),
        overrides,
        method,
        params,
    )
}
fn model_name(value: &str) -> Result<String> {
    // A model is a provider identifier, never terminal control text or a prompt.
    if value.is_empty()
        || value.len() > 256
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_/.:".contains(&b))
    {
        return Err(Error(
            "invalid model identifier for automatic account selection",
        ));
    }
    Ok(value.into())
}
fn merge_profile(base: &mut toml::Value, layer: toml::Value) {
    if let (Some(base), Some(layer)) = (base.as_table_mut(), layer.as_table()) {
        for (key, value) in layer {
            if let Some(before) = base.get_mut(key) {
                merge_profile(before, value.clone());
            } else {
                base.insert(key.clone(), value.clone());
            }
        }
    } else {
        *base = layer;
    }
}
fn option(arg: &str) -> (&str, Option<&str>) {
    if arg.len() > 2
        && ["-m", "-c", "-p", "-C"]
            .iter()
            .any(|flag| arg.starts_with(flag))
    {
        let value = &arg[2..];
        return (&arg[..2], Some(value.strip_prefix('=').unwrap_or(value)));
    }
    arg.split_once('=')
        .map_or((arg, None), |(key, value)| (key, Some(value)))
}
impl Gate {
    pub fn new(provider: Provider, args: &[String]) -> Result<Self> {
        if provider == Provider::Agy {
            return Ok(Self {
                agy_family: match crate::agy::current_home() {
                    Ok(home) => crate::agy::launch_family(args, &home),
                    Err(_) => crate::agy::session_model(args).and_then(crate::agy::model_family),
                },
                ..Self::default()
            });
        }
        if provider != Provider::Codex {
            return Ok(Self::default());
        }
        let mut gate = Self {
            home: Provider::Codex.current_home()?,
            cwd: std::env::current_dir().safe("cannot resolve model config directory")?,
            ..Self::default()
        };
        let mut explicit = None;
        let mut i = 0;
        while i < args.len() {
            let (key, inline) = option(&args[i]);
            if key == "--" {
                break;
            }
            if matches!(
                key,
                "-m" | "--model" | "-c" | "--config" | "-p" | "--profile" | "-C" | "--cd"
            ) {
                let value = if let Some(v) = inline {
                    v
                } else {
                    i += 1;
                    args.get(i)
                        .ok_or(Error("missing model/config option value"))?
                };
                match key {
                    "-m" | "--model" => explicit = Some(model_name(value)?),
                    "-c" | "--config" => {
                        gate.overrides.extend(["-c".into(), value.into()]);
                    }
                    "-p" | "--profile" => {
                        store::label(value)?;
                        gate.profile = Some(value.into());
                    }
                    _ => gate.cwd = gate.cwd.join(value),
                }
            }
            i += 1;
        }
        // Explicit -m wins over config. Otherwise ask Codex to resolve config
        // layers/profiles/overrides itself, rather than implementing TOML rules.
        gate.pin = explicit.is_none();
        gate.required = explicit;
        Ok(gate)
    }
    fn auth(store: &Store, a: &Account) -> Result<Value> {
        store::json_read(
            &store
                .profile(a.provider, &a.label)?
                .join(a.provider.auth_file()),
        )
    }
    fn fingerprint(auth: &Value) -> Vec<u8> {
        ring::digest::digest(&ring::digest::SHA256, auth.to_string().as_bytes())
            .as_ref()
            .to_vec()
    }
    fn probe_home(&self, store: &Store, a: &Account) -> Result<tempfile::TempDir> {
        let temporary = tempfile::tempdir().safe("cannot prepare model eligibility check")?;
        let auth = Self::auth(store, a)?;
        store::json_write(
            &temporary.path().join(a.provider.auth_file()),
            &crate::refresh::access_only(a.provider, &auth),
        )?;
        let config = self.home.join("config.toml");
        if config.exists() || self.profile.is_some() {
            let mut bytes = if config.exists() {
                std::fs::read(config).safe("cannot read model configuration")?
            } else {
                Vec::new()
            };
            if let Some(profile) = &self.profile {
                let layer =
                    std::fs::read_to_string(self.home.join(format!("{profile}.config.toml")))
                        .safe("cannot read selected Codex model profile")?;
                let mut base: toml::Value = toml::from_str(
                    std::str::from_utf8(&bytes).safe("invalid model configuration")?,
                )
                .safe("invalid model configuration")?;
                let layer: toml::Value =
                    toml::from_str(&layer).safe("invalid Codex model profile")?;
                merge_profile(&mut base, layer);
                bytes = toml::to_string(&base)
                    .safe("cannot prepare model profile")?
                    .into_bytes();
            }
            store::atomic(&temporary.path().join("config.toml"), &bytes)?;
        }
        Ok(temporary)
    }
    fn catalog(&self, home: &Path) -> Result<Vec<Value>> {
        let mut rows = Vec::new();
        let mut cursor = Value::Null;
        for _ in 0..16 {
            let result = request(
                home,
                &self.overrides,
                "model/list",
                json!({"includeHidden":true,"limit":100,"cursor":cursor}),
            )?;
            rows.extend(
                result["data"]
                    .as_array()
                    .ok_or(Error(
                        "invalid model catalog; automatic account switch refused",
                    ))?
                    .iter()
                    .cloned(),
            );
            let next = result.get("nextCursor").cloned().unwrap_or(Value::Null);
            if next.is_null() {
                return Ok(rows);
            }
            if next == cursor || !next.is_string() {
                break;
            }
            cursor = next;
        }
        Err(Error(
            "model catalog pagination incomplete; automatic account switch refused",
        ))
    }
    pub fn resolve(&mut self, store: &Store, current: &Account) -> Result<()> {
        if current.provider != Provider::Codex || self.required.is_some() {
            return Ok(());
        }
        let home = self.probe_home(store, current)?;
        let config = request(
            home.path(),
            &self.overrides,
            "config/read",
            json!({"includeLayers":false,"cwd":self.cwd}),
        ).map_err(|_| Error("cannot resolve session model from Codex config; specify --model for automatic account switching"))?;
        let model = if let Some(m) = config.pointer("/config/model").and_then(Value::as_str) {
            m.to_owned()
        } else {
            self.catalog(home.path())?
                .into_iter()
                .find(|m| m["isDefault"] == true)
                .and_then(|m| m["model"].as_str().map(str::to_owned))
                .ok_or(Error(
                    "cannot determine session model; specify --model before automatic switching",
                ))?
        };
        self.required = Some(model_name(&model)?);
        Ok(())
    }
    /// At a switch, follow the model the session itself last ran with
    /// (`model`, its rollout's newest turn_context), so the resume runs the
    /// session's effective model. Precedence: that model, then the launch's
    /// --model, then the model resolved from config at launch; the target
    /// account's own config never decides. None (no rollout, unreadable, or
    /// naming no model) keeps the launch model. `sticky` is the restart's
    /// sticky arguments: its model flags are replaced by `--model <model>`.
    pub fn follow(&mut self, model: Option<String>, sticky: Option<&mut Vec<String>>) {
        let Some(model) = model.and_then(|m| model_name(&m).ok()) else {
            return;
        };
        if self.required.is_none() || self.required.as_deref() == Some(model.as_str()) {
            // Not a Codex auto session, or nothing changed.
            return;
        }
        self.required = Some(model.clone());
        // Support was checked, and rejections made, for the old model.
        self.checked.clear();
        self.rejected.clear();
        if let Some(sticky) = sticky {
            let mut kept = Vec::with_capacity(sticky.len() + 2);
            let mut i = 0;
            while i < sticky.len() {
                let arg = &sticky[i];
                if arg == "-m" || arg == "--model" {
                    i += 2;
                    continue;
                }
                if arg.starts_with("--model=") || (arg.starts_with("-m") && arg.len() > 2) {
                    i += 1;
                    continue;
                }
                kept.push(arg.clone());
                i += 1;
            }
            kept.extend(["--model".into(), model]);
            *sticky = kept;
        }
    }
    pub fn reject(&mut self, account: &Account) {
        self.rejected.insert(account.label.clone());
    }
    pub fn allows_cached(&self, store: &Store, account: &Account) -> bool {
        if self.required.is_none() {
            return true;
        }
        if self.rejected.contains(&account.label) {
            return false;
        }
        let Ok(auth) = Self::auth(store, account) else {
            return false;
        };
        self.checked
            .get(&account.label)
            .is_some_and(|(fingerprint, at, supported)| {
                *supported
                    && now().saturating_sub(*at) < 300
                    && *fingerprint == Self::fingerprint(&auth)
            })
    }
    fn allows(&mut self, store: &Store, account: &Account) -> bool {
        let Some(model) = self.required.clone() else {
            return true;
        };
        if self.rejected.contains(&account.label) {
            return false;
        }
        let Ok(auth) = Self::auth(store, account) else {
            return false;
        };
        let fingerprint = Self::fingerprint(&auth);
        if let Some((before, at, supported)) = self.checked.get(&account.label)
            && *before == fingerprint
            && now().saturating_sub(*at) < 300
        {
            return *supported;
        }
        let supported = self
            .probe_home(store, account)
            .and_then(|home| self.catalog(home.path()))
            .is_ok_and(|rows| {
                rows.iter()
                    .any(|row| row["model"] == model || row["id"] == model)
            });
        self.checked
            .insert(account.label.clone(), (fingerprint, now(), supported));
        if !supported {
            eprintln!(
                "aswap: skipping codex:{}: model {model} is unavailable or could not be verified",
                account.label
            );
        }
        supported
    }
    /// Keep current quota for threshold decisions, but deny unsupported targets.
    pub fn filter(
        &mut self,
        store: &Store,
        current: &str,
        mut entries: Vec<(Account, Cached)>,
    ) -> Vec<(Account, Cached)> {
        self.project(&mut entries);
        for (account, cache) in &mut entries {
            if account.label != current
                && (cache.used(now()).is_some()
                    || crate::usage::rate_limited_last_known(cache, now()).is_some())
                && !self.allows(store, account)
            {
                cache.error = Some("model-unavailable".into());
            }
        }
        entries
    }
    pub fn filter_cached(
        &self,
        store: &Store,
        current: &str,
        mut entries: Vec<(Account, Cached)>,
    ) -> Vec<(Account, Cached)> {
        self.project(&mut entries);
        for (account, cache) in &mut entries {
            if account.label != current && !self.allows_cached(store, account) {
                cache.error = Some("model-unavailable".into());
            }
        }
        entries
    }
    /// An agy session's model changed in the TUI (/model): judge it by the
    /// new model's family from now on (unknown: every bucket).
    pub fn follow_agy(&mut self, model: Option<String>) {
        if let Some(model) = model.and_then(|m| model_name(&m).ok()) {
            self.agy_family = crate::agy::model_family(&model);
        }
    }
    /// The agy session's model family, if known.
    pub fn agy_family(&self) -> Option<crate::agy::Family> {
        self.agy_family
    }
    /// agy readings as the session's model family sees them.
    fn project(&self, entries: &mut [(Account, Cached)]) {
        let Some(family) = self.agy_family else {
            return;
        };
        for (account, cache) in entries {
            if account.provider == Provider::Agy {
                crate::agy::for_family(cache, family);
            }
        }
    }
    pub fn report_none(&self) {
        if let Some(model) = &self.required {
            eprintln!(
                "aswap: no eligible account with verified support for model {model} and available quota; keeping the session model unchanged"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// agy quota is per model family: `gemini-*` buckets for Gemini models,
    /// `3p-*` for Claude and GPT. A session is judged by its own family.
    fn agy_entry(label: &str, gemini: f64, third_party: f64) -> (Account, Cached) {
        let window = |name: &str, used: f64, minutes: u64| usage::Window {
            name: name.into(),
            used_percent: used,
            resets_at: Some(4_070_995_200),
            duration_minutes: Some(minutes),
            codex_slot: None,
        };
        let cache = Cached {
            usage: usage::Usage {
                windows: vec![
                    window("gemini-weekly", gemini, 10080),
                    window("gemini-5h", 0.0, 300),
                    window("3p-weekly", third_party, 10080),
                    window("3p-5h", 0.0, 300),
                ],
                ..Default::default()
            },
            fetched_at: AGY_AT,
            next_poll_at: AGY_AT + 180,
            last_attempt: AGY_AT,
            ..Default::default()
        };
        (
            Account {
                provider: Provider::Agy,
                label: label.into(),
            },
            cache,
        )
    }
    const AGY_AT: u64 = 1_800_000_000;
    /// Live recovery after a quota notice: which account `choose` moves to.
    fn agy_recovery(args: &[&str], entries: Vec<(Account, Cached)>) -> Option<String> {
        let t = tempfile::tempdir().unwrap();
        agy_recovery_in(t.path(), args, entries)
    }
    fn agy_recovery_in(
        home: &Path,
        args: &[&str],
        entries: Vec<(Account, Cached)>,
    ) -> Option<String> {
        let t = tempfile::tempdir().unwrap();
        let store = Store::open(t.path().join("store")).unwrap();
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let mut gate = Gate {
            agy_family: crate::agy::launch_family(&args, home),
            ..Gate::default()
        };
        let entries = gate.filter(&store, "current", entries);
        let settings = store::Auto::default();
        usage::choose("current", &entries, &settings, AGY_AT + 5, true, None)
            .map(|a| a.label.clone())
    }
    fn agy_pool() -> Vec<(Account, Cached)> {
        vec![
            agy_entry("current", 100.0, 100.0),
            // Gemini room, Claude/GPT spent.
            agy_entry("gemini-room", 0.0, 100.0),
            // Claude/GPT room, Gemini nearly spent.
            agy_entry("third-party-room", 95.0, 0.0),
        ]
    }
    #[test]
    fn a_gemini_session_is_judged_by_the_gemini_buckets() {
        for args in [
            &["--model", "gemini-4-neon-xhigh"][..],
            &["--model=gemini-3-flash"][..],
        ] {
            assert_eq!(
                agy_recovery(args, agy_pool()).as_deref(),
                Some("gemini-room")
            );
        }
    }
    #[test]
    fn a_claude_or_gpt_session_is_judged_by_the_third_party_buckets() {
        for args in [
            &["--model", "claude-opus-4-6-thinking"][..],
            &["--model", "gpt-oss-120b-medium"][..],
        ] {
            assert_eq!(
                agy_recovery(args, agy_pool()).as_deref(),
                Some("third-party-room"),
                "{args:?}"
            );
        }
        // A Claude session stays put on an account whose Gemini week is
        // spent but whose Claude/GPT quota has room.
        let t = tempfile::tempdir().unwrap();
        let store = Store::open(t.path().join("store")).unwrap();
        let mut gate = Gate::new(
            Provider::Agy,
            &["--model".into(), "claude-sonnet-4-6".into()],
        )
        .unwrap();
        let entries = gate.filter(
            &store,
            "current",
            vec![
                agy_entry("current", 100.0, 20.0),
                agy_entry("other", 0.0, 0.0),
            ],
        );
        let settings = store::Auto::default();
        assert_eq!(entries[0].1.used(AGY_AT + 5), Some(20.0));
        assert!(usage::choose("current", &entries, &settings, AGY_AT + 5, false, None).is_none());
    }
    #[test]
    fn a_gemini_launch_that_switches_to_claude_is_judged_by_the_third_party_buckets() {
        let t = tempfile::tempdir().unwrap();
        let store = Store::open(t.path().join("store")).unwrap();
        let mut gate = Gate::new(
            Provider::Agy,
            &["--model".into(), "gemini-4-neon-xhigh".into()],
        )
        .unwrap();
        gate.follow_agy(Some("claude-sonnet-4-6".into()));
        let entries = gate.filter(&store, "current", agy_pool());
        let settings = store::Auto::default();
        let target = usage::choose("current", &entries, &settings, AGY_AT + 5, true, None);
        assert_eq!(target.map(|a| a.label.as_str()), Some("third-party-room"));
        // No model in the transcript (yet): the launch family stays.
        let mut gate = Gate::new(
            Provider::Agy,
            &["--model".into(), "gemini-4-neon-xhigh".into()],
        )
        .unwrap();
        gate.follow_agy(None);
        let entries = gate.filter(&store, "current", agy_pool());
        let target = usage::choose("current", &entries, &settings, AGY_AT + 5, true, None);
        assert_eq!(target.map(|a| a.label.as_str()), Some("gemini-room"));
        // A model of no known family: every bucket.
        let mut gate = Gate::new(
            Provider::Agy,
            &["--model".into(), "gemini-4-neon-xhigh".into()],
        )
        .unwrap();
        gate.follow_agy(Some("mystery-9".into()));
        let entries = gate.filter(&store, "current", agy_pool());
        let target = usage::choose("current", &entries, &settings, AGY_AT + 5, true, None);
        assert_eq!(target.map(|a| a.label.as_str()), Some("third-party-room"));
    }
    #[test]
    fn an_unknown_or_missing_agy_model_is_judged_by_every_bucket() {
        for args in [&["--model", "mystery-9"][..], &[][..]] {
            // Max over all buckets: gemini-room is at 100, third-party-room at 95.
            assert_eq!(
                agy_recovery(args, agy_pool()).as_deref(),
                Some("third-party-room"),
                "{args:?}"
            );
            let mut pool = agy_pool();
            pool[2] = agy_entry("third-party-room", 95.0, 100.0);
            assert_eq!(agy_recovery(args, pool), None, "{args:?}");
        }
    }
    #[test]
    fn a_missing_model_flag_uses_agy_settings_json_model_family() {
        let home = tempfile::tempdir().unwrap();
        let settings = home.path().join("antigravity-cli").join("settings.json");
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::fs::write(&settings, r#"{"model":"Gemini Neon (High)"}"#).unwrap();
        assert_eq!(
            agy_recovery_in(home.path(), &[], agy_pool()).as_deref(),
            Some("gemini-room")
        );
    }
    #[test]
    fn profile_overlay_preserves_base_and_overrides_nested_values() {
        let mut base: toml::Value =
            toml::from_str("model='base'\n[features]\na=true\nb=false").unwrap();
        let layer: toml::Value = toml::from_str("model='profile'\n[features]\nb=true").unwrap();
        merge_profile(&mut base, layer);
        assert_eq!(base["model"].as_str(), Some("profile"));
        assert_eq!(base["features"]["a"].as_bool(), Some(true));
        assert_eq!(base["features"]["b"].as_bool(), Some(true));
    }
    #[test]
    fn credential_replacement_invalidates_model_evidence() {
        let t = tempfile::tempdir().unwrap();
        let store = Store::open(t.path().join("store")).unwrap();
        let a = Account {
            provider: Provider::Codex,
            label: "synthetic".into(),
        };
        let path = store
            .profile(a.provider, &a.label)
            .unwrap()
            .join("auth.json");
        let original = json!({"tokens":{"access_token":"synthetic-one"}});
        store::json_write(&path, &original).unwrap();
        let mut gate = Gate {
            required: Some("synthetic-sol".into()),
            ..Gate::default()
        };
        gate.checked
            .insert(a.label.clone(), (Gate::fingerprint(&original), now(), true));
        assert!(gate.allows_cached(&store, &a));
        store::json_write(&path, &json!({"tokens":{"access_token":"synthetic-two"}})).unwrap();
        assert!(!gate.allows_cached(&store, &a));
    }
    #[test]
    fn option_values_cover_joined_short_flags_and_inline_long_flags() {
        assert_eq!(option("-msynthetic-sol"), ("-m", Some("synthetic-sol")));
        assert_eq!(
            option("--model=synthetic-sol"),
            ("--model", Some("synthetic-sol"))
        );
        assert_eq!(
            option("-cmodel=\"synthetic-sol\""),
            ("-c", Some("model=\"synthetic-sol\""))
        );
    }
    #[test]
    fn model_identifiers_cannot_inject_terminal_output() {
        assert!(model_name("synthetic-sol").is_ok());
        assert!(model_name("synthetic\nsecret").is_err());
        assert!(model_name("\u{1b}[31m").is_err());
    }
}

#[cfg(test)]
mod follow_tests {
    use super::*;
    fn gate(required: &str) -> Gate {
        Gate {
            required: Some(required.into()),
            ..Gate::default()
        }
    }
    #[test]
    fn the_sessions_own_model_replaces_every_model_flag_and_keeps_the_rest() {
        for flags in [
            vec!["--model", "x"],
            vec!["-m", "x"],
            vec!["--model=x"],
            vec!["-mx"],
            vec![],
        ] {
            let mut sticky: Vec<String> = ["-c", "service_tier=\"ultrafast\""]
                .into_iter()
                .chain(flags.clone())
                .chain(["--search"])
                .map(str::to_owned)
                .collect();
            let mut g = gate("x");
            g.follow(Some("y".into()), Some(&mut sticky));
            assert_eq!(g.required.as_deref(), Some("y"));
            assert_eq!(
                sticky,
                [
                    "-c",
                    "service_tier=\"ultrafast\"",
                    "--search",
                    "--model",
                    "y"
                ],
                "{flags:?}"
            );
        }
    }
    #[test]
    fn no_session_model_keeps_the_launch_model() {
        let mut sticky: Vec<String> = vec!["--model".into(), "x".into()];
        let mut g = gate("x");
        g.follow(None, Some(&mut sticky));
        assert_eq!(g.required.as_deref(), Some("x"));
        assert_eq!(sticky, ["--model", "x"]);
        // Not a Codex auto session: nothing to follow.
        let mut none = Gate::default();
        none.follow(Some("y".into()), None);
        assert_eq!(none.required, None);
    }
}
