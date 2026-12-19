//! A supervised Codex session on an exhausted account shows Codex 0.167's
//! limit notice (wrapped over two rows, as in a server pane) and resumes,
//! within the global switch gate, the SAME session on the account with room:
//! same UUID, cwd and options, after the limited process ended (lease
//! fencing), and with the session's EFFECTIVE model. Precedence: the model
//! the session last ran (its rollout's newest turn_context, which follows an
//! in-session /model), then the launch's --model, then the model resolved
//! from config at launch; the target account's own config never decides.
use aswap::{
    provider::Provider,
    store::{self, Account, Store},
    usage::{Cached, Usage, Window},
};
use std::{fs, os::unix::fs::PermissionsExt, process::Command, time::Instant};

const ID: &str = "00000000-0000-4000-8000-000000000001";

/// Codex for both accounts. The app-server: account A's config says model
/// synthetic-x, B's synthetic-y; both models exist; A reads 100%, B 58%.
/// A's session records its turn model (ROLLOUT_MODEL, if set) in its
/// rollout, prints the notice wrapped at 80 columns and waits, as Codex does.
/// B's session records its arguments, cwd and whether A was still alive.
const FAKE: &str = r#"
import datetime, json, os, pathlib, sys, time
p = pathlib.Path(os.environ['CODEX_HOME'])
args = sys.argv[1:]
while args[:1] == ['-c'] and 'cli_auth_credentials_store' in args[1]: args = args[2:]
auth = (p/'auth.json').read_text()
a = 'synthetic-a' in auth
if 'app-server' in args:
    for line in sys.stdin:
        req = json.loads(line)
        m = req.get('method')
        if m == 'initialize': r = {}
        elif m == 'config/read': r = {'config': {'model': 'synthetic-x' if a else 'synthetic-y'}}
        elif m == 'model/list':
            r = {'data': [{'id': n, 'model': n} for n in ('synthetic-x', 'synthetic-y', 'synthetic-z')]}
        elif m == 'account/rateLimits/read':
            time.sleep(float(os.environ.get('READ_DELAY', '0')))
            r = {'rateLimits': {'secondary': {'usedPercent': 100 if a else 58, 'windowDurationMins': 10080, 'resetsAt': int(time.time()) + 86400}}}
        else: continue
        print(json.dumps({'id': req['id'], 'result': r}), flush=True)
    sys.exit(0)
out = pathlib.Path(os.environ['FAILOVER_OUT'])
sid = args[1]
out = out/sid
out.mkdir(exist_ok=True)
rollout = p/'sessions'/'2026'/'01'/'01'/('rollout-synthetic-' + sid + '.jsonl')
rollout.parent.mkdir(parents=True, exist_ok=True)
with rollout.open('a') as held:
    if a:
        (out/'a-pid').write_text(str(os.getpid()))
        model = os.environ.get('ROLLOUT_MODEL')
        if model == 'garbage':
            held.write('{not json\n\x00\x01 turn_context model\n')
            held.flush()
        elif model:
            held.write(json.dumps({'type': 'turn_context', 'payload': {'model': model, 'cwd': os.getcwd()}}) + '\n')
            held.flush()
        time.sleep(1)
        sys.stdout.write('■ You’ve hit your usage limit. Visit https://chatgpt.com/settings/usage to\r\npurchase more credits or try again at Nov 29th, 2026 7:43 PM.\r\n')
        sys.stdout.flush()
        (out/'notice-at').write_text(str(time.time()))
        time.sleep(60)
        sys.exit(1)
    alive = True
    try: os.kill(int((out/'a-pid').read_text()), 0)
    except OSError: alive = False
    (out/'b').write_text(json.dumps({'args': args, 'cwd': os.getcwd(), 'a_alive': alive, 'at': time.time()}))
sys.exit(0)
"#;

struct Case {
    _t: tempfile::TempDir,
    root: std::path::PathBuf,
}

fn case() -> Case {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().to_owned();
    let store = Store::open(root.join("data/aswap")).unwrap();
    let python = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|p| p.join("python3"))
        .find(|p| p.is_file())
        .unwrap();
    fs::write(
        root.join("codex"),
        format!("#!{}\n{}", python.display(), FAKE.replace("ID", ID)),
    )
    .unwrap();
    fs::set_permissions(root.join("codex"), fs::Permissions::from_mode(0o700)).unwrap();
    for dir in ["home/.codex/sessions", "out", "project"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    let now = aswap::now();
    let mut state = store.load().unwrap();
    for (label, token, used) in [
        ("acct-a", "synthetic-a", 50.0),
        ("acct-b", "synthetic-b", 58.0),
    ] {
        let p = store.profile(Provider::Codex, label).unwrap();
        store::json_write(
            &p.join("auth.json"),
            &serde_json::json!({"tokens":{"access_token":token}}),
        )
        .unwrap();
        store::json_write(
            &p.join("usage-cache.json"),
            &Cached {
                usage: Usage {
                    windows: vec![Window {
                        name: "weekly".into(),
                        used_percent: used,
                        resets_at: Some(now + 86_400),
                        duration_minutes: Some(10080),
                        codex_slot: Some(1),
                    }],
                    ..Default::default()
                },
                fetched_at: now,
                next_poll_at: now + 3600,
                ..Default::default()
            },
        )
        .unwrap();
        state.accounts.push(Account {
            provider: Provider::Codex,
            label: label.into(),
        });
    }
    state.active.insert(Provider::Codex, "acct-a".into());
    store.save(&state).unwrap();
    Case { _t: t, root }
}

impl Case {
    fn run(&self, rollout_model: Option<&str>) -> (std::process::Output, serde_json::Value, f64) {
        self.run_with(&[], rollout_model)
    }
    fn run_with(
        &self,
        extra: &[&str],
        rollout_model: Option<&str>,
    ) -> (std::process::Output, serde_json::Value, f64) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_aswap"));
        cmd.args([
            "run",
            "codex",
            "--auto",
            "--",
            "resume",
            ID,
            "-c",
            "service_tier=\"ultrafast\"",
        ])
        .args(extra)
        .current_dir(self.root.join("project"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", self.root.join("home"))
        .env("XDG_DATA_HOME", self.root.join("data"))
        .env("CODEX_HOME", self.root.join("home/.codex"))
        .env("ASWAP_CODEX_BIN", self.root.join("codex"))
        .env("FAILOVER_OUT", self.root.join("out"));
        if let Some(model) = rollout_model {
            cmd.env("ROLLOUT_MODEL", model);
        }
        let begun = Instant::now();
        let out = cmd.output().unwrap();
        assert!(
            begun.elapsed().as_secs() < 50,
            "the supervisor never switched"
        );
        let trace = String::from_utf8_lossy(&out.stderr).into_owned();
        let b: serde_json::Value = serde_json::from_slice(
            &fs::read(self.root.join("out").join(ID).join("b"))
                .unwrap_or_else(|_| panic!("never resumed on acct-b: {trace}")),
        )
        .unwrap();
        let notice: f64 = fs::read_to_string(self.root.join("out").join(ID).join("notice-at"))
            .unwrap()
            .parse()
            .unwrap();
        let delay = b["at"].as_f64().unwrap() - notice;
        (out, b, delay)
    }
}

fn expect_resumed(b: &serde_json::Value, root: &std::path::Path, model: &str) {
    let args: Vec<String> = serde_json::from_value(b["args"].clone()).unwrap();
    assert_eq!(&args[..2], ["resume", ID], "{args:?}");
    let pairs = |flag: &str| {
        args.windows(2)
            .filter(|w| w[0] == flag)
            .map(|w| w[1].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(pairs("-c"), ["service_tier=\"ultrafast\""], "{args:?}");
    assert_eq!(pairs("--model"), [model], "{args:?}");
    assert_eq!(
        fs::canonicalize(b["cwd"].as_str().unwrap()).unwrap(),
        fs::canonicalize(root.join("project")).unwrap()
    );
    assert_eq!(
        b["a_alive"], false,
        "the limited session still ran (lease fencing)"
    );
}

/// The stuck-server regression: the account is exhausted, another has room,
/// and the supervisor switches the same session there within the gate.
#[test]
fn a_wrapped_codex_limit_notice_resumes_the_session_on_the_account_with_room() {
    let case = case();
    let (out, b, delay) = case.run(None);
    // No --model on the original: the model the session launched with (the
    // limited account's config, synthetic-x), not acct-b's synthetic-y.
    expect_resumed(&b, &case.root, "synthetic-x");
    assert!(delay < 10.0, "switched {delay:.1} s after the notice");
    assert_eq!(out.status.code(), Some(0));
}

/// The session's own effective model (its rollout's newest turn_context)
/// wins over both accounts' configs when no --model was given.
#[test]
fn the_resume_keeps_the_sessions_effective_model() {
    let case = case();
    let (_, b, delay) = case.run(Some("synthetic-z"));
    expect_resumed(&b, &case.root, "synthetic-z");
    assert!(delay < 10.0, "switched {delay:.1} s after the notice");
}

/// Launched with --model X, then switched in-session (/model) to Y: Y.
#[test]
fn an_in_session_model_change_wins_over_the_launch_model() {
    let case = case();
    let (_, b, delay) = case.run_with(&["--model", "synthetic-x"], Some("synthetic-z"));
    expect_resumed(&b, &case.root, "synthetic-z");
    assert!(delay < 10.0, "switched {delay:.1} s after the notice");
}

/// The other order: launched with --model Z, last ran X: X.
#[test]
fn the_last_model_the_session_ran_wins_in_either_order() {
    let case = case();
    let (_, b, _) = case.run_with(&["--model", "synthetic-z"], Some("synthetic-x"));
    expect_resumed(&b, &case.root, "synthetic-x");
}

/// An unreadable rollout falls back to the launch model, never the target
/// account's config.
#[test]
fn an_unreadable_rollout_keeps_the_launch_model() {
    let first = case();
    let (_, b, _) = first.run(Some("garbage"));
    expect_resumed(&b, &first.root, "synthetic-x");
    let second = case();
    let (_, b, _) = second.run_with(&["--model", "synthetic-z"], Some("garbage"));
    expect_resumed(&b, &second.root, "synthetic-z");
}
