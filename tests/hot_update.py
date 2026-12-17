"""Unix end-to-end test. Run python3 tests/hot_update.py [OLD NEW [REJECT]].

Without arguments, build three revisions offline. REJECT is a normal CLI whose
private worker exits before readiness. With only OLD and NEW, exercise pin
rejection but skip the incompatible worker case.
"""
import contextlib
from contextlib import contextmanager
import errno
import json
import os
from pathlib import Path
import pty
import re
import select
import shutil
import signal
import subprocess as sp
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
PROVIDER = r'''import json, os, sys, time, tty
if "app-server" in sys.argv:
    for line in sys.stdin:
        request = json.loads(line)
        if "id" not in request:
            continue
        window = dict(usedPercent=10, windowDurationMins=300, resetsAt=int(time.time())+3600)
        result = {"initialize": {}, "account/rateLimits/read": {"rateLimits": {"primary": window}},
                  "model/list": {"data": [{"id":"synthetic","model":"synthetic","isDefault":True}]}}
        print(json.dumps(dict(id=request["id"], result=result[request["method"]])), flush=True)
    sys.exit()
assert os.isatty(0) and os.ttyname(0) == os.ttyname(1)
def reply(tag):
    print(f"@reply:{tag}:{os.getpid()}:{os.ttyname(0)}@", flush=True)
tty.setcbreak(0)
reply("ready")
with open(__file__ + ".ready", "x"):
    pass
line = ""
while True:
    char = sys.stdin.read(1)
    if not char:
        break
    if char == "\n":
        reply(line)
        if line == "quit":
            break
        line = ""
    else:
        line += char
        if line == "split":
            print("@partial@", flush=True)
'''


def build(root):
    broken = root / "incompatible"
    shutil.copytree(ROOT / "src", broken / "src")
    for name in ("Cargo.toml", "Cargo.lock", "build.rs"):
        shutil.copyfile(ROOT / name, broken / name)
    main = broken / "src/main.rs"
    entry = "fn main() {"
    assert main.read_text().count(entry) == 1
    main.write_text(main.read_text().replace(entry, entry + """
        if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__policy-v1")) {
            std::process::exit(78);
        }
    """))
    target = root / "target"
    # Run from the checkout so the incompatible copy uses Nix’s vendored Cargo config too.
    for rev, source in [("hot-old", ROOT), ("hot-new", ROOT), ("hot-reject", broken)]:
        sp.run(["cargo", "build", "--locked", "--offline", "--bin", "aswap",
                "--manifest-path", source / "Cargo.toml", "--target-dir", target],
               cwd=ROOT, check=True,
               env=dict(os.environ, ASWAP_SOURCE_REV=rev, CARGO_PROFILE_DEV_DEBUG="0"))
        yield Path(shutil.copyfile(target / "debug/aswap", root / rev))


def install(binary, pin, mode=0o755):
    staging = pin.with_suffix(".next")
    shutil.copyfile(binary, staging)
    staging.chmod(mode)
    staging.replace(pin)


def cli(env, *args, success=True):
    result = sp.run([env["ASWAP_UPDATE_BIN"], *args], env=env, cwd=env["HOME"],
                    stdin=sp.DEVNULL, capture_output=True, timeout=15)
    assert (result.returncode == 0 if success else result.returncode > 0), (args, result.returncode)
    return result.stdout


def revision(env):
    return re.search(rb"\(rev ([^)]+)\)", cli(env, "--version")).group(1).decode()


def check_policy(pin, rev):
    # Send three decisions through one private stdio session. The two
    # preferences disagree, and a healthy current account should stay put.
    candidates = [dict(used=40, weekly=100), dict(used=10, weekly=200)]
    requests = bytearray()
    for prefer, current in [("weekly-reset", 95), ("headroom", 95), ("headroom", 20)]:
        selection = dict(candidates=candidates, threshold=90, prefer=prefer,
                         exhausted=False, current=current, cooling=False)
        payload = json.dumps({"Select": selection}).encode()
        requests.extend(len(payload).to_bytes(4, "big") + payload)
    result = sp.run([pin, "__policy-v1"], input=requests, cwd=pin.parent,
                    env={}, capture_output=True, timeout=5)
    greeting = b"aswap-policy-v1\0" + rev.encode()
    assert result.stdout == greeting + b"".join(i.to_bytes(8, "big") for i in (1, 2, 0))


def report(env, mode="status", success=True):
    flags = [] if mode == "apply" else ["--" + mode]
    data = json.loads(cli(env, "--json", "hot-update", *flags, success=success))
    assert data["mode"] == mode and data["target_rev"] == revision(env)
    hosts = {row["pid"]: row for row in data["hosts"]}
    assert len(hosts) == len(data["hosts"])
    return hosts


@contextmanager
def running(env, args, terminal=sp.DEVNULL):
    with sp.Popen([env.get("ASWAP_UPDATE_BIN", pin_path(env)), *args], cwd=env["HOME"], env=env,
                  stdin=terminal, stdout=terminal, stderr=sp.DEVNULL) as child:
        try:
            yield child
        finally:
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=3)
                except sp.TimeoutExpired:
                    child.kill()


def pin_path(env):
    return Path(env["HOME"]) / "aswap"


def eventually(check, message):
    deadline = time.monotonic() + 10
    while not check():
        assert time.monotonic() < deadline, message
        time.sleep(.05)


class Dialogue:
    def __init__(self, master):
        self.master = master
        self.output = b""
        self.tags = []
        self.identity = None

    def read(self):
        if not select.select([self.master], [], [], .1)[0]:
            return False
        try:
            chunk = os.read(self.master, 8192)
        except OSError as error:
            if error.errno == errno.EIO:  # Linux PTY after the slave closes
                return False
            raise
        self.output += chunk
        return bool(chunk)

    def exchange(self, tag, prefix=""):
        if tag != "ready":
            os.write(self.master, tag.encode() + b"\n")
        self.tags.append((prefix + tag).encode())
        eventually(lambda: self.read() and self.matches(), "missing PTY reply for " + tag)

    def matches(self):
        replies = re.findall(rb"@reply:(\w+):(\d+:[^@]+)@", self.output)
        if len(replies) < len(self.tags):
            return False
        if self.identity is None:
            self.identity = replies[0][1]
        assert replies == [(tag, self.identity) for tag in self.tags], "duplicate or changed provider"
        return True


def worker(pid):
    # ps works on macOS and Linux, including systems without /proc.
    assert isinstance(pid, int) and pid > 0
    ps = "/bin/ps" if sys.platform == "darwin" else "ps"
    result = sp.run([ps, "-ww", "-p", str(pid), "-o", "ppid=,stat=,command="],
                    capture_output=True, timeout=3)
    if result.returncode in (0, 1) and not result.stdout.strip():
        return None
    result.check_returncode()
    parent, state, args = result.stdout.split(None, 2)
    return None if state.startswith(b"Z") else (int(parent), args.split())


def exercise(env, old, new, reject, supervisor, monitor, dialogue):
    pin = pin_path(env)
    owners = {supervisor.pid: "supervisor", monitor.pid: "monitor"}
    dialogue.exchange("before")
    initial = revision(env)
    eventually(lambda: report(env).keys() == owners.keys(), "missing or extra update hosts")
    embedded = report(env)
    for pid, role in owners.items():
        row = embedded[pid]
        assert row["role"] == role and row["owner_rev"] == initial
        assert row["state"] == "embedded" and row["worker_pid"] is row["worker_rev"] is None
    assert not report(dict(env, XDG_DATA_HOME=str(pin.parent / "other")))
    install(new, pin)
    target = revision(env)
    assert initial != target
    check_policy(pin, target)
    assert report(env, "dry-run") == embedded == report(env)
    dialogue.exchange("preview")
    os.write(dialogue.master, b"split")
    eventually(lambda: dialogue.read() and b"@partial@" in dialogue.output,
               "provider did not receive partial input")
    active = report(env, "apply")
    dialogue.exchange("line", prefix="split")
    assert active.keys() == owners.keys()
    workers = {}
    for pid, row in active.items():
        assert row["state"] == "active" and row["owner_rev"] == initial
        assert row["role"] == owners[pid] and row["worker_rev"] == target
        workers[pid] = row["worker_pid"]
        parent, argv = worker(workers[pid])
        assert parent == pid and b"__policy-v1" in argv
    dialogue.exchange("after")
    assert report(env) == active

    install(old, pin, 0o775)
    cli(env, "--json", "hot-update", success=False)
    install(new, pin)
    assert report(env) == active
    dialogue.exchange("untrusted")
    if reject:
        install(reject, pin)
        assert revision(env) not in (initial, target)
        failed = report(env, "apply", success=False)
        assert failed.keys() == owners.keys()
        for row in failed.values():
            assert row["state"] == "failed"
        install(new, pin)
        for snapshot in (failed, report(env)):
            for pid, previous in workers.items():
                assert snapshot[pid]["worker_pid"] == previous
                assert snapshot[pid]["worker_rev"] == target
                assert worker(previous)[0] == pid
        dialogue.exchange("rejected")

    dialogue.exchange("quit")
    assert supervisor.wait(timeout=10) == 0
    while dialogue.read():
        pass
    assert dialogue.matches() and dialogue.output.count(b"@partial@") == 1
    monitor.terminate()
    monitor.wait(timeout=5)
    for pid in workers.values():
        eventually(lambda: worker(pid) is None, "worker survived host shutdown")
    eventually(lambda: not report(env), "closed hosts still discoverable")
    assert not report(env, "apply", success=False)


def test(root, old, new, reject=None):
    home = root / "home"
    home.mkdir(mode=0o700)
    codex = home / "codex"
    codex.write_text("#!" + sys.executable + "\n" + PROVIDER)
    codex.chmod(0o755)
    (home / ".codex").mkdir()
    (home / ".codex/auth.json").write_text(json.dumps({"tokens": {"access_token": "synthetic"}}))
    # Only our generated provider is on the child PATH. ps uses the parent PATH.
    env = dict(HOME=str(home), PATH=str(home), XDG_DATA_HOME=str(home / "data"),
               ASWAP_CODEX_BIN=str(codex), ASWAP_UPDATE_BIN=str(home / "aswap"))
    install(old, pin_path(env))
    cli(env, "add", "codex", "test")
    watch = ["auto", "codex", "watch"]
    with contextlib.ExitStack() as stack:
        master, slave = pty.openpty()
        stack.callback(os.close, master)
        stack.callback(os.close, slave)
        args = ["run", "codex", "--auto", "--", "--model", "synthetic"]
        supervisor = stack.enter_context(running(env, args, slave))
        dialogue = Dialogue(master)
        eventually((home / "codex.ready").exists, "fake provider did not start")
        dialogue.exchange("ready")
        unpinned = env.copy()
        del unpinned["ASWAP_UPDATE_BIN"]
        excluded = stack.enter_context(running(unpinned, watch))
        other = home / "other-pin"
        install(old, other)
        other_env = dict(env, ASWAP_UPDATE_BIN=str(other))
        # Launch through the other pin, sharing only the data directory.
        alternate = stack.enter_context(running(other_env, watch))
        eventually(lambda: set(report(other_env)) == {alternate.pid}, "other pin not isolated")
        monitor = stack.enter_context(running(env, watch))
        exercise(env, old, new, reject, supervisor, monitor, dialogue)
        assert excluded.poll() is None and alternate.poll() is None
        assert report(other_env)[alternate.pid]["state"] == "embedded"

        # A live but stopped watcher cannot acknowledge the request. Limit
        # signals to our own child and discard its private registry on exit.
        alternate.send_signal(signal.SIGSTOP)
        try:
            install(new, other)
            start = time.monotonic()
            pending = report(other_env, "apply", success=False)
            assert 4.8 <= time.monotonic() - start < 12
            assert pending[alternate.pid]["state"] == "pending"
            assert pending[alternate.pid]["worker_pid"] is None
        finally:
            alternate.kill()
            alternate.wait(timeout=5)


if __name__ == "__main__":
    if not __debug__ or len(sys.argv) not in (1, 3, 4):
        sys.exit(__doc__)
    with tempfile.TemporaryDirectory(dir="/tmp") as directory:
        root = Path(directory).resolve()
        binaries = list(map(Path, sys.argv[1:])) or list(build(root))
        test(root, *binaries)
    print("hot-update integration passed")
