//! The three harness kinds: a headless PTY answers terminal queries, an
//! interactive PTY mirrors output, pass-through keeps plain pipes.
mod common;

use aswap_pty::{Exit, Harness, Liveness, Passthrough, PtyHarness, WaitErr, clock, driver};
use common::*;
use std::{fs::File, time::Duration};

#[test]
fn a_headless_pty_answers_the_cursor_position_query() {
    let home = tempfile::tempdir().unwrap();
    let mut h = PtyHarness::headless(&fake(&data("queries.toml"), home.path())).unwrap();
    let screen = h
        .wait(&|s| s.text().contains("answered"), clock::after(LONG))
        .expect("the TUI got its answer");
    assert!(screen.text().starts_with("answered"));
    // The answer is the cursor after "asking": row 1, column 7.
    assert_eq!(input_log(home.path()), "\x1b[1;7R");
    Box::new(h).stop(Duration::from_secs(5));
}

#[test]
fn an_interactive_pty_mirrors_output_and_takes_raw_input() {
    let home = tempfile::tempdir().unwrap();
    let mirror_path = home.path().join("mirror");
    let mirror = File::create(&mirror_path).unwrap();
    let m = manifest();
    let mut h =
        PtyHarness::mirrored(&fake(&data("dialogs.toml"), home.path()), Some(mirror)).unwrap();
    assert_eq!(h.kind(), "interactive-pty");
    // An event loop polls the master and pumps.
    while !h.screen().text().contains("Trust this folder") {
        assert!(h.pump(1000).unwrap(), "output open");
    }
    h.write_raw(b"\r").unwrap();
    h.write_raw(b"\x1b[B\r").unwrap();
    let ready = driver::start(&mut h, &m.harness).expect("ready");
    assert!(ready.text().contains("Synthetic TUI"));
    h.resize(100, 30).unwrap();
    assert_eq!(h.screen().cols(), 100);
    // The fake ignores queries; nothing was answered for it.
    let mirrored = std::fs::read(&mirror_path).unwrap();
    let text = String::from_utf8_lossy(&mirrored);
    assert!(text.contains("Trust this folder?"));
    assert!(text.contains("Pick a theme"));
    Box::new(h).stop(Duration::from_secs(5));
}

#[test]
fn passthrough_keeps_streams_apart_and_byte_exact() {
    let home = tempfile::tempdir().unwrap();
    let (out_path, err_path) = (home.path().join("out"), home.path().join("err"));
    let script =
        r#"printf 'first line\n'; printf 'a notice\n' >&2; read x; printf 'got:%s\n' "$x"; exit 3"#;
    let mut spec = sh(script, home.path(), &[]);
    spec.size = [40, 10];
    let mut h = Passthrough::with_sinks(
        &spec,
        Some(File::create(&out_path).unwrap()),
        Some(File::create(&err_path).unwrap()),
    )
    .unwrap();
    h.type_text("hello\n").unwrap();
    let err = h
        .wait(&|_| false, clock::after(LONG))
        .expect_err("runs to its exit");
    assert!(
        matches!(err, WaitErr::Exited(_, Exit::Code(3))),
        "{}",
        err.code()
    );
    assert_eq!(err.screen().line(0), Some("first line"));
    assert_eq!(err.screen().line(1), Some("got:hello"));
    assert_eq!(h.stderr_screen().line(0), Some("a notice"));
    assert_eq!(h.liveness(), Liveness::Exited(Exit::Code(3)));
    let pid = h.process().pid();
    Box::new(h).stop(Duration::from_secs(1));
    assert_eq!(state(pid), None);
    assert_eq!(
        std::fs::read(&out_path).unwrap(),
        b"first line\ngot:hello\n"
    );
    assert_eq!(std::fs::read(&err_path).unwrap(), b"a notice\n");
}

#[test]
fn passthrough_stop_kills_its_group() {
    let home = tempfile::tempdir().unwrap();
    let pidfile = home.path().join("bg.pid");
    let script = r#"sleep 600 & echo $! > "$PIDFILE"; echo started; wait"#;
    let mut h = Passthrough::with_sinks(
        &sh(script, home.path(), &[("PIDFILE", &pidfile)]),
        None,
        None,
    )
    .unwrap();
    h.wait(&|s| s.text().contains("started"), clock::after(LONG))
        .unwrap();
    let background: u32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let pid = h.process().pid();
    Box::new(h).stop(Duration::from_secs(5));
    assert_eq!(state(pid), None);
    eventually("the background sleep to die", || dead(background));
}
