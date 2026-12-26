//! agy (Antigravity CLI) accounts: capture, an isolated launch, failover on
//! a quota notice with resume by conversation, native quota observations,
//! and login write-back.
//! Synthetic logins and a fake agy only; no network.
use aswap::{
    provider::{self, Provider},
    store::{self, Store},
};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

const ID: &str = "00000000-0000-4000-8000-0000000000d1";

fn login(email: &str, expiry: &str) -> Value {
    json!({"token":{"access_token":format!("synthetic-a-{email}"),"token_type":"Bearer",
        "refresh_token":format!("synthetic-r-{email}"),"expiry":expiry,"expires_in":3599},
        "auth_method":"consumer","id_token_email":email})
}

fn token_path(home: &Path) -> std::path::PathBuf {
    home.join(".gemini/antigravity-cli/antigravity-oauth-token")
}

/// A fake agy: checks its isolation, holds presence/<id>.lock as agy does,
/// and logs each launch. `ASWAP_TEST_MODE`:
/// - partial/all/offline/stale: account one prints a quota notice and waits
///   (its quota read shows one or all buckets out, or fails; under stale,
///   account two's access token has aged out, so its quota is unknown);
/// - individual: account one shows Antigravity 1.5.14's notice after the
///   early window and waits; account two redraws it on resume, then exits;
/// - redraw: account one prints the notice, then keeps working;
/// - redraw-input: the same, after the outer terminal sent query replies
///   and focus events;
/// - refresh: account one writes a refreshed login (later expiry), exits;
/// - print-quota: a one-shot (-p) call with piped stdin: account one reads
///   the prompt, writes agy's 429 to stderr and fails; account two answers;
/// - print-partial: account one answers part, then fails on its limit.
///   Both record what they read and whether a stream was a terminal;
/// - print-open: a one-shot call whose stdin stays open and silent (ssh
///   without -t, a parent's unused pipe); agy answers without reading it;
/// - print-hang: the same, but agy (with a child of its own) hangs until
///   it is stopped, recording a TERM it receives;
/// - print-chatty: agy answers and exits, leaving a child that keeps
///   writing to its stdout for 30 s.
const FAKE_AGY: &str = r##"import json, os, pathlib, sys, time
args=sys.argv[1:]
root=pathlib.Path(next(a.split('=',1)[1] for a in args if a.startswith('--gemini_dir=')))
args=[a for a in args if not a.startswith('--gemini_dir=')]
assert not os.environ.keys() & {
    'DBUS_SESSION_BUS_ADDRESS', 'GEMINI_CLI_HOME', 'GEMINI_API_KEY', 'GOOGLE_API_KEY',
    'GOOGLE_GEMINI_BASE_URL', 'GOOGLE_APPLICATION_CREDENTIALS', 'GOOGLE_GENAI_USE_VERTEXAI',
    'GOOGLE_CLOUD_PROJECT', 'GOOGLE_CLOUD_QUOTA_PROJECT', 'GOOGLE_CLOUD_LOCATION', 'AGY_ADC_AUTH',
    'AGY_LLM_GATEWAY_URL', 'AGY_LLM_GATEWAY_API_KEY', 'AGY_LLM_GATEWAY_HEADERS',
    'AGY_LLM_GATEWAY_MODELS', 'AGY_LLM_GATEWAY_CA_CERT', 'AGY_LLM_GATEWAY_PROXY_URL',
}
control=pathlib.Path(__file__).parent.parent
if args==['--version']:
    print('1.5.13'); sys.exit(0)
if args[-1:]==['models']:
    # aswap renewing a stale login (agy's own refresh flow): the token
    # endpoint is unreachable here, as agy logs it.
    log=next(a.split('=',1)[1] for a in args if a.startswith('--log-file='))
    with (control/'renewals').open('a') as f: f.write(root.name+'\n')
    with open(log,'a') as f: f.write('W browser.go:258] token refresh failed: oauth2: "backend_error"\n')
    print('Error: Please sign in to view available models.'); sys.exit(1)
if args==['-p','/usage','--output-format','json']:
    mode=(control/'mode').read_text()
    reader=json.loads((root/'antigravity-cli'/'antigravity-oauth-token').read_text())['id_token_email'].split('@')[0]
    with (control/'usage-reads').open('a') as f: f.write(reader+'\n')
    if mode=='offline' and reader=='one': sys.exit(7)
    left=1 if reader=='two' else 0
    buckets=[{'id':'gemini-weekly','window':'weekly','remaining_fraction':left,
              'reset_time':'2099-01-01T00:00:00Z'}]
    if mode=='all':
        buckets.append({'id':'3p-5h','window':'5h','remaining_fraction':left,
                        'reset_time':'2099-01-01T00:00:00Z'})
    print(json.dumps({'status':'SUCCESS','conversation_id':'','num_turns':0,
                      'command':{'name':'usage','data':{'groups':[{'buckets':buckets}]}}}))
    sys.exit(0)
if '--settings' in args:
    override=pathlib.Path(args[args.index('--settings')+1])
    assert override.name.startswith('aswap-agy-settings-')
    assert json.loads(override.read_text())=={'useG1Credits':False,'modelProvider':''}
# agy and the tools it runs see the user's own home and config (gh here,
# and agy's plugin secrets, as plain agy does); only the login is the view's.
config=pathlib.Path(os.environ['XDG_CONFIG_HOME'])
assert config==control/'config', config
assert pathlib.Path(os.environ['HOME'])==control/'home'
assert (config/'gh'/'hosts.yml').read_text()=='synthetic: gh\n'
assert (config/'antigravity'/'plugin-secrets.json').exists()
assert (root/'antigravity-cli'/'jetski_state.pbtxt').is_file() and not (root/'antigravity-cli'/'jetski_state.pbtxt').is_symlink()
assert os.environ['AGY_CLI_DISABLE_AUTO_UPDATE']=='true'
app=root/'antigravity-cli'
token=app/'antigravity-oauth-token'
login=json.loads(token.read_text())
who=login['id_token_email'].split('@')[0]
mode=os.environ['ASWAP_TEST_MODE']
log=pathlib.Path(os.environ['ASWAP_TEST_LAUNCHES'])
with log.open('a') as f: f.write(json.dumps({'account':who,'args':args})+'\n')
if mode=='print-open':
    sys.stdout.write('synthetic answer\n'); sys.exit(0)
if mode=='print-tty':
    assert os.isatty(0) and not os.isatty(1)
    (control/'started').write_text('')
    line=sys.stdin.readline()
    (control/'typed').write_text(line)
    sys.stdout.write('synthetic answer\n'); sys.exit(0)
if mode in ('print-quota-open','print-late-eof','print-big') and who=='one':
    # A limit before any answer, without reading the input (print-big
    # drains it first: more than a re-run may keep).
    if mode=='print-big': sys.stdin.buffer.read()
    sys.stderr.write('Error: 429 RESOURCE_EXHAUSTED\n'); sys.stderr.flush()
    (control/'one-exited').write_text('')
    sys.exit(1)
if mode=='print-hang':
    import signal, subprocess
    def termed(*_):
        (control/'termed').write_text('')
        sys.exit(143)
    signal.signal(signal.SIGTERM, termed)
    # A child that ignores TERM: only the group KILL after the grace ends it.
    child=subprocess.Popen([sys.executable,'-c',
        'import signal,time\nsignal.signal(signal.SIGTERM,signal.SIG_IGN)\ntime.sleep(600)'])
    (control/'descendant').write_text(str(child.pid))
    (control/'started').write_text(str(os.getpid()))
    time.sleep(600); sys.exit(0)
if mode=='print-chatty':
    import subprocess
    subprocess.Popen([sys.executable,'-c',
        'import sys,time\nfor i in range(3000):\n print("synthetic chatter",flush=True); time.sleep(.01)'])
    sys.stdout.write('synthetic answer\n'); sys.stdout.flush(); sys.exit(0)
if mode.startswith('print-'):
    prompt=sys.stdin.read()
    with (control/'print-calls').open('a') as f:
        f.write(json.dumps({'account':who,'stdin':prompt,
                            'tty':[os.isatty(0),os.isatty(1),os.isatty(2)]})+'\n')
    if who=='one':
        if mode=='print-partial':
            sys.stdout.write('synthetic partial answer\n'); sys.stdout.flush()
        sys.stderr.write('Error: 429 RESOURCE_EXHAUSTED\n'); sys.stderr.flush()
        sys.exit(1)
    sys.stdout.write('synthetic answer\n'); sys.exit(0)
# Shared state is linked in, the login and settings are the view's own.
assert (app/'brain').is_symlink() and (app/'presence').is_symlink() and (root/'config').is_symlink()
assert not token.is_symlink()
notice='\u26a0 Individual quota reached. Please upgrade your subscription to increase your\r\nlimits. Resets in 1h23m45s.\r\nError ID: 0000aaaa-0000-4000-8000-00000000000a-18\r\n'
if '--conversation' in args:
    if mode=='individual' and who=='two':
        # The resumed conversation redraws the error that ended it.
        sys.stdout.write(notice); sys.stdout.flush()
        time.sleep(17)
    if mode=='idle-redraw':
        # Idle interactive resume: redraws a historical quota notice on startup
        # and waits >AGY_EARLY with zero user turns. Must not switch accounts.
        (app/'presence').mkdir(exist_ok=True)
        held=open(app/'presence'/(os.environ['ASWAP_TEST_ID']+'.lock'),'w')
        transcript=app/'brain'/os.environ['ASWAP_TEST_ID']/'.system_generated'/'logs'/'transcript.jsonl'
        transcript.parent.mkdir(parents=True,exist_ok=True)
        transcript.write_text('{"type":"USER_INPUT","created_at":"2020-01-01T00:00:00Z"}\n')
        sys.stdout.write(notice); sys.stdout.flush()
        time.sleep(17)
        sys.exit(0)
    if mode=='pty-resume-prompt' and who=='two':
        # Wait 0.4s before locking presence/<ID>.lock (simulating async
        # GetConversationDetail); assert nothing arrives before the lock, then
        # read the injected bracketed-paste prompt + CR after the lock.
        import select, termios
        attrs=termios.tcgetattr(0); attrs[3]&=~(termios.ECHO|termios.ICANON)
        termios.tcsetattr(0, termios.TCSANOW, attrs)
        time.sleep(0.4)
        early_ready, _, _ = select.select([0], [], [], 0)
        assert not early_ready, 'prompt arrived before presence lock'
        (app/'presence').mkdir(exist_ok=True)
        held=open(app/'presence'/(os.environ['ASWAP_TEST_ID']+'.lock'),'w')
        buf=b''
        deadline=time.time()+10
        while time.time()<deadline and b'\r' not in buf and b'\n' not in buf:
            r, _, _ = select.select([0], [], [], 0.2)
            if r:
                buf+=os.read(0, 4096)
        (control/'injected-prompt').write_bytes(buf)
        sys.exit(0)
    sys.exit(0)
(app/'presence').mkdir(exist_ok=True)
held=open(app/'presence'/(os.environ['ASWAP_TEST_ID']+'.lock'),'w')
if mode=='presence-change':
    # Simulate /clear or /resume: close old presence lock and open a new UUID lock.
    time.sleep(1.5)
    held.close()
    new_id='22222222-2222-4222-8222-222222222222'
    held=open(app/'presence'/(new_id+'.lock'),'w')
    time.sleep(2.5)
    sys.exit(0)
transcript=app/'brain'/os.environ['ASWAP_TEST_ID']/'.system_generated'/'logs'/'transcript.jsonl'
transcript.parent.mkdir(parents=True,exist_ok=True)
transcript.write_text('{"type":"user"}\n')
if who!='one': sys.exit(0)
if mode=='refresh':
    login['token']['expiry']='2099-01-01T00:00:00Z'
    login['token']['access_token']='synthetic-a-refreshed'
    with token.open('w') as f: f.write(json.dumps(login))
    time.sleep(2.5)
    sys.exit(0)
if mode.startswith('launch'): sys.exit(0)
if mode=='redraw-input':
    # Starting up while the outer terminal answers queries (see the test),
    # then the resumed conversation redraws the 1.5 notice that ended it,
    # then agy works on.
    # agy's TUI runs its terminal without echo, as a TUI does.
    import termios
    attrs=termios.tcgetattr(0); attrs[3]&=~(termios.ECHO|termios.ICANON)
    termios.tcsetattr(0, termios.TCSANOW, attrs)
    (control/'started').write_text('')
    time.sleep(3)
    sys.stdout.write(notice); sys.stdout.flush()
    for _ in range(3):
        time.sleep(1)
        step={'type':'PLANNER_RESPONSE','status':'DONE','source':'MODEL',
              'created_at':__import__('datetime').datetime.now(__import__('datetime').timezone.utc).isoformat()}
        with transcript.open('a') as f: f.write(json.dumps(step)+'\n')
    sys.exit(0)
if mode=='individual':
    time.sleep(16)
    sys.stdout.write(notice); sys.stdout.flush()
    time.sleep(40); sys.exit(9)
if mode=='third-party':
    tp='\u26a0 Third-party quota reached. Please switch to Gemini models or upgrade your subscription to increase your limits.\r\nError ID: 0000dddd-0000-4000-8000-00000000000d-19\r\n'
    time.sleep(16)
    sys.stdout.write(tp); sys.stdout.flush()
    time.sleep(40); sys.exit(9)
print('Quota exhausted', flush=True)
if mode in ('partial', 'all', 'offline', 'stale', 'pty-resume-prompt'):
    # agy stays up at its prompt; aswap stops it to resume elsewhere.
    time.sleep(30); sys.exit(9)
for _ in range(3):
    time.sleep(1)
    step={'type':'PLANNER_RESPONSE','status':'DONE','source':'MODEL',
          'created_at':__import__('datetime').datetime.now(__import__('datetime').timezone.utc).isoformat()}
    with transcript.open('a') as f: f.write(json.dumps(step)+'\n')
sys.exit(0)
"##;

fn child(name: &str, mode: &str) -> (Vec<Value>, std::path::PathBuf, tempfile::TempDir, String) {
    child_with(name, mode, "[]")
}
fn child_with(
    name: &str,
    mode: &str,
    args: &str,
) -> (Vec<Value>, std::path::PathBuf, tempfile::TempDir, String) {
    let t = tempfile::tempdir().unwrap();
    fs::write(t.path().join("mode"), mode).unwrap();
    let bin = t.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let python = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|p| p.join("python3"))
        .find(|p| p.is_file())
        .unwrap();
    let agy = bin.join("agy");
    fs::write(&agy, format!("#!{}\n{FAKE_AGY}", python.display())).unwrap();
    fs::set_permissions(&agy, fs::Permissions::from_mode(0o700)).unwrap();
    let hc_log = t.path().join("hc-labels.jsonl");
    let path_env = if mode == "presence-change" {
        let hc = bin.join("hc");
        fs::write(
            &hc,
            format!(
                r#"#!{}
import json, os, pathlib, sys
log = pathlib.Path(os.environ['ASWAP_TEST_HC_LOG'])
if sys.argv[1:4] == ['get', 't9999', '--json']:
    print(json.dumps({{
        'address': 't9999',
        'pid': os.getppid(),
        'foreground': {{'pid': os.getppid()}},
        'labels': {{
            'agent.kind': 'agy',
            'agent.session': '{}',
            'agent.resume': 'aswap run agy --auto -- --conversation {}',
        }},
    }}))
elif sys.argv[1:3] == ['label', 't9999']:
    with log.open('a') as f:
        f.write(json.dumps(sys.argv[3:]) + '\n')
"#,
                python.display(),
                ID,
                ID,
            ),
        )
        .unwrap();
        fs::set_permissions(&hc, fs::Permissions::from_mode(0o700)).unwrap();
        let mut entries = vec![bin.clone()];
        entries.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        std::env::join_paths(entries).unwrap()
    } else {
        std::env::var_os("PATH").unwrap()
    };
    let launches = t.path().join("launches.jsonl");
    let project = t.path().join("project");
    fs::create_dir(&project).unwrap();
    let mut out = Command::new(std::env::current_exe().unwrap());
    out.args(["--exact", name, "--nocapture"])
        .current_dir(&project)
        .env_clear()
        .env("PATH", path_env)
        .env("HOME", t.path().join("home"))
        .env("XDG_DATA_HOME", t.path().join("data"))
        .env("XDG_CONFIG_HOME", t.path().join("config"))
        .envs(
            [
                "DBUS_SESSION_BUS_ADDRESS",
                "GEMINI_CLI_HOME",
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
            ]
            .map(|key| (key, "synthetic-alternate")),
        )
        .env("ASWAP_AGY_BIN", &agy)
        .env("ASWAP_AGY_CHILD", name)
        .env("ASWAP_TEST_MODE", mode)
        .env("ASWAP_TEST_ID", ID)
        .env("ASWAP_TEST_LAUNCHES", &launches)
        .env("ASWAP_TEST_ARGS", args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if mode == "presence-change" {
        out.env("HC_TERMINAL_ID", "t9999")
            .env("ASWAP_TEST_HC_LOG", &hc_log);
    }
    // print-tty: stdin is a terminal (whose foreground group is aswap's), only
    // stdout is piped, as `aswap run agy --auto -- -p ... | cat` at a shell.
    let terminal = if mode == "print-tty" {
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: openpty fills both descriptors; the rest are null.
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut::<libc::termios>(),
                std::ptr::null_mut::<libc::winsize>(),
            )
        };
        assert_eq!(opened, 0);
        use std::os::fd::FromRawFd;
        // SAFETY: freshly opened descriptors, owned here.
        let (master, slave) =
            unsafe { (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave)) };
        out.stdin(slave);
        use std::os::unix::process::CommandExt;
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            out.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Some(master)
    } else {
        out.stdin(std::process::Stdio::piped());
        None
    };
    let mut out = out.spawn().unwrap();
    // The outer terminal: silent, except in redraw-input, where it answers
    // a terminal query and reports a pane focus change while agy starts,
    // as a real terminal does (never a submitted prompt).
    let stdin = out.stdin.take();
    let typing = (mode == "redraw-input").then(|| t.path().join("started"));
    let piped = mode.starts_with("print-");
    // stdin left open and silent, as a caller without a terminal may.
    let silent = matches!(mode, "print-open" | "print-hang" | "print-quota-open");
    let pid = out.id() as libc::pid_t;
    let control = t.path().to_owned();
    let mode_owned = mode.to_owned();
    let held = std::thread::spawn(move || {
        use std::io::Write;
        let wait_for = |name: &str| {
            let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while !control.join(name).exists() && std::time::Instant::now() < end {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };
        if let Some(mut master) = terminal {
            // The user types a line once agy reads the terminal.
            wait_for("started");
            let _ = master.write_all(b"synthetic typed line\n");
            std::thread::sleep(std::time::Duration::from_secs(60));
            drop(master);
            return;
        }
        let mut stdin = stdin.unwrap();
        match mode_owned.as_str() {
            "print-late-eof" => {
                // The caller closes its input only a moment after agy exits.
                let _ = stdin.write_all(b"synthetic piped prompt\n");
                wait_for("one-exited");
                std::thread::sleep(std::time::Duration::from_millis(300));
                return;
            }
            "print-big" => {
                // More input than a re-run may keep.
                let _ = stdin.write_all(&vec![b'x'; (16 << 20) + 1]);
                return;
            }
            _ => {}
        }
        if piped && !silent {
            // A script's prompt, piped in whole.
            let _ = stdin.write_all(b"synthetic piped prompt\n");
            return;
        }
        if let Some(started) = typing {
            while !started.exists() {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
            let _ = stdin
                .write_all(b"\x1b[12;1R\x1b[?62;22c\x1b]11;rgb:0000/0000/0000\x1b\\\x1b[I\x1b[O");
            let _ = stdin.flush();
        }
        std::thread::sleep(std::time::Duration::from_secs(60));
        drop(stdin);
    });
    if mode == "print-hang" {
        // Once agy runs, the caller gives up on the call (TERM).
        let started = t.path().join("started");
        let end = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !started.exists() {
            if std::time::Instant::now() >= end {
                let _ = out.kill();
                panic!("agy never started while stdin stayed open");
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        // SAFETY: our own child's pid, not yet reaped.
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
    let out = if piped {
        // A one-shot call ends on its own: bounded, so a hang fails.
        let limit = match mode {
            "print-open" => 30,
            "print-hang" => 15,
            "print-chatty" | "print-tty" => 20,
            _ => 120,
        };
        bounded_output(out, std::time::Duration::from_secs(limit))
    } else {
        out.wait_with_output().unwrap()
    };
    drop(held);
    if piped {
        fs::write(t.path().join("stdout"), &out.stdout).unwrap();
        fs::write(t.path().join("stderr"), &out.stderr).unwrap();
    }
    assert!(
        out.status.success() || mode == "print-hang",
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let launches = fs::read_to_string(&launches)
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let home = t.path().join("home");
    (
        launches,
        home,
        t,
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}
/// `wait_with_output`, killing the child (and failing) after `limit`.
fn bounded_output(
    mut child: std::process::Child,
    limit: std::time::Duration,
) -> std::process::Output {
    use std::io::Read;
    let mut out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let out = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = out.read_to_end(&mut v);
        v
    });
    let err = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = err.read_to_end(&mut v);
        v
    });
    let deadline = std::time::Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "the one-shot call never ended\n{}",
                String::from_utf8_lossy(&err.join().unwrap())
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    std::process::Output {
        status,
        stdout: out.join().unwrap(),
        stderr: err.join().unwrap(),
    }
}
fn is_child(name: &str) -> bool {
    std::env::var("ASWAP_AGY_CHILD").as_deref() == Ok(name)
}
/// Two agy accounts, `one` (active) and `two`, captured from ~/.gemini.
fn two_accounts() -> Store {
    let store = Store::from_env().unwrap();
    let home = provider::home().unwrap();
    // The user's own config, and agy's first-run state.
    let config = std::path::PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap());
    fs::create_dir_all(config.join("gh")).unwrap();
    fs::write(config.join("gh/hosts.yml"), "synthetic: gh\n").unwrap();
    fs::create_dir_all(config.join("antigravity")).unwrap();
    fs::write(config.join("antigravity/plugin-secrets.json"), "{}").unwrap();
    fs::create_dir_all(home.join(".gemini/antigravity-cli")).unwrap();
    fs::write(
        home.join(".gemini/antigravity-cli/jetski_state.pbtxt"),
        "post_onboarding: true\n",
    )
    .unwrap();
    for name in ["one", "two"] {
        store::json_write(
            &token_path(&home),
            &login(&format!("{name}@example.com"), "2098-01-01T00:00:00Z"),
        )
        .unwrap();
        provider::add(&store, Provider::Agy, name).unwrap();
    }
    store
}

#[test]
fn capture_copies_the_login_and_refuses_billed_or_torn_ones() {
    let _ = child("capture_child", "none");
}
#[test]
fn capture_child() {
    if !is_child("capture_child") {
        return;
    }
    let store = Store::from_env().unwrap();
    let home = provider::home().unwrap();
    let source = token_path(&home);
    // A torn read (agy rewrites in place) or a billed login is refused.
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    fs::write(&source, br#"{"token":{"access_tok"#).unwrap();
    assert!(provider::add(&store, Provider::Agy, "personal").is_err());
    let mut billed = login("one@example.com", "2026-11-22T08:00:00Z");
    billed["auth_method"] = "api_key".into();
    store::json_write(&source, &billed).unwrap();
    assert!(provider::add(&store, Provider::Agy, "personal").is_err());
    // A personal login is copied; the original is never written.
    store::json_write(&source, &login("one@example.com", "2026-11-22T08:00:00Z")).unwrap();
    let before = (
        fs::read(&source).unwrap(),
        fs::metadata(&source).unwrap().modified().unwrap(),
    );
    provider::add(&store, Provider::Agy, "personal").unwrap();
    assert_eq!(
        (
            fs::read(&source).unwrap(),
            fs::metadata(&source).unwrap().modified().unwrap()
        ),
        before
    );
    let copy: Value = store::json_read(
        &store
            .profile(Provider::Agy, "personal")
            .unwrap()
            .join(Provider::Agy.auth_file()),
    )
    .unwrap();
    assert_eq!(copy["id_token_email"], "one@example.com");
    // list --json: provider agy, no tokens or address.
    let out = Command::new(env!("CARGO_BIN_EXE_aswap"))
        .args(["list", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["accounts"][0]["provider"], "agy");
    assert!(
        !text.contains("synthetic-") && !text.contains("one@example.com"),
        "{text}"
    );
}

fn resumed_on_two(launches: &[Value], mode: &str) {
    assert_eq!(launches.len(), 2, "{mode}: {launches:?}");
    assert_eq!(launches[0]["account"], "one");
    assert_eq!(launches[1]["account"], "two");
    let first: Vec<String> = serde_json::from_value(launches[0]["args"].clone()).unwrap();
    assert!(first.contains(&"synthetic first prompt".to_owned()));
    // The same conversation, and neither the user's first prompt nor
    // --prompt-interactive (which races conversation load in agy) is passed.
    let resumed: Vec<String> = serde_json::from_value(launches[1]["args"].clone()).unwrap();
    assert_eq!(resumed, ["--conversation".to_owned(), ID.to_owned()]);
    assert!(!resumed.iter().any(|a| a.contains("synthetic first prompt")));
    assert!(!resumed.iter().any(|a| a.contains("--prompt-interactive")));
}

#[test]
fn an_agy_quota_notice_fails_over_and_resumes_the_conversation() {
    // Account two with room, two whose quota is unknown (aged-out access
    // token), and an account one whose own quota read fails: the notice
    // decides, whatever the per-family buckets say.
    for (mode, count) in [("partial", 1), ("all", 2), ("offline", 0), ("stale", 1)] {
        let (launches, home, temp, stderr) =
            child_with("run_child", mode, r#"["-i","synthetic first prompt"]"#);
        resumed_on_two(&launches, mode);
        assert_eq!(
            stderr.matches("runs without the D-Bus session bus").count(),
            1
        );
        // The notice still records what one's quota read observed.
        let reads = fs::read_to_string(temp.path().join("usage-reads")).unwrap();
        assert!(reads.starts_with("one\n"), "{mode}: {reads}");
        assert_eq!(reads.contains("two"), mode != "stale", "{mode}: {reads}");
        let data = home.parent().unwrap().join("data/aswap/profiles/agy");
        let cache: aswap::usage::Cached =
            store::json_read(&data.join("one/usage-cache.json")).unwrap();
        assert_eq!(cache.usage.windows.len(), count, "{mode}");
        assert!(cache.usage.windows.iter().all(|w| w.used_percent == 100.0));
        let two: aswap::usage::Cached =
            store::json_read(&data.join("two/usage-cache.json")).unwrap();
        if mode == "stale" {
            // Renewal was tried once (its token request failed for now),
            // and the account was still moved to as untested.
            assert_eq!(two.error.as_deref(), Some("agy-refresh-unavailable"));
            let renewals = fs::read_to_string(temp.path().join("renewals")).unwrap();
            assert_eq!(renewals.lines().count(), 1, "{renewals}");
        } else {
            assert!(two.usage.windows.iter().all(|w| w.used_percent == 0.0));
        }
    }
}

/// A one-shot call from a script (`-p`, piped stdin, piped stdout): no
/// terminal in between, so nothing is echoed, added or merged, and a limit
/// hit before any answer runs the same call, with the same input, on the
/// next account.
#[test]
fn a_piped_one_shot_call_passes_through_and_reruns_on_a_limit() {
    let (launches, _, temp, _) =
        child_with("run_child", "print-quota", r#"["-p","synthetic question"]"#);
    assert_eq!(launches.len(), 2, "{launches:?}");
    assert_eq!(launches[0]["account"], "one");
    assert_eq!(launches[1]["account"], "two");
    // The same call, not a resumed conversation.
    assert_eq!(launches[0]["args"], launches[1]["args"]);
    assert_eq!(launches[1]["args"], json!(["-p", "synthetic question"]));
    let calls: Vec<Value> = fs::read_to_string(temp.path().join("print-calls"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    for call in &calls {
        assert_eq!(call["stdin"], "synthetic piped prompt\n", "{calls:?}");
        assert_eq!(call["tty"], json!([false, false, false]), "{calls:?}");
    }
    let stdout = fs::read(temp.path().join("stdout")).unwrap();
    let stdout = String::from_utf8_lossy(&stdout);
    assert!(stdout.contains("synthetic answer\n"), "{stdout:?}");
    assert!(
        !stdout.contains('\r') && !stdout.contains('\x1b'),
        "{stdout:?}"
    );
    assert!(
        !stdout.contains("synthetic piped prompt"),
        "echoed: {stdout:?}"
    );
    assert!(
        !stdout.contains("RESOURCE_EXHAUSTED"),
        "stderr merged: {stdout:?}"
    );
    let stderr = fs::read_to_string(temp.path().join("stderr")).unwrap();
    assert!(
        stderr.contains("Error: 429 RESOURCE_EXHAUSTED\n"),
        "{stderr}"
    );
}

/// A caller that leaves stdin open and never writes (ssh without -t, an
/// unused pipe) still gets its answer: agy starts at once, as it would
/// without aswap, and is never held up waiting for the input to end.
#[test]
fn a_one_shot_call_starts_though_its_stdin_stays_open() {
    let (launches, _, temp, _) =
        child_with("run_child", "print-open", r#"["-p","synthetic question"]"#);
    assert_eq!(launches.len(), 1, "{launches:?}");
    let stdout = fs::read_to_string(temp.path().join("stdout")).unwrap();
    assert!(stdout.contains("synthetic answer\n"), "{stdout:?}");
}

/// Stopping the call (TERM) stops it at once, and agy gets TERM first, its
/// own children with it: none is left behind.
#[test]
fn a_stopped_one_shot_call_terms_agy_and_leaves_nothing_running() {
    let (launches, _, temp, _) =
        child_with("run_child", "print-hang", r#"["-p","synthetic question"]"#);
    assert_eq!(launches.len(), 1, "{launches:?}");
    assert!(temp.path().join("termed").exists(), "agy never got TERM");
    let descendant: libc::pid_t = fs::read_to_string(temp.path().join("descendant"))
        .unwrap()
        .parse()
        .unwrap();
    let gone = (0..50).any(|_| {
        // SAFETY: signal 0 only checks that the pid exists.
        if unsafe { libc::kill(descendant, 0) } != 0 {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        false
    });
    assert!(gone, "agy's child outlived the call");
}

/// A child agy left behind that keeps writing never holds the call open
/// past its own drain limit.
#[test]
fn a_finished_one_shot_call_ends_though_a_child_keeps_writing() {
    let started = std::time::Instant::now();
    let (launches, _, temp, _) = child_with(
        "run_child",
        "print-chatty",
        r#"["-p","synthetic question"]"#,
    );
    assert_eq!(launches.len(), 1, "{launches:?}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(15),
        "{:?}",
        started.elapsed()
    );
    let stdout = fs::read_to_string(temp.path().join("stdout")).unwrap();
    assert!(stdout.contains("synthetic answer\n"), "{stdout:?}");
}

/// With a terminal stdin and only stdout piped, agy stays in the terminal's
/// foreground group: it can read what the user types (no SIGTTIN stop).
#[test]
fn a_one_shot_call_reads_a_terminal_stdin() {
    let (launches, _, temp, _) =
        child_with("run_child", "print-tty", r#"["-p","synthetic question"]"#);
    assert_eq!(launches.len(), 1, "{launches:?}");
    assert_eq!(
        fs::read_to_string(temp.path().join("typed")).unwrap(),
        "synthetic typed line\n"
    );
}

/// A re-run needs the whole input: none while stdin is still open, none
/// after more than a re-run may keep; and the input's end is waited for a
/// moment after agy exits.
#[test]
fn a_one_shot_call_reruns_only_with_its_whole_input() {
    for mode in ["print-quota-open", "print-big"] {
        let (launches, _, _temp, _) =
            child_with("run_child", mode, r#"["-p","synthetic question"]"#);
        assert_eq!(launches.len(), 1, "{mode}: {launches:?}");
    }
    let (launches, _, temp, _) = child_with(
        "run_child",
        "print-late-eof",
        r#"["-p","synthetic question"]"#,
    );
    assert_eq!(launches.len(), 2, "{launches:?}");
    let calls = fs::read_to_string(temp.path().join("print-calls")).unwrap();
    assert!(calls.contains("synthetic piped prompt"), "{calls}");
}

/// Once the call wrote part of its answer, a limit ends it with agy's
/// failure: a caller never gets two answers.
#[test]
fn a_one_shot_call_that_already_answered_is_never_rerun() {
    let (launches, _, temp, _) = child_with(
        "run_child",
        "print-partial",
        r#"["-p","synthetic question"]"#,
    );
    assert_eq!(launches.len(), 1, "{launches:?}");
    let stdout = fs::read_to_string(temp.path().join("stdout")).unwrap();
    assert!(stdout.contains("synthetic partial answer\n"), "{stdout:?}");
}

#[test]
fn an_individual_quota_notice_switches_once_and_its_redraw_never_again() {
    let (launches, _, _t, stderr) = child_with(
        "run_child",
        "individual",
        r#"["-i","synthetic first prompt"]"#,
    );
    resumed_on_two(&launches, "individual");
    // Two redrew one's error (same id) in its early window and then sat
    // idle: that is not a limit of two's.
    assert!(
        !stderr.contains("agy:two is waiting on a usage limit"),
        "{stderr}"
    );
    assert!(stderr.contains("quota available on agy:two"), "{stderr}");
}

#[test]
fn a_redrawn_agy_notice_followed_by_work_never_switches() {
    let (launches, _, _t, _) = child("run_child", "redraw");
    assert_eq!(launches.len(), 1, "{launches:?}");
}

/// Terminal query replies and focus events reach agy before a resumed
/// conversation redraws its old notice: not a new turn, so no switch.
#[test]
fn terminal_replies_before_a_redrawn_notice_are_no_new_turn() {
    let (launches, _, _t, stderr) = child("run_child", "redraw-input");
    assert_eq!(launches.len(), 1, "{launches:?}\n{stderr}");
}

/// Default `one` at 99% of its Gemini week (3p buckets: one unstarted, one
/// at 10%), `two` healthy; threshold 90%. An --auto launch is judged by its
/// model's family, from the cached readings (no quota read at launch). The
/// monitor never moves the agy default.
fn launch_with(mode: &str, args: &str) -> (Vec<Value>, tempfile::TempDir) {
    let (launches, _, temp, _) = child_with("run_child", mode, args);
    assert_eq!(launches.len(), 1, "{launches:?}");
    assert!(!temp.path().join("usage-reads").exists());
    (launches, temp)
}
#[test]
fn an_auto_gemini_launch_skips_a_default_over_the_threshold() {
    let (launches, _) = launch_with("launch", r#"["--model","gemini-4-neon-xhigh"]"#);
    assert_eq!(launches[0]["account"], "two");
}
#[test]
fn an_auto_launch_without_a_model_judges_every_bucket() {
    let (launches, _) = launch_with("launch", "[]");
    assert_eq!(launches[0]["account"], "two");
}
/// No --model, but the conversation it resumes last ran a Claude model:
/// judged by the 3p buckets, where the default has room, so it is kept
/// (without that transcript every bucket judges it and it moves; see
/// an_auto_launch_without_a_model_judges_every_bucket).
#[test]
fn an_auto_launch_resuming_a_claude_conversation_keeps_a_default_with_third_party_room() {
    let args = json!(["--conversation", ID]).to_string();
    let (launches, _) = launch_with("launch-resume-3p", &args);
    assert_eq!(launches[0]["account"], "one");
}
#[test]
fn an_auto_claude_launch_keeps_a_default_with_third_party_room() {
    let (launches, _) = launch_with("launch", r#"["--model","claude-sonnet-4-6"]"#);
    assert_eq!(launches[0]["account"], "one");
}
#[test]
fn a_plain_launch_keeps_the_default() {
    let (launches, _) = launch_with("launch-plain", r#"["--model","gemini-4-neon-xhigh"]"#);
    assert_eq!(launches[0]["account"], "one");
}
#[test]
fn an_explicit_account_is_kept_at_an_auto_launch() {
    let (launches, _) = launch_with("launch-pinned", r#"["--model","gemini-4-neon-xhigh"]"#);
    assert_eq!(launches[0]["account"], "one");
}

#[test]
fn a_login_agy_refreshed_in_its_view_is_written_back() {
    let (launches, home, _t, _) = child("run_child", "refresh");
    assert_eq!(launches.len(), 1, "{launches:?}");
    let data = home.parent().unwrap().join("data/aswap");
    let profile: Value = store::json_read(
        &data
            .join("profiles/agy/one")
            .join(Provider::Agy.auth_file()),
    )
    .unwrap();
    assert_eq!(profile["token"]["expiry"], "2099-01-01T00:00:00Z");
    // The original in ~/.gemini was never touched.
    let original: Value = store::json_read(&token_path(&home)).unwrap();
    assert_eq!(original["id_token_email"], "two@example.com");
    // And the view no longer holds a login once the run is over.
    let views = data.join("runtimes/agy/one");
    for view in fs::read_dir(views).unwrap() {
        assert!(
            !view
                .unwrap()
                .path()
                .join(Provider::Agy.auth_file())
                .exists()
        );
    }
}

#[test]
fn run_child() {
    if !is_child("run_child") {
        return;
    }
    let store = two_accounts();
    let args: Vec<String> =
        serde_json::from_str(&std::env::var("ASWAP_TEST_ARGS").unwrap_or("[]".into())).unwrap();
    let mode = std::env::var("ASWAP_TEST_MODE").unwrap();
    if mode == "stale" {
        // No session ran two for an hour: agy renews it when it runs.
        let path = store
            .profile(Provider::Agy, "two")
            .unwrap()
            .join(Provider::Agy.auth_file());
        store::json_write(&path, &login("two@example.com", "2020-01-01T00:00:00Z")).unwrap();
    }
    let launch = mode.starts_with("launch");
    if launch {
        let mut state = store.load().unwrap();
        state.active.insert(Provider::Agy, "one".into());
        state.auto.entry(Provider::Agy).or_default().enabled = true;
        store.save(&state).unwrap();
        for (label, gemini, third_party) in [("one", 99.0, 10.0), ("two", 5.0, 0.0)] {
            let window =
                |name: &str, used: f64, minutes: u64, resets_at: u64| aswap::usage::Window {
                    name: name.into(),
                    used_percent: used,
                    duration_minutes: Some(minutes),
                    resets_at: Some(resets_at),
                    codex_slot: None,
                };
            let cache = aswap::usage::Cached {
                usage: aswap::usage::Usage {
                    windows: vec![
                        window("gemini-weekly", gemini, 10080, aswap::now() + 86400),
                        window("gemini-5h", 0.0, 300, aswap::now() + 3600),
                        window("3p-weekly", third_party, 10080, aswap::now() + 86400),
                        // Unstarted: agy's epoch.
                        window("3p-5h", 0.0, 300, 0),
                    ],
                    ..Default::default()
                },
                fetched_at: aswap::now(),
                next_poll_at: aswap::now() + aswap::usage::TTL,
                ..Default::default()
            };
            let profile = store.profile(Provider::Agy, label).unwrap();
            store::json_write(&profile.join("usage-cache.json"), &cache).unwrap();
        }
        if mode == "launch-resume-3p" {
            // The conversation this launch resumes last ran a Claude model.
            let transcript = std::path::PathBuf::from(std::env::var_os("HOME").unwrap())
                .join(".gemini/antigravity-cli/brain")
                .join(ID)
                .join(".system_generated/logs/transcript.jsonl");
            fs::create_dir_all(transcript.parent().unwrap()).unwrap();
            fs::write(
                &transcript,
                "{\"type\":\"PLANNER_RESPONSE\",\"source\":\"MODEL\",\"status\":\"DONE\",\"model\":\"claude-sonnet-4-6\"}\n",
            )
            .unwrap();
        }
        assert!(
            aswap::runner::tick(&store, Provider::Agy, false)
                .unwrap()
                .is_none()
        );
    }
    let pinned = (!launch || mode == "launch-pinned").then_some("one");
    let auto = mode != "launch-plain";
    let code = aswap::runner::run(&store, Provider::Agy, pinned, &args, auto).unwrap();
    if matches!(
        mode.as_str(),
        "print-partial" | "print-quota-open" | "print-big"
    ) {
        // An answer already began, or the input can't be given again: the
        // call fails as agy did, never re-run.
        assert_eq!(code, 1, "{mode}");
        return;
    }
    // Every failover ends with account two's clean exit.
    assert_eq!(code, 0, "{mode}");
}

/// Live recovery's entries (observations) judge agy logins too: an aged
/// login with no refresh token reads as expired, though its cached row,
/// not due for a read, shows no error.
#[test]
fn recovery_reads_an_aged_unrenewable_agy_login_as_expired() {
    child("observations_child", "observe");
}
#[test]
fn observations_child() {
    if !is_child("observations_child") {
        return;
    }
    let store = two_accounts();
    let profile = store.profile(Provider::Agy, "one").unwrap();
    let mut expired = login("one@example.com", "2020-01-01T00:00:00Z");
    expired["token"]["refresh_token"] = "".into();
    store::json_write(&profile.join(Provider::Agy.auth_file()), &expired).unwrap();
    let cache = aswap::usage::Cached {
        fetched_at: aswap::now() - 4000,
        last_attempt: aswap::now() - 4000,
        next_poll_at: aswap::now() + 3600,
        ..Default::default()
    };
    store::json_write(&profile.join("usage-cache.json"), &cache).unwrap();
    let (entries, _) = aswap::runner::observations(&store, Provider::Agy).unwrap();
    let one = entries.iter().find(|(a, _)| a.label == "one").unwrap();
    assert_eq!(one.1.error.as_deref(), Some("agy-usage-access-expired"));
}

#[test]
fn options_that_leave_the_managed_personal_sign_in_are_refused() {
    let t = tempfile::tempdir().unwrap();
    let paid = t.path().join("paid.json");
    fs::write(&paid, r#"{"useG1Credits": true}"#).unwrap();
    let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    for refused in [
        args(&["--gemini_dir=/elsewhere"]),
        args(&["-gemini_dir", "/elsewhere"]),
        args(&["--app_data_dir=other"]),
        args(&["--settings", r#"{"useG1Credits":true}"#]),
        args(&["--settings", r#"{"UseG1Credits":true}"#]),
        args(&["--settings", r#"{"u\u017feG1Credits":true}"#]),
        args(&["--settings", r#"{"useG1Credits":true,"useG1Credits":null}"#]),
        args(&["--settings", r#"{"modelProvider":"gemini"}"#]),
        args(&["--settings", r#"{"ModelProvider":"gemini"}"#]),
        args(&["--settings", "[]"]),
        args(&["-settings="]),
        args(&["--settings", paid.to_str().unwrap()]),
    ] {
        assert!(aswap::agy::check_args(&refused).is_err(), "{refused:?}");
    }
    for allowed in [
        args(&["--settings", r#"{"toolPermission":"always-proceed"}"#]),
        args(&["--settings", r#"{"useG1Credits":false,"modelProvider":""}"#]),
        args(&["--model", "synthetic"]),
        args(&["--", "--gemini_dir=/literal/prompt/text"]),
    ] {
        assert!(aswap::agy::check_args(&allowed).is_ok(), "{allowed:?}");
    }
}

#[test]
fn agy_checks_persisted_settings_and_hands_off_the_validated_override_copy() {
    let temporary = tempfile::tempdir().unwrap();
    let app = temporary.path().join(aswap::agy::APP);
    fs::create_dir(&app).unwrap();
    let store = Store::open(temporary.path().join("store")).unwrap();
    let settings = app.join("settings.json");
    assert!(store.command(Provider::Agy, temporary.path()).is_ok());
    fs::write(&settings, r#"{"useG1Credits":false,"modelProvider":""}"#).unwrap();
    assert!(store.command(Provider::Agy, temporary.path()).is_ok());

    let args = vec![format!("--settings={}", settings.display())];
    let checked = aswap::agy::check_args(&args).unwrap();
    let copy = Path::new(checked.args[0].strip_prefix("--settings=").unwrap()).to_owned();
    assert_ne!(copy, settings);
    fs::write(
        &settings,
        r#"{"modelProvider":"gemini","useG1Credits":true}"#,
    )
    .unwrap();
    assert!(store.command(Provider::Agy, temporary.path()).is_err());
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&copy).unwrap()).unwrap(),
        json!({"useG1Credits":false, "modelProvider":""}),
    );
    drop(checked);
    assert!(!copy.exists());
}

#[test]
fn agy_launch_reads_the_validated_settings_file() {
    let source = tempfile::NamedTempFile::new().unwrap();
    fs::write(
        source.path(),
        r#"{"useG1Credits":false,"modelProvider":""}"#,
    )
    .unwrap();
    let args = json!(["--settings", source.path()]);
    let (launches, _, _, _) = child_with("run_child", "launch", &args.to_string());
    assert_eq!(launches.len(), 1);
    assert_ne!(launches[0]["args"][1], json!(source.path()));
}

#[test]
fn go_style_single_dash_flags_are_read_like_double_dash_ones() {
    use aswap::session::AutoArgs;
    let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let named =
        AutoArgs::parse(Provider::Agy, &args(&["-conversation", ID, "-model", "m"])).unwrap();
    assert_eq!(named.id.as_deref(), Some(ID));
    // -prompt-interactive's text is never kept for a restart.
    let first = AutoArgs::parse(
        Provider::Agy,
        &args(&["-prompt-interactive", "hello", "-model", "m"]),
    )
    .unwrap();
    let resumed = first.resume(Provider::Agy, ID, None).unwrap();
    assert!(!resumed.contains(&"hello".to_owned()), "{resumed:?}");
    assert!(resumed.contains(&"-model".to_owned()), "{resumed:?}");
    assert!(
        AutoArgs::parse(Provider::Agy, &args(&["-print", "x"]))
            .unwrap()
            .one_shot
    );
}

#[test]
fn a_sync_never_waits_for_a_busy_agy_account() {
    let _ = child("busy_sync_child", "none");
}
#[test]
fn busy_sync_child() {
    if !is_child("busy_sync_child") {
        return;
    }
    use fs2::FileExt;
    let store = two_accounts();
    let state = store.load().unwrap();
    let one = store.account(&state, Provider::Agy, Some("one")).unwrap();
    let profile = store
        .profile(Provider::Agy, "one")
        .unwrap()
        .join(Provider::Agy.auth_file());
    let mut view = aswap::shared::View::prepare(&store, &one).unwrap();
    let in_view = view.path.join(Provider::Agy.auth_file());
    // A first renewal in the view is written back (and creates the lock).
    store::json_write(&in_view, &login("one@example.com", "2099-01-01T00:00:00Z")).unwrap();
    view.sync(&store, &one).unwrap();
    let lock = fs::read_dir(&store.root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| {
            let name = p.file_name().unwrap().to_string_lossy();
            name.starts_with("agy-") && name.ends_with(".refresh.lock")
        })
        .expect("the account's refresh lock");
    // While something holds it, a sync holding the store lock must not
    // wait for it (lock order: refresh lock before the store lock).
    let held = fs::File::open(&lock).unwrap();
    held.lock_exclusive().unwrap();
    let newest = login("one@example.com", "2099-06-01T00:00:00Z");
    store::json_write(&in_view, &newest).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let path = view.path.clone();
    std::thread::spawn(move || {
        let result = view.sync(&store, &one).map_err(|e| e.to_string());
        let _ = tx.send((result, view, store, one));
    });
    let (result, mut view, store, one) = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("a sync waited on the refresh lock while holding the store lock");
    result.unwrap();
    // Held: the view keeps the newer login; the profile still has the first.
    let kept: Value = store::json_read(&path.join(Provider::Agy.auth_file())).unwrap();
    assert_eq!(kept, newest);
    let saved: Value = store::json_read(&profile).unwrap();
    assert_eq!(saved["token"]["expiry"], "2099-01-01T00:00:00Z");
    FileExt::unlock(&held).unwrap();
    view.sync(&store, &one).unwrap();
    let saved: Value = store::json_read(&profile).unwrap();
    assert_eq!(saved["token"]["expiry"], "2099-06-01T00:00:00Z");
}

#[test]
fn an_agy_switch_injects_resume_prompt_over_pty_after_presence_lock() {
    let (launches, _home, temp, _stderr) = child_with(
        "run_child",
        "pty-resume-prompt",
        r#"["-i","synthetic first prompt"]"#,
    );
    resumed_on_two(&launches, "pty-resume-prompt");
    let injected = fs::read_to_string(temp.path().join("injected-prompt"))
        .expect("resume prompt was injected over PTY after presence lock");
    assert!(
        injected.starts_with("\x1b[200~")
            && injected.contains("\x1b[201~")
            && (injected.ends_with('\r') || injected.ends_with('\n')),
        "unexpected PTY payload: {injected:?}"
    );
    assert!(
        injected.contains("usage-limit account switch"),
        "missing default resume prompt: {injected:?}"
    );
}

#[test]
fn an_idle_agy_conversation_resume_redraw_does_not_switch() {
    let (launches, _home, _temp, _stderr) = child_with(
        "run_child",
        "idle-redraw",
        &format!(r#"["--conversation","{ID}"]"#),
    );
    assert_eq!(
        launches.len(),
        1,
        "spurious switch on idle redraw: {launches:?}"
    );
    assert_eq!(launches[0]["account"], "one");
}

#[test]
fn an_agy_presence_switch_syncs_herdr_session_and_resume_labels() {
    let (_launches, _home, temp, _stderr) = child_with("run_child", "presence-change", "[]");
    let recorded = fs::read_to_string(temp.path().join("hc-labels.jsonl"))
        .expect("hc label was called on presence change");
    let new_id = "22222222-2222-4222-8222-222222222222";
    assert!(
        recorded.contains(&format!("agent.session={new_id}")),
        "missing updated agent.session: {recorded}"
    );
    assert!(
        recorded.contains(&format!(
            "agent.resume=aswap run agy --auto -- --conversation {new_id}"
        )),
        "missing updated agent.resume: {recorded}"
    );
}

#[test]
fn a_third_party_quota_notice_switches_and_keeps_gemini_bucket_healthy() {
    let (launches, home, _temp, _stderr) = child_with(
        "run_child",
        "third-party",
        r#"["--model","gemini-neon-high","-i","synthetic first prompt"]"#,
    );
    assert_eq!(launches.len(), 2, "{launches:?}");
    assert_eq!(launches[0]["account"], "one");
    assert_eq!(launches[1]["account"], "two");
    let resumed: Vec<String> = serde_json::from_value(launches[1]["args"].clone()).unwrap();
    assert_eq!(resumed[..2], ["--conversation".to_owned(), ID.to_owned()]);
    assert!(!resumed.iter().any(|a| a.contains("--prompt-interactive")));
    let data = home.parent().unwrap().join("data/aswap/profiles/agy");
    let one: aswap::usage::Cached = store::json_read(&data.join("one/usage-cache.json")).unwrap();
    // Third-party quota exhaustion must not poison account `one` with a global
    // provider-limit error for Gemini-only sessions.
    assert!(one.error.is_none(), "unexpected global error: {one:?}");
    let mut one_3p = one.clone();
    aswap::agy::for_family(&mut one_3p, aswap::agy::Family::ThirdParty);
    assert!(
        one_3p.is_exhausted_or_unusable(u64::MAX / 2)
            || one_3p
                .usage
                .windows
                .iter()
                .any(|w| w.name == "3p-weekly" && w.used_percent >= 100.0)
            || !one_3p.unverified_limits.is_empty(),
        "expected 3p-weekly marked exhausted: {one_3p:?}"
    );
    let mut one_gem = one;
    aswap::agy::for_family(&mut one_gem, aswap::agy::Family::Gemini);
    assert!(
        one_gem.unverified_limits.is_empty(),
        "3p unverified limit leaked into Gemini view: {one_gem:?}"
    );
}
