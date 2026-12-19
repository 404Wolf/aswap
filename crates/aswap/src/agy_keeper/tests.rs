use super::*;
use crate::usage::Window;
use serde_json::json;
use std::collections::VecDeque;

/// A synthetic noon, 2031-03-10T12:00:00Z.
const AT: u64 = 1_930_910_400;
const HOST: &str = "synthetic-host";
const MACHINE: &str = "0123456789abcdef0123456789abcdef";

fn settings(mode: KeepWeekly) -> Settings {
    Settings {
        mode,
        host: Some(HOST.into()),
        machine_id: Some(MACHINE.into()),
        model: MODEL.into(),
    }
}
fn machine(hostname: &str, machine_id: &str) -> Machine {
    Machine {
        hostname: hostname.into(),
        machine_id: machine_id.into(),
    }
}
fn here() -> Machine {
    machine(HOST, MACHINE)
}
fn usage(reset: Option<u64>) -> Usage {
    Usage {
        windows: vec![
            Window {
                name: WEEKLY.into(),
                used_percent: 0.0,
                resets_at: reset,
                duration_minutes: Some(10080),
                codex_slot: None,
            },
            Window {
                name: "3p-weekly".into(),
                used_percent: 0.0,
                resets_at: Some(0),
                duration_minutes: Some(10080),
                codex_slot: None,
            },
        ],
        ..Default::default()
    }
}
fn candidate(label: &str, key: &str) -> Candidate {
    Candidate {
        label: label.into(),
        key: Some(key.into()),
        sessions: 0,
        access: Access::Live,
        cache: Cached::default(),
    }
}

#[derive(Default)]
struct Fake {
    probes: BTreeMap<String, VecDeque<std::result::Result<Usage, String>>>,
    probed: Vec<String>,
    sent: Vec<(String, String)>,
    send_result: Option<Sent>,
    renewable: bool,
    renewed: Vec<String>,
    saved: Vec<Ledger>,
    /// The ledger saved last when each prompt was sent.
    saved_at_send: Vec<Ledger>,
    pauses: Vec<Duration>,
    /// What a re-read of the settings returns: `current` (default: on),
    /// or from the nth re-read on, the changed settings.
    current: Option<Settings>,
    change_at: Option<(usize, Settings)>,
    rereads: usize,
}
impl Fake {
    fn probe_returns(
        mut self,
        label: &str,
        results: Vec<std::result::Result<Usage, String>>,
    ) -> Self {
        self.probes.insert(label.into(), results.into());
        self
    }
    fn calls(&self) -> usize {
        self.probed.len() + self.sent.len() + self.renewed.len()
    }
}
fn ok_send() -> Sent {
    Sent {
        started: true,
        timed_out: false,
        exit_status: Some(0),
        stdout_bytes: 42,
        stderr_bytes: 0,
        money: false,
    }
}
impl Port for Fake {
    fn renew(&mut self, label: &str) -> bool {
        self.renewed.push(label.into());
        self.renewable
    }
    fn probe(&mut self, label: &str) -> std::result::Result<Usage, String> {
        self.probed.push(label.into());
        self.probes
            .get_mut(label)
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| Err("no synthetic reading".into()))
    }
    fn send(&mut self, label: &str, model: &str) -> Sent {
        self.sent.push((label.into(), model.into()));
        self.saved_at_send
            .push(self.saved.last().cloned().unwrap_or_default());
        self.send_result.clone().unwrap_or_else(ok_send)
    }
    fn save(&mut self, ledger: &Ledger) -> Result<()> {
        self.saved.push(ledger.clone());
        Ok(())
    }
    fn pause(&mut self, duration: Duration) {
        self.pauses.push(duration);
    }
    fn settings(&mut self) -> Result<Settings> {
        self.rereads += 1;
        Ok(match &self.change_at {
            Some((n, changed)) if self.rereads >= *n => changed.clone(),
            _ => self
                .current
                .clone()
                .unwrap_or_else(|| settings(KeepWeekly::On)),
        })
    }
}
fn outcome(run: &Run, label: &str) -> Option<Outcome> {
    let Run::Checked { results, .. } = run else {
        panic!("not checked: {run:?}")
    };
    results.iter().find(|r| r.label == label).unwrap().outcome
}
fn skipped(run: &Run, label: &str) -> Option<String> {
    let Run::Checked { results, .. } = run else {
        panic!("not checked: {run:?}")
    };
    results
        .iter()
        .find(|r| r.label == label)
        .unwrap()
        .skipped
        .clone()
}

#[test]
fn only_plain_gemini_flash_models_are_allowed() {
    for model in [
        MODEL,
        "gemini-3.8-flash",
        "gemini-3.5-flash-extra-low",
        "gemini-3.7-flash-high",
        "gemini-3-flash",
        "gemini-3.1-flash-lite",
    ] {
        assert!(valid_model(model), "{model}");
    }
    for model in [
        "",
        "gemini-3.1-pro-high",
        "gemini-4-neon-low",
        "claude-sonnet-5-5-low",
        "gpt-5",
        "gemini-flash-latest",
        "gemini-3.8-flash-tts",
        "gemini-3.1-flash-image-preview",
        "gemini-3..8-flash",
        "Gemini 3.8 Flash (Low)",
        "gemini-3.8-flash-low --settings={}",
    ] {
        assert!(!valid_model(model), "{model}");
    }
}

#[test]
fn an_unstarted_epoch_or_passed_window_is_not_active() {
    assert_eq!(weekly_active(&usage(None), AT), Some(false));
    assert_eq!(weekly_active(&usage(Some(0)), AT), Some(false));
    assert_eq!(weekly_active(&usage(Some(AT)), AT), Some(false));
    assert_eq!(weekly_active(&usage(Some(AT + 1)), AT), Some(true));
    assert_eq!(weekly_active(&Usage::default(), AT), None);
}

#[test]
fn off_or_another_host_reads_and_sends_nothing() {
    for (settings, host) in [
        (settings(KeepWeekly::Off), here()),
        (settings(KeepWeekly::On), machine("other-host", MACHINE)),
        // Another machine that shares the designated host's name.
        (
            settings(KeepWeekly::On),
            machine(HOST, "fedcba9876543210fedcba9876543210"),
        ),
        (settings(KeepWeekly::On), machine(HOST, "")),
        (
            Settings {
                host: None,
                ..settings(KeepWeekly::On)
            },
            here(),
        ),
        (
            Settings {
                machine_id: None,
                ..settings(KeepWeekly::On)
            },
            here(),
        ),
    ] {
        let mut fake = Fake::default().probe_returns("a", vec![Ok(usage(None))]);
        let mut ledger = Ledger::default();
        let run = step(
            &mut fake,
            &settings,
            &host,
            vec![candidate("a", "k1")],
            &mut ledger,
            AT,
        )
        .unwrap();
        assert!(
            matches!(run, Run::Off | Run::NotDesignated { .. }),
            "{run:?}"
        );
        assert_eq!(fake.calls(), 0);
        assert!(fake.saved.is_empty());
        assert_eq!(ledger, Ledger::default());
    }
}

#[test]
fn an_account_without_a_weekly_window_gets_one_prompt_recorded_first() {
    let after = AT + 7 * 86_400;
    let mut fake =
        Fake::default().probe_returns("a", vec![Ok(usage(Some(0))), Ok(usage(Some(after)))]);
    let mut ledger = Ledger::default();
    let run = step(
        &mut fake,
        &settings(KeepWeekly::On),
        &here(),
        vec![candidate("a", "k1")],
        &mut ledger,
        AT,
    )
    .unwrap();
    assert_eq!(outcome(&run, "a"), Some(Outcome::Sent));
    assert_eq!(fake.sent, vec![("a".to_owned(), MODEL.to_owned())]);
    // The attempt and the day were saved before the prompt went out.
    let before = &fake.saved_at_send[0].accounts["k1"];
    assert_eq!(before.day.as_deref(), Some("2031-03-10"));
    assert_eq!(
        before.last.as_ref().unwrap().outcome,
        Some(Outcome::Pending)
    );
    let last = ledger.accounts["k1"].last.clone().unwrap();
    assert_eq!(
        last,
        Record {
            at: AT,
            label: "a".into(),
            outcome: Some(Outcome::Sent),
            model: Some(MODEL.into()),
            exit_status: Some(0),
            stdout_bytes: Some(42),
            stderr_bytes: Some(0),
            resets_before: None,
            resets_after: Some(after),
        }
    );
    assert_eq!(ledger.history, vec![last]);
}

#[test]
fn a_running_window_gets_no_prompt() {
    // From the stored reading alone: no read at all.
    let mut cached = candidate("cached", "k1");
    cached.cache.usage = usage(Some(AT + 3600));
    // From a fresh read.
    let fresh = candidate("fresh", "k2");
    let mut fake = Fake::default().probe_returns("fresh", vec![Ok(usage(Some(AT + 60)))]);
    let mut ledger = Ledger::default();
    let run = step(
        &mut fake,
        &settings(KeepWeekly::On),
        &here(),
        vec![cached, fresh],
        &mut ledger,
        AT,
    )
    .unwrap();
    assert_eq!(outcome(&run, "cached"), Some(Outcome::WindowActive));
    assert_eq!(outcome(&run, "fresh"), Some(Outcome::WindowActive));
    assert_eq!(fake.probed, vec!["fresh".to_owned()]);
    assert!(fake.sent.is_empty());
    assert_eq!(
        ledger.accounts["k2"].last.as_ref().unwrap().resets_before,
        Some(AT + 60)
    );
}

#[test]
fn aliases_of_one_identity_are_checked_once() {
    let mut stale = candidate("a-stale", "same");
    stale.access = Access::Stale;
    let live = candidate("b-live", "same");
    let mut fake = Fake::default().probe_returns("b-live", vec![Ok(usage(None)), Ok(usage(None))]);
    let mut ledger = Ledger::default();
    let run = step(
        &mut fake,
        &settings(KeepWeekly::On),
        &here(),
        vec![stale, live, candidate("unknown", "x")],
        &mut ledger,
        AT,
    )
    .unwrap();
    // The live login is the one used; its alias is only reported.
    assert_eq!(fake.sent.len(), 1);
    assert_eq!(fake.sent[0].0, "b-live");
    assert!(fake.renewed.is_empty());
    assert_eq!(skipped(&run, "a-stale").as_deref(), Some("alias of b-live"));
    assert_eq!(ledger.accounts.len(), 2);
}

#[test]
fn an_account_naming_no_identity_is_never_sent_to() {
    let mut nameless = candidate("nameless", "");
    nameless.key = None;
    let mut fake = Fake::default().probe_returns("nameless", vec![Ok(usage(None))]);
    let mut ledger = Ledger::default();
    let run = step(
        &mut fake,
        &settings(KeepWeekly::On),
        &here(),
        vec![nameless],
        &mut ledger,
        AT,
    )
    .unwrap();
    assert_eq!(
        skipped(&run, "nameless").as_deref(),
        Some("identity-unknown")
    );
    assert_eq!(fake.calls(), 0);
}

#[test]
fn one_check_per_identity_per_day_and_a_failure_waits_for_tomorrow() {
    let mut fake = Fake {
        send_result: Some(Sent {
            exit_status: Some(1),
            ..ok_send()
        }),
        ..Default::default()
    }
    .probe_returns("a", vec![Ok(usage(None)), Ok(usage(None))]);
    let mut ledger = Ledger::default();
    let on = settings(KeepWeekly::On);
    let run = step(
        &mut fake,
        &on,
        &here(),
        vec![candidate("a", "k1")],
        &mut ledger,
        AT,
    )
    .unwrap();
    assert_eq!(outcome(&run, "a"), Some(Outcome::SendFailed));
    assert_eq!(
        ledger.accounts["k1"].last.as_ref().unwrap().exit_status,
        Some(1)
    );
    let calls = fake.calls();

    // Later the same UTC day: nothing, not even a read.
    for later in [AT + 60, AT + 11 * 3600 + 59 * 60] {
        let run = step(
            &mut fake,
            &on,
            &here(),
            vec![candidate("a", "k1")],
            &mut ledger,
            later,
        )
        .unwrap();
        assert_eq!(skipped(&run, "a").as_deref(), Some("checked today"));
    }
    assert_eq!(fake.calls(), calls);

    // The next UTC day, 20 h or more later, checks again.
    fake.probes
        .insert("a".into(), vec![Ok(usage(None)), Ok(usage(None))].into());
    let run = step(
        &mut fake,
        &on,
        &here(),
        vec![candidate("a", "k1")],
        &mut ledger,
        AT + 86_400,
    )
    .unwrap();
    assert_eq!(outcome(&run, "a"), Some(Outcome::SendFailed));
    assert_eq!(fake.sent.len(), 2);
}

#[test]
fn a_crash_after_the_pending_record_is_not_retried_today() {
    // A run that died mid-prompt left this behind.
    let mut ledger = Ledger::default();
    ledger.accounts.insert(
        "k1".into(),
        Entry {
            day: Some(day(AT)),
            last: Some(Record {
                at: AT,
                label: "a".into(),
                outcome: Some(Outcome::Pending),
                ..Default::default()
            }),
            ..Default::default()
        },
    );
    let mut fake = Fake::default().probe_returns("a", vec![Ok(usage(None))]);
    step(
        &mut fake,
        &settings(KeepWeekly::On),
        &here(),
        vec![candidate("a", "k1")],
        &mut ledger,
        AT + 600,
    )
    .unwrap();
    assert_eq!(fake.calls(), 0);
}

#[test]
fn dry_run_probes_and_logs_but_never_sends() {
    let mut fake = Fake {
        current: Some(settings(KeepWeekly::DryRun)),
        ..Default::default()
    }
    .probe_returns("a", vec![Ok(usage(Some(0)))]);
    let mut ledger = Ledger::default();
    let run = step(
        &mut fake,
        &settings(KeepWeekly::DryRun),
        &here(),
        vec![candidate("a", "k1")],
        &mut ledger,
        AT,
    )
    .unwrap();
    assert_eq!(outcome(&run, "a"), Some(Outcome::WouldSend));
    assert!(fake.sent.is_empty());
    let last = ledger.accounts["k1"].last.as_ref().unwrap();
    assert_eq!(last.model.as_deref(), Some(MODEL));
}

#[test]
fn a_stale_login_is_never_probed_unless_renewed() {
    let mut stale = candidate("a", "k1");
    stale.access = Access::Stale;
    // Its reads back off for the same reason; that is no other backoff.
    stale.cache.failures = 3;
    stale.cache.next_poll_at = AT + 900;
    stale.cache.error = Some("agy-usage-access-stale".into());
    let mut fake = Fake::default().probe_returns("a", vec![Ok(usage(None))]);
    let mut ledger = Ledger::default();
    let run = step(
        &mut fake,
        &settings(KeepWeekly::On),
        &here(),
        vec![stale.clone()],
        &mut ledger,
        AT,
    )
    .unwrap();
    assert_eq!(outcome(&run, "a"), Some(Outcome::AccessStale));
    assert_eq!(fake.renewed, vec!["a".to_owned()]);
    assert!(fake.probed.is_empty() && fake.sent.is_empty());

    let mut fake = Fake {
        renewable: true,
        ..Default::default()
    }
    .probe_returns("a", vec![Ok(usage(None)), Ok(usage(None))]);
    let mut ledger = Ledger::default();
    let run = step(
        &mut fake,
        &settings(KeepWeekly::On),
        &here(),
        vec![stale],
        &mut ledger,
        AT,
    )
    .unwrap();
    assert_eq!(outcome(&run, "a"), Some(Outcome::Sent));
}

#[test]
fn busy_backing_off_limited_or_unusable_accounts_are_left_alone() {
    let mut in_use = candidate("in-use", "k1");
    in_use.sessions = 1;
    let mut backoff = candidate("backoff", "k2");
    backoff.cache.failures = 2;
    backoff.cache.next_poll_at = AT + 300;
    let mut limited = candidate("limited", "k3");
    limited.cache.error = Some("provider-limit".into());
    let mut missing = candidate("missing", "k4");
    missing.access = Access::Missing;
    let failing = candidate("failing", "k5");
    let mut fake = Fake::default().probe_returns("failing", vec![Err("synthetic".into())]);
    let mut ledger = Ledger::default();
    let run = step(
        &mut fake,
        &settings(KeepWeekly::On),
        &here(),
        vec![in_use, backoff, limited, missing, failing],
        &mut ledger,
        AT,
    )
    .unwrap();
    assert_eq!(outcome(&run, "in-use"), Some(Outcome::InUse));
    assert_eq!(outcome(&run, "backoff"), Some(Outcome::Backoff));
    assert_eq!(outcome(&run, "limited"), Some(Outcome::Limited));
    assert_eq!(outcome(&run, "missing"), Some(Outcome::AuthUnavailable));
    assert_eq!(outcome(&run, "failing"), Some(Outcome::ProbeFailed));
    assert_eq!(fake.probed, vec!["failing".to_owned()]);
    assert!(fake.sent.is_empty());
    // All of them are done for today.
    assert!(
        ledger
            .accounts
            .values()
            .all(|e| e.day.as_deref() == Some("2031-03-10"))
    );
}

#[test]
fn prompts_go_one_at_a_time_with_a_pause_between() {
    let mut fake = Fake::default()
        .probe_returns("a", vec![Ok(usage(None)), Ok(usage(None))])
        .probe_returns("b", vec![Ok(usage(None)), Ok(usage(None))])
        .probe_returns("c", vec![Ok(usage(None)), Ok(usage(None))]);
    let mut ledger = Ledger::default();
    step(
        &mut fake,
        &settings(KeepWeekly::On),
        &here(),
        vec![
            candidate("a", "k1"),
            candidate("b", "k2"),
            candidate("c", "k3"),
        ],
        &mut ledger,
        AT,
    )
    .unwrap();
    assert_eq!(fake.sent.len(), 3);
    assert_eq!(fake.pauses, vec![SPACING, SPACING]);
}

#[test]
fn money_in_the_output_refuses_halts_and_stops_the_run() {
    let mut fake = Fake {
        send_result: Some(Sent {
            exit_status: Some(1),
            money: true,
            ..ok_send()
        }),
        ..Default::default()
    }
    .probe_returns("a", vec![Ok(usage(None)), Ok(usage(None))])
    .probe_returns("b", vec![Ok(usage(None)), Ok(usage(None))]);
    let mut ledger = Ledger::default();
    let on = settings(KeepWeekly::On);
    let run = step(
        &mut fake,
        &on,
        &here(),
        vec![candidate("a", "k1"), candidate("b", "k2")],
        &mut ledger,
        AT,
    )
    .unwrap();
    assert_eq!(outcome(&run, "a"), Some(Outcome::Refused));
    assert_eq!(fake.sent.len(), 1);
    assert!(ledger.halted.is_some());
    let run = step(
        &mut fake,
        &on,
        &here(),
        vec![candidate("b", "k2")],
        &mut ledger,
        next_day(AT),
    )
    .unwrap();
    assert!(matches!(run, Run::Halted { .. }));
    assert_eq!(fake.sent.len(), 1);
}

#[test]
fn a_non_flash_model_is_refused_before_anything_runs() {
    let mut fake = Fake::default().probe_returns("a", vec![Ok(usage(None))]);
    let mut ledger = Ledger::default();
    let pro = Settings {
        model: "gemini-3.1-pro-high".into(),
        ..settings(KeepWeekly::On)
    };
    assert!(
        step(
            &mut fake,
            &pro,
            &here(),
            vec![candidate("a", "k1")],
            &mut ledger,
            AT
        )
        .is_err()
    );
    assert_eq!(fake.calls(), 0);
    assert_eq!(ledger, Ledger::default());
}

#[test]
fn a_timeout_or_a_start_failure_is_recorded() {
    for (sent, expected, probes_after) in [
        (
            Sent {
                timed_out: true,
                exit_status: None,
                ..ok_send()
            },
            Outcome::Timeout,
            2,
        ),
        (Sent::default(), Outcome::StartFailed, 1),
    ] {
        let mut fake = Fake {
            send_result: Some(sent),
            ..Default::default()
        }
        .probe_returns("a", vec![Ok(usage(None)), Ok(usage(None))]);
        let mut ledger = Ledger::default();
        let run = step(
            &mut fake,
            &settings(KeepWeekly::On),
            &here(),
            vec![candidate("a", "k1")],
            &mut ledger,
            AT,
        )
        .unwrap();
        assert_eq!(outcome(&run, "a"), Some(expected));
        assert_eq!(fake.probed.len(), probes_after);
    }
}

#[test]
fn money_is_judged_on_failures_and_credit_notices_only() {
    let ok = br#"{"status":"SUCCESS","response":"Hi! What would you like to build? It costs nothing to ask."}"#;
    assert!(!failed_with_money(ok, b"", Some(0)));
    assert!(failed_with_money(
        br#"{"status":"ERROR","error":"Your AI credits balance is too low to continue."}"#,
        b"",
        Some(1)
    ));
    assert!(failed_with_money(
        b"",
        b"upgrade your plan to continue",
        Some(1)
    ));
    assert!(failed_with_money(ok, b"spent 1 AI credits", Some(0)));
    assert!(!failed_with_money(
        b"",
        b"model is out of quota until 4:00 pm",
        Some(1)
    ));
}

fn login(expiry: &str) -> serde_json::Value {
    json!({"token":{"access_token":"synthetic-a","token_type":"Bearer",
        "refresh_token":"synthetic-r","expiry":expiry},
        "auth_method":"consumer","id_token_email":"one@example.com"})
}

#[test]
fn the_prompt_runs_access_only_in_a_throwaway_root_with_credits_off() {
    let profile = tempfile::tempdir().unwrap();
    let login_path = profile.path().join(crate::agy::AUTH_FILE);
    store::json_write(&login_path, &login("2099-01-01T00:00:00Z")).unwrap();
    let sent = send_prompt(profile.path(), MODEL, AT, |root| {
        let mut command = Command::new("sh");
        command.args([
            "-eu",
            "-c",
            r#"
            root=$1; shift
            test "$HOME/.gemini" = "$root"
            test -z "${GEMINI_API_KEY-}"
            test -z "${DBUS_SESSION_BUS_ADDRESS-}"
            test "$AGY_CLI_DISABLE_AUTO_UPDATE" = true
            auth="$root/antigravity-cli/antigravity-oauth-token"
            grep -q '"access_token": "synthetic-a"' "$auth"
            if grep -q refresh_token "$auth"; then exit 3; fi
            grep -q '"useG1Credits": false' "$root/antigravity-cli/settings.json"
            test "$*" = '--settings {"useG1Credits":false} --model=gemini-3.8-flash-low --output-format=json --print-timeout=60s -p hi'
            printf '{"status":"SUCCESS"}'
            "#,
            "agy-test",
        ]);
        command.arg(root);
        command
    });
    assert_eq!(
        sent,
        Sent {
            started: true,
            timed_out: false,
            exit_status: Some(0),
            stdout_bytes: 20,
            stderr_bytes: 0,
            money: false,
        }
    );
    // The profile's login is untouched.
    assert_eq!(
        store::json_read::<serde_json::Value>(&login_path).unwrap(),
        login("2099-01-01T00:00:00Z")
    );
}

#[test]
fn a_prompt_never_starts_with_aged_out_access_or_a_bad_model() {
    let profile = tempfile::tempdir().unwrap();
    store::json_write(
        &profile.path().join(crate::agy::AUTH_FILE),
        &login("2031-03-10T12:05:00Z"),
    )
    .unwrap();
    let never = |_: &Path| -> Command { panic!("must not start agy") };
    assert_eq!(
        send_prompt(profile.path(), MODEL, AT, never),
        Sent::default()
    );
    store::json_write(
        &profile.path().join(crate::agy::AUTH_FILE),
        &login("2099-01-01T00:00:00Z"),
    )
    .unwrap();
    assert_eq!(
        send_prompt(profile.path(), "gemini-3.1-pro-high", AT, never),
        Sent::default()
    );
}

#[test]
fn a_hung_prompt_is_killed_at_the_deadline() {
    let root = tempfile::tempdir().unwrap();
    let started = Instant::now();
    let sent = run_bounded(
        Command::new("sh").args(["-c", "sleep 30"]),
        root.path(),
        Duration::from_millis(300),
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(sent.started && sent.timed_out);
    assert_eq!(sent.exit_status, None);
}

#[test]
fn one_keeper_at_a_time() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path().join("store")).unwrap();
    let first = exclusive(&store).unwrap();
    assert!(first.is_some());
    assert!(exclusive(&store).unwrap().is_none());
    drop(first);
    assert!(exclusive(&store).unwrap().is_some());
    // Released though a forked child shares the open file (a copy of the
    // descriptor stands in for it).
    let held = exclusive(&store).unwrap().unwrap();
    let inherited = held.0.try_clone().unwrap();
    drop(held);
    assert!(exclusive(&store).unwrap().is_some());
    drop(inherited);
}

#[test]
fn turning_off_clears_a_halt_and_other_providers_are_refused() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path().join("store")).unwrap();
    let mut halted = Ledger {
        halted: Some("synthetic".into()),
        ..Default::default()
    };
    store::json_write(&ledger_path(&store), &halted).unwrap();
    let mut auto = Auto::default();
    set_mode(&store, Provider::Agy, &mut auto, KeepWeekly::On).unwrap();
    assert_eq!(load(&store).unwrap(), halted);
    set_mode(&store, Provider::Agy, &mut auto, KeepWeekly::Off).unwrap();
    halted.halted = None;
    assert_eq!(load(&store).unwrap(), halted);
    assert!(set_mode(&store, Provider::Codex, &mut auto, KeepWeekly::On).is_err());
}

#[test]
fn status_shows_the_last_result_and_the_next_check() {
    let summary = json!({
        "mode": "dry-run", "host": "host-a", "model": MODEL, "halted": null,
        "accounts": [
            {"label": "a", "next_check_at": next_day(AT), "last": {"at": AT, "label": "a",
             "outcome": "would-send", "model": MODEL}},
            {"label": "b", "next_check_at": AT, "last": null},
        ]
    });
    assert_eq!(
        status_lines(&summary, AT),
        vec![
            format!("agy keep-weekly dry-run · host host-a · model {MODEL}"),
            "  a: 2031-03-10 12:00Z would-send · next check 2031-03-11 00:00Z".to_owned(),
            "  b: never checked · next check: next run".to_owned(),
        ]
    );
    let off = json!({"mode": "off", "accounts": [{"label": "a", "last": null}], "halted": null});
    assert!(status_lines(&off, AT).is_empty());
}

#[test]
fn the_default_settings_keep_state_unchanged() {
    let auto = Auto::default();
    let value = serde_json::to_value(&auto).unwrap();
    assert!(value.get("keep_weekly").is_none());
    assert!(value.get("keep_weekly_host").is_none());
    assert_eq!(Settings::from_auto(&auto).mode, KeepWeekly::Off);
    assert_eq!(Settings::from_auto(&auto).model, MODEL);
}

#[test]
fn settings_changed_mid_run_stop_the_run() {
    let changes = [
        settings(KeepWeekly::Off),
        settings(KeepWeekly::DryRun),
        Settings {
            host: Some("other-host".into()),
            ..settings(KeepWeekly::On)
        },
        Settings {
            machine_id: None,
            ..settings(KeepWeekly::On)
        },
        Settings {
            model: "gemini-3.7-flash-low".into(),
            ..settings(KeepWeekly::On)
        },
    ];
    let accounts = || {
        vec![
            candidate("a", "k1"),
            candidate("b", "k2"),
            candidate("c", "k3"),
        ]
    };
    let fake = |change_at: usize, changed: &Settings| {
        Fake {
            change_at: Some((change_at, changed.clone())),
            ..Default::default()
        }
        .probe_returns("a", vec![Ok(usage(None)), Ok(usage(Some(AT + 9)))])
        .probe_returns("b", vec![Ok(usage(None))])
        .probe_returns("c", vec![Ok(usage(None))])
    };
    for changed in changes {
        // Re-reads: a before its read (1) and its prompt (2), b before its
        // read (3). Changed before b's read: b is neither read nor sent to.
        let mut before_read = fake(3, &changed);
        let mut ledger = Ledger::default();
        let on = settings(KeepWeekly::On);
        let run = step(&mut before_read, &on, &here(), accounts(), &mut ledger, AT).unwrap();
        assert_eq!(outcome(&run, "a"), Some(Outcome::Sent), "{changed:?}");
        assert_eq!(outcome(&run, "b"), Some(Outcome::SettingsChanged));
        assert_eq!(before_read.sent.len(), 1);
        assert_eq!(before_read.probed, ["a", "a"]);
        assert!(!ledger.accounts.contains_key("k3"));
        assert_eq!(before_read.rereads, 3);

        // Changed between a's read and its prompt: nothing is sent.
        let mut before_send = fake(2, &changed);
        let mut ledger = Ledger::default();
        let run = step(&mut before_send, &on, &here(), accounts(), &mut ledger, AT).unwrap();
        assert_eq!(outcome(&run, "a"), Some(Outcome::SettingsChanged));
        assert!(before_send.sent.is_empty(), "{changed:?}");
        assert_eq!(before_send.probed, ["a"]);
        assert_eq!(ledger.accounts.len(), 1);
    }
}

#[test]
fn a_failed_read_after_a_prompt_is_unverified_and_checked_again() {
    let mut fake = Fake::default().probe_returns(
        "a",
        vec![
            Ok(usage(None)),
            Err("synthetic".into()),
            Ok(usage(Some(AT + 7 * 86_400))),
        ],
    );
    let mut ledger = Ledger::default();
    let on = settings(KeepWeekly::On);
    let run = step(
        &mut fake,
        &on,
        &here(),
        vec![candidate("a", "k1")],
        &mut ledger,
        AT,
    )
    .unwrap();
    assert_eq!(outcome(&run, "a"), Some(Outcome::Unverified));
    assert!(!ledger.accounts["k1"].gave_up);
    assert_eq!(
        ledger.accounts["k1"].last.as_ref().unwrap().exit_status,
        Some(0)
    );
    // The next eligible day reads it again (and finds the window).
    let run = step(
        &mut fake,
        &on,
        &here(),
        vec![candidate("a", "k1")],
        &mut ledger,
        AT + 86_400,
    )
    .unwrap();
    assert_eq!(outcome(&run, "a"), Some(Outcome::WindowActive));
    assert_eq!(fake.sent.len(), 1);
}

#[test]
fn the_machine_id_file_wins_and_a_fallback_must_be_valid() {
    let t = tempfile::tempdir().unwrap();
    let hostname = t.path().join("hostname");
    let file = t.path().join("machine-id");
    let missing = t.path().join("missing");
    std::fs::write(&hostname, "host-a\n").unwrap();
    std::fs::write(&file, "0123456789ABCDEF0123456789abcdef\n").unwrap();
    let other = Some("fedcba9876543210fedcba9876543210".to_owned());
    // The file wins over ASWAP_MACHINE_ID.
    assert_eq!(
        Machine::read(&hostname, &file, other.clone()),
        machine("host-a", "0123456789abcdef0123456789abcdef")
    );
    // Without the file, a valid fallback names the machine.
    assert_eq!(
        Machine::read(&hostname, &missing, other.clone()).machine_id,
        "fedcba9876543210fedcba9876543210"
    );
    // An empty file counts as missing.
    std::fs::write(&file, "\n").unwrap();
    assert_eq!(
        Machine::read(&hostname, &file, other).machine_id,
        "fedcba9876543210fedcba9876543210"
    );
    // An invalid fallback, or none, leaves the id empty, which designates
    // nothing.
    for fallback in [
        None,
        Some("".into()),
        Some("host-a".into()),
        Some("0123".into()),
        Some("g123456789abcdef0123456789abcdef".into()),
    ] {
        let here = Machine::read(&hostname, &missing, fallback.clone());
        assert_eq!(here.machine_id, "", "{fallback:?}");
        let empty = Settings {
            machine_id: Some(String::new()),
            ..settings(KeepWeekly::On)
        };
        assert!(!here.designated(&empty));
        assert!(!here.designated(&settings(KeepWeekly::On)));
    }
}

#[test]
fn a_prompt_that_starts_no_window_gives_up_on_the_account_until_off() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path().join("store")).unwrap();
    // The prompt succeeds, but the weekly window still hasn't started.
    let mut fake = Fake::default().probe_returns("a", vec![Ok(usage(None)), Ok(usage(Some(0)))]);
    let mut ledger = Ledger::default();
    let on = settings(KeepWeekly::On);
    let run = step(
        &mut fake,
        &on,
        &here(),
        vec![candidate("a", "k1")],
        &mut ledger,
        AT,
    )
    .unwrap();
    assert_eq!(outcome(&run, "a"), Some(Outcome::Sent));
    assert!(ledger.accounts["k1"].gave_up);

    // Days later: no read, no prompt.
    let later = AT + 3 * 86_400;
    let run = step(
        &mut fake,
        &on,
        &here(),
        vec![candidate("a", "k1")],
        &mut ledger,
        later,
    )
    .unwrap();
    assert_eq!(outcome(&run, "a"), Some(Outcome::NoWindowAfterSend));
    assert_eq!(fake.sent.len(), 1);
    assert_eq!(fake.probed.len(), 2);

    // `keep-weekly off` clears it.
    store::json_write(&ledger_path(&store), &ledger).unwrap();
    let mut auto = Auto::default();
    set_mode(&store, Provider::Agy, &mut auto, KeepWeekly::Off).unwrap();
    assert!(!load(&store).unwrap().accounts["k1"].gave_up);

    // A prompt whose window did appear is no reason to give up.
    let mut fake =
        Fake::default().probe_returns("a", vec![Ok(usage(None)), Ok(usage(Some(AT + 60)))]);
    let mut ledger = Ledger::default();
    step(
        &mut fake,
        &on,
        &here(),
        vec![candidate("a", "k1")],
        &mut ledger,
        AT,
    )
    .unwrap();
    assert!(!ledger.accounts["k1"].gave_up);
}

#[test]
fn checks_of_one_identity_are_at_least_20_hours_apart() {
    let late = AT + 11 * 3600 + 30 * 60; // 23:30 UTC
    let mut fake =
        Fake::default().probe_returns("a", vec![Err("synthetic".into()), Err("synthetic".into())]);
    let mut ledger = Ledger::default();
    let on = settings(KeepWeekly::On);
    step(
        &mut fake,
        &on,
        &here(),
        vec![candidate("a", "k1")],
        &mut ledger,
        late,
    )
    .unwrap();
    assert_eq!(fake.probed.len(), 1);
    // The next UTC day, an hour later: still too soon.
    let run = step(
        &mut fake,
        &on,
        &here(),
        vec![candidate("a", "k1")],
        &mut ledger,
        late + 3600,
    )
    .unwrap();
    assert_eq!(skipped(&run, "a").as_deref(), Some("checked within 20 h"));
    assert_eq!(fake.probed.len(), 1);
    // 20 hours after the last check: checked again.
    step(
        &mut fake,
        &on,
        &here(),
        vec![candidate("a", "k1")],
        &mut ledger,
        late + MIN_GAP,
    )
    .unwrap();
    assert_eq!(fake.probed.len(), 2);
}

#[test]
fn a_deadline_kills_what_the_prompt_started_too() {
    // The deadline has to pass after the prompt started its background
    // child, and only the prompt knows when that was: under load a short
    // deadline can fire before the shell got that far. The pid file appears
    // atomically (written, then renamed), so a run without it was killed
    // before the child's pid was known; it is retried with a doubled
    // deadline instead of being judged on a child that never ran. The
    // child sleeps far longer than any deadline or wait here, so only the
    // kill can end it in time.
    let root = tempfile::tempdir().unwrap();
    let pid_file = root.path().join("grandchild");
    let started = Instant::now();
    let mut deadline = Duration::from_millis(500);
    let pid = loop {
        let sent = run_bounded(
            Command::new("sh").args([
                "-c",
                "sleep 3600 & echo $! > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; wait",
                "sh",
                pid_file.to_str().unwrap(),
            ]),
            root.path(),
            deadline,
        );
        assert!(sent.timed_out);
        if let Ok(pid) = std::fs::read_to_string(&pid_file) {
            break pid.trim().to_owned();
        }
        assert!(
            deadline < Duration::from_secs(16),
            "the prompt never started its background child"
        );
        deadline *= 2;
    };
    // Gone, or a zombie waiting for its new parent to reap it.
    let alive = || {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| stat.rsplit(") ").next().map(|rest| !rest.starts_with('Z')))
            .unwrap_or(false)
    };
    // SIGKILL is already sent; only its delivery is waited for.
    let end = Instant::now() + Duration::from_secs(30);
    while alive() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !alive(),
        "the prompt's background child outlived the deadline"
    );
    // Gone long before its own sleep could have ended: it was killed.
    assert!(started.elapsed() < Duration::from_secs(600));
}

#[test]
fn the_prompt_dies_with_the_aswap_that_started_it() {
    // PR_SET_PDEATHSIG fires when the spawning thread ends, which stands
    // in here for aswap itself being killed.
    // The child is reaped below with waitpid, once it has died.
    #[allow(clippy::zombie_processes)]
    let pid = std::thread::spawn(|| {
        let child = guarded(Command::new("sleep").arg("30")).spawn().unwrap();
        child.id()
    })
    .join()
    .unwrap();
    let alive = || {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| stat.rsplit(") ").next().map(|rest| !rest.starts_with('Z')))
            .unwrap_or(false)
    };
    let end = Instant::now() + Duration::from_secs(5);
    while alive() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!alive(), "the prompt outlived the process that started it");
    // Reap it.
    // SAFETY: waits for our own child by pid.
    unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), 0) };
}
