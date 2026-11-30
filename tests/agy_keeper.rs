//! The agy weekly-window keeper end to end: a real store, synthetic logins
//! and a fake agy that reports an unstarted weekly window until it is sent
//! a prompt. No network.
use aswap::{
    agy_keeper::{self, Outcome, Run},
    provider::{self, Provider},
    store::{self, KeepWeekly, Store},
};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

fn login(email: &str) -> Value {
    login_until(email, "2098-01-01T00:00:00Z")
}
fn login_until(email: &str, expiry: &str) -> Value {
    json!({"token":{"access_token":format!("synthetic-a-{email}"),"token_type":"Bearer",
        "refresh_token":format!("synthetic-r-{email}"),"expiry":expiry},
        "auth_method":"consumer","id_token_email":email})
}

/// `/usage` reports `gemini-weekly` with an epoch reset until a prompt was
/// sent for that address (or `started-<address>` exists), then a future one.
/// A prompt checks its isolation and is logged.
const FAKE_AGY: &str = r##"import json, os, pathlib, sys
args=sys.argv[1:]
root=pathlib.Path(next(a.split('=',1)[1] for a in args if a.startswith('--gemini_dir=')))
args=[a for a in args if not a.startswith('--gemini_dir=')]
assert not os.environ.keys() & {'DBUS_SESSION_BUS_ADDRESS', 'GEMINI_API_KEY', 'GOOGLE_API_KEY', 'AGY_ADC_AUTH'}
# agy's environment is cleared: the control directory sits beside it.
control=pathlib.Path(__file__).parent/'control'
if args==['--version']:
    print('1.5.13'); sys.exit(0)
token=root/'antigravity-cli'/'antigravity-oauth-token'
if args and args[-1]=='models':
    # aswap's renewal: agy renews the login in place from its refresh token.
    login=json.loads(token.read_text())
    assert login['token']['refresh_token']
    login['token']['access_token']='synthetic-renewed'
    login['token']['expiry']='2098-06-01T00:00:00Z'
    token.write_text(json.dumps(login))
    with (control/'renewals').open('a') as f: f.write(login['id_token_email']+'\n')
    sys.exit(0)
auth=json.loads((root/'antigravity-cli'/'antigravity-oauth-token').read_text())
assert 'refresh_token' not in auth['token']
who=auth['id_token_email']
started=control/('started-'+who)
if args==['-p','/usage','--output-format','json']:
    with (control/'reads').open('a') as f: f.write(who+'\n')
    reset='2099-01-01T00:00:00Z' if started.exists() else '1970-01-01T00:00:00Z'
    buckets=[{'id':'gemini-weekly','window':'weekly','remaining_fraction':1,'reset_time':reset},
             {'id':'3p-weekly','window':'weekly','remaining_fraction':1,'reset_time':'1970-01-01T00:00:00Z'}]
    print(json.dumps({'status':'SUCCESS','conversation_id':'','num_turns':0,
                      'command':{'name':'usage','data':{'groups':[{'buckets':buckets}]}}}))
    sys.exit(0)
assert json.loads((root/'antigravity-cli'/'settings.json').read_text())=={'useG1Credits':False}
assert os.environ['AGY_CLI_DISABLE_AUTO_UPDATE']=='true'
with (control/'prompts').open('a') as f: f.write(json.dumps({'account':who,'args':args})+'\n')
started.write_text('')
print(json.dumps({'status':'SUCCESS','response':'Hi!'}))
"##;

fn lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn keeper_child() {
    if std::env::var("ASWAP_KEEPER_CHILD").is_err() {
        return;
    }
    let control = std::path::PathBuf::from(std::env::var_os("ASWAP_TEST_CONTROL").unwrap());
    let store = Store::from_env().unwrap();
    let home = provider::home().unwrap();
    let token = home.join(".gemini/antigravity-cli/antigravity-oauth-token");
    for (label, email) in [
        ("one", "one@example.com"),
        ("one-alias", "one@example.com"),
        ("two", "two@example.com"),
    ] {
        store::json_write(&token, &login(email)).unwrap();
        provider::add(&store, Provider::Agy, label).unwrap();
    }
    // three's access token aged out long ago: renewed first, then read.
    store::json_write(
        &token,
        &login_until("three@example.com", "2020-01-01T00:00:00Z"),
    )
    .unwrap();
    provider::add(&store, Provider::Agy, "three").unwrap();
    // two's and three's windows already run: read but never prompted.
    fs::write(control.join("started-two@example.com"), "").unwrap();
    fs::write(control.join("started-three@example.com"), "").unwrap();

    // Off: nothing is read.
    assert_eq!(agy_keeper::tick(&store).unwrap(), Run::Off);
    let set = |mode: KeepWeekly, host: Option<String>| {
        let _lock = store.lock().unwrap();
        let mut state = store.load().unwrap();
        let auto = state.auto.entry(Provider::Agy).or_default();
        auto.keep_weekly = mode;
        auto.keep_weekly_host = host;
        auto.keep_weekly_machine_id = Some(agy_keeper::machine_id());
        store.save(&state).unwrap();
    };
    // On, but another host is designated: nothing is read.
    set(KeepWeekly::On, Some("not-this-host".into()));
    assert!(matches!(
        agy_keeper::tick(&store).unwrap(),
        Run::NotDesignated { .. }
    ));
    assert!(lines(&control.join("reads")).is_empty());

    set(KeepWeekly::On, Some(agy_keeper::hostname()));
    let Run::Checked { results, .. } = agy_keeper::tick(&store).unwrap() else {
        panic!("not checked")
    };
    let outcome = |label: &str| results.iter().find(|r| r.label == label).unwrap().clone();
    assert_eq!(outcome("one").outcome, Some(Outcome::Sent));
    assert_eq!(
        outcome("one-alias").skipped.as_deref(),
        Some("alias of one")
    );
    assert_eq!(outcome("two").outcome, Some(Outcome::WindowActive));
    // Renewed (prompt-free), then read like any live login.
    assert_eq!(outcome("three").outcome, Some(Outcome::WindowActive));
    assert_eq!(lines(&control.join("renewals")), ["three@example.com"]);
    let prompts = lines(&control.join("prompts"));
    assert_eq!(prompts.len(), 1);
    let prompt: Value = serde_json::from_str(&prompts[0]).unwrap();
    assert_eq!(prompt["account"], "one@example.com");
    assert_eq!(
        prompt["args"],
        json!([
            "--settings",
            "{\"useG1Credits\":false}",
            "--model=gemini-3.8-flash-low",
            "--output-format=json",
            "--print-timeout=60s",
            "-p",
            "hi"
        ])
    );
    // Read before and after the prompt; two once.
    let mut reads = lines(&control.join("reads"));
    reads.sort();
    assert_eq!(
        reads,
        [
            "one@example.com",
            "one@example.com",
            "three@example.com",
            "two@example.com"
        ]
    );

    // The result is recorded, with the new weekly reset.
    let summary = {
        let state = {
            let _lock = store.lock().unwrap();
            store.load().unwrap()
        };
        agy_keeper::summary(
            &store,
            &state.auto[&Provider::Agy],
            &state.accounts,
            aswap::now(),
        )
    };
    let one = summary["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["label"] == "one")
        .unwrap();
    assert_eq!(one["last"]["outcome"], "sent");
    assert_eq!(one["last"]["model"], agy_keeper::MODEL);
    assert_eq!(one["last"]["exit_status"], 0);
    assert_eq!(one["last"]["resets_after"], 4_070_908_800_u64);
    assert!(one["last"]["resets_before"].is_null());
    assert!(one["next_check_at"].as_u64().unwrap() > aswap::now());

    // A second run the same day reads and sends nothing.
    agy_keeper::tick(&store).unwrap();
    assert_eq!(lines(&control.join("prompts")).len(), 1);
    assert_eq!(lines(&control.join("reads")).len(), 4);
    assert_eq!(lines(&control.join("renewals")).len(), 1);

    // The profile's own login is untouched.
    let profile = store.profile(Provider::Agy, "one").unwrap();
    assert_eq!(
        store::json_read::<Value>(&profile.join(aswap::agy::AUTH_FILE)).unwrap(),
        login("one@example.com")
    );
}

#[test]
fn the_keeper_prompts_only_an_idle_account_once_per_day() {
    let t = tempfile::tempdir().unwrap();
    let control = t.path().join("control");
    fs::create_dir(&control).unwrap();
    let python = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|p| p.join("python3"))
        .find(|p| p.is_file())
        .unwrap();
    let agy = t.path().join("agy");
    fs::write(&agy, format!("#!{}\n{FAKE_AGY}", python.display())).unwrap();
    fs::set_permissions(&agy, fs::Permissions::from_mode(0o700)).unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "keeper_child", "--nocapture"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", t.path().join("home"))
        .env("XDG_DATA_HOME", t.path().join("data"))
        .env("XDG_CONFIG_HOME", t.path().join("config"))
        .env("GEMINI_API_KEY", "synthetic-alternate")
        .env("ASWAP_AGY_BIN", &agy)
        .env("ASWAP_KEEPER_CHILD", "1")
        .env("ASWAP_MACHINE_ID", "0123456789abcdef0123456789abcdef")
        .env("ASWAP_TEST_CONTROL", &control)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
}
