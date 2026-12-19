//! Harness lifecycle against fake-tui (spec §14 tier 3): dialogs, ready,
//! login required, usage reads, wedges, exits.
mod common;

use aswap_pty::{
    Exit, Harness, Liveness, WaitErr, clock,
    driver::{self, DriveErr, Wedge},
    harness_kind,
};
use common::*;
use std::time::Duration;

fn launch(scenario: &std::path::Path, home: &std::path::Path) -> Box<dyn Harness> {
    harness_kind(&manifest().harness.kind)
        .unwrap()
        .launch(&fake(scenario, home))
        .expect("launch fake-tui")
}

#[test]
fn start_answers_dialogs_then_reads_usage_and_dismisses() {
    let home = tempfile::tempdir().unwrap();
    let m = manifest();
    let mut h = launch(&data("dialogs.toml"), home.path());

    let ready = driver::start(h.as_mut(), &m.harness).expect("ready");
    assert!(ready.text().contains("Synthetic TUI"));
    assert!(
        !ready.text().contains("Pick a theme"),
        "a dialog is not ready"
    );

    let usage = driver::read_usage(h.as_mut(), &m).expect("usage screen");
    assert!(usage.text().contains("Current week   42% used"));
    // Dismissed: back at the prompt.
    let idle = h
        .wait(
            &|s| driver::any(s, &m.harness.ready.any) && !s.text().contains("Usage"),
            clock::after(LONG),
        )
        .expect("idle again");
    assert!(idle.text().contains("Synthetic TUI"));
    // Exactly the dialog keys, the steps and the dismiss key, in order.
    assert_eq!(input_log(home.path()), "\r\x1b[B\r/usage\r\x1b");
    assert_eq!(h.liveness(), Liveness::Running);
    h.stop(Duration::from_secs(5));
}

#[test]
fn a_login_screen_is_login_required_not_ready() {
    let home = tempfile::tempdir().unwrap();
    let m = manifest();
    let mut h = launch(&data("login.toml"), home.path());
    // The login screen also shows a prompt-like line: login wins.
    let err = driver::start(h.as_mut(), &m.harness).unwrap_err();
    assert_eq!(err.code(), "login-required");
    assert!(matches!(err, DriveErr::LoginRequired(_)));
    h.stop(Duration::from_secs(5));
}

#[test]
fn a_login_screen_during_a_read_ends_it() {
    let home = tempfile::tempdir().unwrap();
    let m = manifest();
    let mut h = launch(&data("dialogs.toml"), home.path());
    driver::start(h.as_mut(), &m.harness).unwrap();
    let steps: Vec<aswap_core::manifest::Step> = vec![
        aswap_core::manifest::Step::Type("/relogin\r".into()),
        m.usage.steps[2].clone(),
    ];
    let err = driver::read(h.as_mut(), &steps, &[], &m.harness.login_required).unwrap_err();
    assert!(matches!(err, DriveErr::LoginRequired(_)), "{}", err.code());
    h.stop(Duration::from_secs(5));
}

#[test]
fn an_unknown_modal_wedges_at_the_ready_timeout() {
    let home = tempfile::tempdir().unwrap();
    let mut m = manifest();
    m.harness.ready.timeout_s = 1;
    let mut h = launch(&data("modal.toml"), home.path());
    let err = driver::start(h.as_mut(), &m.harness).unwrap_err();
    assert_eq!(
        err,
        DriveErr::Wedged(err.screen().clone(), Wedge::ReadyTimeout)
    );
    assert!(err.screen().text().contains("Something new happened"));
    assert!(input_log(home.path()).is_empty(), "nothing typed into it");
    h.stop(Duration::from_secs(5));
}

#[test]
fn a_dialog_that_ignores_its_keys_is_stuck() {
    let home = tempfile::tempdir().unwrap();
    let mut m = manifest();
    m.harness.ready.timeout_s = 1;
    let mut h = launch(&data("stuck-dialog.toml"), home.path());
    let err = driver::start(h.as_mut(), &m.harness).unwrap_err();
    assert_eq!(err.code(), "dialog-stuck");
    assert_eq!(input_log(home.path()), "\r", "answered once");
    h.stop(Duration::from_secs(5));
}

#[test]
fn a_wedged_tui_times_out_its_step_and_is_killed() {
    let home = tempfile::tempdir().unwrap();
    let mut m = manifest();
    for step in &mut m.usage.steps {
        if let aswap_core::manifest::Step::Wait { timeout_s, .. } = step {
            *timeout_s = 1;
        }
    }
    // The testkit's wedge: ready, then no reads, no output, SIGTERM ignored.
    let mut h = launch(&aswap_testkit::scenario_path("wedge"), home.path());
    driver::start(h.as_mut(), &m.harness).expect("ready before it wedges");
    h.wait(&|s| s.text().contains("wedged"), clock::after(LONG))
        .expect("wedged screen");
    let err = driver::read_usage(h.as_mut(), &m).unwrap_err();
    assert_eq!(
        err,
        DriveErr::Wedged(err.screen().clone(), Wedge::StepTimeout { index: 2 })
    );
    assert_eq!(h.liveness(), Liveness::Running);
    // SIGTERM is ignored: stop escalates to SIGKILL after the grace.
    h.stop(Duration::from_millis(200));
}

#[test]
fn an_exit_is_seen_without_reaping_until_stop() {
    let home = tempfile::tempdir().unwrap();
    let m = manifest();
    let mut h = launch(&data("dialogs.toml"), home.path());
    driver::start(h.as_mut(), &m.harness).unwrap();
    h.type_text("/quit\r").unwrap();
    let err = h.wait(&|_| false, clock::after(LONG)).unwrap_err();
    assert!(
        matches!(err, WaitErr::Exited(_, Exit::Code(0))),
        "{}",
        err.code()
    );
    assert_eq!(h.liveness(), Liveness::Exited(Exit::Code(0)));
    h.stop(Duration::from_secs(1));
}

#[test]
fn a_failed_start_is_a_fixed_code() {
    let home = tempfile::tempdir().unwrap();
    let mut spec = fake(&data("dialogs.toml"), home.path());
    spec.program = home.path().join("missing-binary");
    let err = harness_kind("tui-pty")
        .unwrap()
        .launch(&spec)
        .err()
        .unwrap();
    assert_eq!(err.to_string(), "spawn-failed");
}
