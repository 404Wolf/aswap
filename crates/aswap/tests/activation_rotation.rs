//! `switch --activate-live` after the profile's login was replaced (agy.3
//! review, t4hf's activation control). Synthetic logins only.
use serde_json::{Value, json};
use std::{fs, path::Path, process::Command};

fn login(provider: &str, account: &str, value: &str) -> Value {
    let token = format!("synthetic-{value}");
    if provider == "codex" {
        json!({"tokens":{"account_id":account,"access_token":token,"refresh_token":token}})
    } else {
        json!({"claudeAiOauth":{"accessToken":token,"refreshToken":token}})
    }
}
fn write(path: &Path, data: &Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let draft = path.with_extension("review-draft");
    fs::write(&draft, serde_json::to_vec(data).unwrap()).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&draft, fs::Permissions::from_mode(0o600)).unwrap();
    fs::rename(&draft, path).unwrap();
}
struct Case {
    _tmp: tempfile::TempDir,
    root: std::path::PathBuf,
    provider: &'static str,
    auth_file: &'static str,
}
impl Case {
    fn new(provider: &'static str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_owned();
        fs::create_dir(root.join("runtime")).unwrap();
        let auth_file = if provider == "codex" {
            "auth.json"
        } else {
            ".credentials.json"
        };
        let case = Self {
            _tmp: tmp,
            root,
            provider,
            auth_file,
        };
        for label in ["outgoing", "incoming"] {
            case.default_login(label);
            case.ok(&["add", provider, label]);
        }
        case.default_login("outgoing");
        case
    }
    fn default(&self) -> std::path::PathBuf {
        self.root
            .join("home")
            .join(format!(".{}", self.provider))
            .join(self.auth_file)
    }
    fn default_login(&self, account: &str) {
        write(
            &self.default(),
            &login(self.provider, account, &format!("{account}-old")),
        );
        if self.provider == "claude" {
            write(
                &self.root.join("home/.claude.json"),
                &json!({"oauthAccount":{"accountUuid":account}}),
            );
        }
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_aswap"));
        command
            .args(args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", self.root.join("home"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_RUNTIME_DIR", self.root.join("runtime"));
        command
    }
    fn ok(&self, args: &[&str]) {
        let out = self.command(args).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    fn saved(&self, label: &str) -> std::path::PathBuf {
        self.root
            .join("data/aswap/profiles")
            .join(self.provider)
            .join(label)
            .join(self.auth_file)
    }
}

#[test]
fn the_outgoing_login_is_never_saved_over_the_profiles() {
    for provider in ["codex", "claude"] {
        // (a) The revoked login with different formatting (trailing
        // whitespace) is still the revoked login: never saved.
        let case = Case::new(provider);
        let old = fs::read(case.default()).unwrap();
        // The profile's login was replaced since (a provider rotation).
        write(
            &case.saved("outgoing"),
            &login(provider, "outgoing", "outgoing-rotated"),
        );
        let installed = fs::read(case.saved("outgoing")).unwrap();
        let mut spaced = old.clone();
        spaced.extend_from_slice(b"\n\n  ");
        fs::write(case.default(), &spaced).unwrap();
        case.ok(&["switch", provider, "incoming", "--activate-live"]);
        assert_eq!(
            fs::read(case.saved("outgoing")).unwrap(),
            installed,
            "{provider}: (a)"
        );

        // (c) A different live login (an older store, a sign-in elsewhere):
        // nothing proves it newer, so it is not saved, even with an old
        // cached 401 on the profile (unbound to its current login).
        let case = Case::new(provider);
        let saved = case.saved("outgoing");
        let before = fs::read(&saved).unwrap();
        write(
            &saved.with_file_name("usage-cache.json"),
            &json!({"error": "http-401", "fetched_at": 1, "last_attempt": 1, "usage": {"windows": []}}),
        );
        write(
            &case.default(),
            &login(provider, "outgoing", "outgoing-elsewhere"),
        );
        case.ok(&["switch", provider, "incoming", "--activate-live"]);
        assert_eq!(fs::read(&saved).unwrap(), before, "{provider}: (c)");
    }
}
