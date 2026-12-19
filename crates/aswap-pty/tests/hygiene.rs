//! Process hygiene against fake-tui (spec §14 tier 3): process-group kill,
//! no zombies, PDEATHSIG, and fork and exec on one thread.
mod common;

use aswap_pty::{Exit, Harness, Liveness, PtyError, PtyHarness, driver, harness_kind, process};
use common::*;
use std::{sync::mpsc, thread, time::Duration};

#[test]
fn stop_kills_the_whole_process_group_and_leaves_no_zombie() {
    let home = tempfile::tempdir().unwrap();
    let pidfile = home.path().join("background.pid");
    // A descendant in the provider's group, then the provider itself.
    let script = r#"sleep 600 & echo $! > "$PIDFILE"; exec "$FAKE""#;
    let fake_bin = aswap_testkit::fake_tui_bin();
    let scenario = data("dialogs.toml");
    let mut spec = sh(
        script,
        home.path(),
        &[
            ("PIDFILE", &pidfile),
            ("FAKE", &fake_bin),
            ("FAKE_TUI_SCENARIO", &scenario),
            ("FAKE_TUI_HOME", home.path()),
        ],
    );
    spec.size = [80, 24];
    let mut h = PtyHarness::headless(&spec).unwrap();
    driver::start(&mut h, &manifest().harness).expect("ready");
    let pid = h.process().pid();
    let pgid = h.process().pgid();
    let background: u32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(!dead(background));
    assert!(process::group_alive(pgid));

    Box::new(h).stop(Duration::from_secs(5));
    // The leader was reaped by stop: no zombie of ours.
    assert_eq!(state(pid), None, "leader reaped");
    // SAFETY: waitpid on a PID with WNOHANG only queries.
    let rc = unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), libc::WNOHANG) };
    assert_eq!(rc, -1, "nothing left to reap");
    // The descendant died with the group (its zombie belongs to init).
    eventually("the group to be gone", || {
        dead(background) && !process::group_alive(pgid)
    });
}

#[test]
fn liveness_never_reaps_an_exited_leader() {
    let home = tempfile::tempdir().unwrap();
    let mut h = PtyHarness::headless(&fake(&data("dialogs.toml"), home.path())).unwrap();
    driver::start(&mut h, &manifest().harness).unwrap();
    let pid = h.process().pid();
    h.type_text("/quit\r").unwrap();
    eventually("the exit", || h.liveness() != Liveness::Running);
    assert_eq!(h.liveness(), Liveness::Exited(Exit::Code(0)));
    // Still a zombie: its PID and group stay reserved until stop.
    assert_eq!(state(pid), Some('Z'));
    assert_eq!(
        h.liveness(),
        Liveness::Exited(Exit::Code(0)),
        "probe repeats"
    );
    Box::new(h).stop(Duration::from_secs(1));
    assert_eq!(state(pid), None);
}

#[test]
fn dropping_a_harness_kills_and_reaps_too() {
    let home = tempfile::tempdir().unwrap();
    let h = PtyHarness::headless(&fake(&data("dialogs.toml"), home.path())).unwrap();
    let pid = h.process().pid();
    drop(h);
    assert_eq!(state(pid), None);
}

/// The wrong use: a helper thread forks the provider and hands the harness
/// (which is `Send`) to another thread, then exits. `PR_SET_PDEATHSIG`
/// fires when the *forking thread* dies, so the provider is killed.
#[test]
fn a_provider_forked_by_a_thread_that_exits_dies_with_it() {
    let home = tempfile::tempdir().unwrap();
    let spec = fake(&data("dialogs.toml"), home.path());
    let (tx, rx) = mpsc::channel::<Box<dyn Harness>>();
    let helper = thread::spawn(move || {
        let mut h = harness_kind("tui-pty").unwrap().launch(&spec).unwrap();
        driver::start(h.as_mut(), &manifest().harness).expect("ready");
        tx.send(h).unwrap();
    });
    let mut h = rx.recv().unwrap();
    helper.join().unwrap();
    eventually("PDEATHSIG", || h.liveness() != Liveness::Running);
    assert_eq!(h.liveness(), Liveness::Exited(Exit::Signal(libc::SIGKILL)));
    // And nothing that needs the forking thread (handoff) is allowed.
    assert_eq!(h.freeze().err(), Some(PtyError::NotForkThread));
    h.stop(Duration::from_secs(1));
}

/// The right use: the loop thread forks the provider and keeps the handle;
/// helper threads come and go and the provider lives on.
#[test]
fn a_provider_forked_by_the_loop_thread_outlives_helper_threads() {
    let home = tempfile::tempdir().unwrap();
    let m = manifest();
    let mut h = PtyHarness::headless(&fake(&data("dialogs.toml"), home.path())).unwrap();
    driver::start(&mut h, &m.harness).unwrap();
    assert!(h.process().fork_thread().is_current());
    for _ in 0..4 {
        thread::spawn(thread::yield_now).join().unwrap();
    }
    // A helper that itself forks and exits does not touch our provider.
    let other = home.path().join("other");
    std::fs::create_dir(&other).unwrap();
    let spec = fake(&data("dialogs.toml"), &other);
    thread::spawn(move || drop(PtyHarness::headless(&spec).unwrap()))
        .join()
        .unwrap();
    assert_eq!(h.liveness(), Liveness::Running);
    assert!(h.process().fork_thread().is_alive());
    let usage = driver::read_usage(&mut h, &m).expect("still answers");
    assert!(usage.text().contains("Current week"));
    assert_eq!(h.liveness(), Liveness::Running);
    // Handoff is checked for the thread first, then unsupported until P12.
    assert_eq!(h.freeze().err(), Some(PtyError::Unsupported));
    Box::new(h).stop(Duration::from_secs(5));
}

#[test]
fn handoff_off_the_forking_thread_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let mut h = PtyHarness::headless(&fake(&data("dialogs.toml"), home.path())).unwrap();
    let elsewhere = thread::scope(|s| s.spawn(|| h.freeze().err()).join().unwrap());
    assert_eq!(elsewhere, Some(PtyError::NotForkThread));
    assert_eq!(h.process().require_fork_thread(), Ok(()));
    // Borrowed by a scoped thread, still forked here: still running.
    assert_eq!(h.liveness(), Liveness::Running);
    Box::new(h).stop(Duration::from_secs(5));
}
