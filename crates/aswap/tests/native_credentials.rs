use aswap::{now, store};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use std::{
    fs::{self, File, FileTimes},
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{Duration, SystemTime},
};

struct Fixture {
    root: tempfile::TempDir,
    provider: &'static str,
    auth_file: &'static str,
}

impl Fixture {
    fn new(provider: &'static str) -> Self {
        let fixture = Self {
            root: tempfile::tempdir().unwrap(),
            provider,
            auth_file: if provider == "claude" {
                ".credentials.json"
            } else {
                "auth.json"
            },
        };
        fs::create_dir(fixture.root.path().join("runtime")).unwrap();
        fixture
    }

    fn store(&self) -> PathBuf {
        self.root.path().join("data/aswap")
    }

    fn live(&self) -> PathBuf {
        self.root.path().join(self.provider).join(self.auth_file)
    }

    fn profile(&self, label: &str) -> PathBuf {
        self.store()
            .join("profiles")
            .join(self.provider)
            .join(label)
            .join(self.auth_file)
    }

    fn command_for(&self, binary: impl AsRef<Path>) -> Command {
        let root = self.root.path();
        let mut command = Command::new(binary.as_ref());
        command
            .env_clear()
            .env("HOME", root)
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_RUNTIME_DIR", root.join("runtime"))
            .env("CLAUDE_CONFIG_DIR", root.join("claude"))
            .env("CODEX_HOME", root.join("codex"));
        command
    }

    fn command(&self, verb: &str, label: &str, extra: &[&str]) -> Output {
        self.command_for(env!("CARGO_BIN_EXE_aswap"))
            .args([verb, self.provider, label])
            .args(extra)
            .output()
            .unwrap()
    }

    fn legacy_compatible(&self, binary: impl AsRef<Path>) -> Command {
        let mut command = self.command_for(binary);
        command.env("ASWAP_AGY_HOME", self.root.path().join("agy-private"));
        command
    }

    fn run(&self, verb: &str, label: &str, extra: &[&str]) {
        let output = self.command(verb, label, extra);
        assert!(
            output.status.success(),
            "{verb} {label}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn switch(&self, label: &str) {
        self.run("switch", label, &["--activate-live"]);
    }

    fn login(&self, account: &str, generation: &str, issued: Option<u64>) -> Value {
        let token = format!("synthetic-{account}-{generation}");
        if self.provider == "claude" {
            json!({"claudeAiOauth":{
                "accessToken":token,"refreshToken":token,"expiresAt":(now() + 3600) * 1000
            }})
        } else {
            let mut claims = json!({
                "https://api.openai.com/auth":{
                    "chatgpt_account_id":account, "chatgpt_account_user_id":format!("member-{account}")
                },
                "generation":generation, "exp":now() + 3600
            });
            if let Some(issued) = issued {
                claims["iat"] = json!(issued);
            }
            let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap());
            json!({"tokens":{
                "account_id":account,"access_token":format!("e30.{payload}.synthetic"),
                "refresh_token":token
            }})
        }
    }

    fn add(&self, label: &str, account: &str, auth: &Value) {
        store::json_write(&self.live(), auth).unwrap();
        if self.provider == "claude" {
            store::json_write(
                &self.live().with_file_name(".claude.json"),
                &json!({"oauthAccount":{"accountUuid":account}}),
            )
            .unwrap();
        }
        self.run("add", label, &[]);
    }

    fn activation(&self) -> PathBuf {
        fs::read_dir(self.store().join("live-activations"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path()
    }

    fn backdate_activation(&self, at: u64) {
        let path = self.activation();
        let mut record = read_login(&path);
        record["activated_at"] = json!(at);
        store::json_write(&path, &record).unwrap();
    }

    fn backup_of(&self, auth: &Value) -> PathBuf {
        fs::read_dir(self.store().join("live-backups").join(self.provider))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| read_login(&path.join(self.auth_file)) == *auth)
            .expect("outgoing login must survive in a backup")
    }
}

fn read_login(path: &Path) -> Value {
    store::json_read(path).unwrap()
}

#[test]
fn recorded_codex_rotation_is_adopted_with_equal_mtimes_but_a_rollback_is_backed_up() {
    let f = Fixture::new("codex");
    let at = now();
    let old = f.login("one", "old", Some(at - 20));
    let mut rotation = f.login("one", "rotation", Some(at - 5));
    // An access token can rotate while the refresh token stays the same.
    rotation["tokens"]["refresh_token"] = old["tokens"]["refresh_token"].clone();
    f.add("one", "one", &old);
    f.add("alias", "one", &old);
    f.switch("one");
    f.backdate_activation(at - 10);
    store::json_write(&f.live(), &rotation).unwrap();
    for path in [f.live(), f.profile("one")] {
        File::open(path)
            .unwrap()
            .set_times(
                FileTimes::new().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(at)),
            )
            .unwrap();
    }

    f.switch("one");
    for path in [f.live(), f.profile("one"), f.profile("alias")] {
        assert_eq!(read_login(&path), rotation);
    }

    fs::write(f.live(), serde_json::to_string(&old).unwrap()).unwrap();
    f.switch("alias");
    assert_eq!(read_login(&f.profile("one")), rotation);
    assert_eq!(read_login(&f.live()), rotation);
    f.backup_of(&old);
}

#[test]
fn unverifiable_live_rotations_are_backed_up_and_can_be_explicitly_restored() {
    for provider in ["claude", "codex"] {
        let f = Fixture::new(provider);
        let old = f.login("one", "old", None);
        let mut changed = f.login("one", "changed", None);
        if provider == "claude" {
            // Longer remaining lifetime isn't proof of later issuance.
            changed["claudeAiOauth"]["expiresAt"] = json!((now() + 7200) * 1000);
        } else {
            changed["tokens"]["refresh_token"] = old["tokens"]["refresh_token"].clone();
        }
        f.add("one", "one", &old);
        f.switch("one");
        store::json_write(&f.live(), &changed).unwrap();
        f.switch("one");
        assert_eq!(read_login(&f.profile("one")), old);
        assert_eq!(read_login(&f.live()), old);
        let backup = f.backup_of(&changed);
        f.run("restore", "one", &["--from", backup.to_str().unwrap()]);
        assert_eq!(read_login(&f.profile("one")), changed);
    }
}

#[test]
fn legacy_activation_record_is_readable_without_authorizing_adoption() {
    let f = Fixture::new("codex");
    let at = now();
    let old = f.login("one", "old", Some(at - 20));
    let changed = f.login("one", "changed", Some(at - 5));
    f.add("one", "one", &old);
    f.switch("one");
    let path = f.activation();
    let mut record = read_login(&path);
    record.as_object_mut().unwrap().remove("pair");
    record.as_object_mut().unwrap().remove("activated_at");
    store::json_write(&path, &record).unwrap();
    store::json_write(&f.live(), &changed).unwrap();
    f.switch("one");
    assert_eq!(read_login(&f.live()), old);
    f.backup_of(&changed);
}

#[test]
fn legacy_compatibility_blocks_credential_writes() {
    let f = Fixture::new("claude");
    let old = f.login("one", "old", None);
    f.add("one", "one", &old);
    let legacy = |args: &[&str]| {
        f.legacy_compatible(env!("CARGO_BIN_EXE_aswap"))
            .args(args)
            .output()
            .unwrap()
    };

    assert!(legacy(&["switch", "claude", "one"]).status.success());
    for args in [
        vec!["switch", "claude", "one", "--activate-live"],
        vec!["restore", "claude", "one", "--from", "/synthetic-absent"],
    ] {
        let output = legacy(&args);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("legacy compatibility disables"));
    }
    assert_eq!(read_login(&f.live()), old);
    assert_eq!(read_login(&f.profile("one")), old);

    assert!(legacy(&["list", "claude"]).status.success());
}
