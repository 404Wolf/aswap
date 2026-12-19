use super::*;

const FAKE: &str = include_str!("testdata/fake.toml");
const FAKE_FLAG: &str = include_str!("testdata/fake-flag.toml");

fn edited(base: &str, from: &str, to: &str) -> String {
    assert!(base.contains(from), "test edit {from:?} not in manifest");
    base.replacen(from, to, 1)
}
fn invalid_field(text: &str) -> String {
    match Manifest::parse(text) {
        Err(ManifestError::Invalid { field, .. }) => field,
        other => panic!("expected an invalid field, got {other:?}"),
    }
}
fn parse_error(text: &str) -> String {
    match Manifest::parse(text) {
        Err(ManifestError::Parse(message)) => message,
        other => panic!("expected a parse error, got {other:?}"),
    }
}

#[test]
fn the_synthetic_manifests_parse_with_every_section() {
    let m = Manifest::parse(FAKE).unwrap();
    assert_eq!(m.kind.id.as_str(), "fake");
    assert_eq!(m.kind.binary_env, "ASWAP_FAKE_BIN");
    assert_eq!(m.home.env.as_deref(), Some("FAKE_CONFIG_DIR"));
    assert_eq!(m.home.shared, Shared::Rest);
    let config = m.home.account_config.as_ref().unwrap();
    assert_eq!(config.private_prefixes, ["account", "auth"]);
    assert_eq!(m.credentials.expiry.unit, ExpiryUnit::Ms);
    assert_eq!(m.harness.size, [160, 50]);
    assert_eq!(m.harness.lifecycle, Lifecycle::Persistent);
    assert_eq!(m.harness.dialogs[1].keys, [Key::Down, Key::Enter]);
    assert!(m.harness.ready.any[0].regex().is_match("  > "));
    assert_eq!(
        m.usage.steps,
        [
            Step::Type("/usage".into()),
            Step::Key(Key::Enter),
            Step::Wait {
                until: Pattern::new("(?i)current week").unwrap(),
                timeout_s: 30
            },
        ]
    );
    assert_eq!(m.usage.dismiss, [Key::Escape]);
    assert_eq!(m.run.switch_interval_s, 5);
    assert_eq!(m.run.early_notice_s, None);
    assert!(m.kind.env_remove.is_empty());
    let removing = FAKE.replace(
        "binary_env = \"ASWAP_FAKE_BIN\"",
        "binary_env = \"ASWAP_FAKE_BIN\"\nenv_remove = [\"FAKE_API_KEY\", \"FAKE_PROJECT\"]",
    );
    assert_eq!(
        Manifest::parse(&removing).unwrap().kind.env_remove,
        ["FAKE_API_KEY", "FAKE_PROJECT"]
    );
    let early = FAKE.replace(
        "switch_interval_s = 5",
        "switch_interval_s = 5\nearly_notice_s = 15",
    );
    assert_eq!(
        Manifest::parse(&early).unwrap().run.early_notice_s,
        Some(15)
    );
    let rfc = FAKE.replace("unit = \"ms\"", "unit = \"rfc3339\"");
    assert_eq!(
        Manifest::parse(&rfc).unwrap().credentials.expiry.unit,
        ExpiryUnit::Rfc3339
    );
    assert_eq!(
        m.actions.keeper.as_ref().unwrap().window.as_deref(),
        Some("fake-weekly")
    );
    assert!(m.actions.redeem_reset.is_some());

    let f = Manifest::parse(FAKE_FLAG).unwrap();
    assert_eq!(f.home.flag.as_deref(), Some("--fake_dir={home}"));
    assert_eq!(f.home.seed[0].file, "config.toml");
    assert_eq!(f.credentials.expiry.unit, ExpiryUnit::JwtExp);
    assert_eq!(f.harness.lifecycle, Lifecycle::PerPoll);
    assert!(f.run.new_session.is_empty());
    assert_eq!(f.actions, Actions::default());
}

#[test]
fn a_manifest_survives_a_round_trip() {
    for text in [FAKE, FAKE_FLAG] {
        let m = Manifest::parse(text).unwrap();
        let again = toml::to_string(&m).unwrap();
        assert_eq!(Manifest::parse(&again).unwrap(), m);
    }
}

#[test]
fn unknown_missing_and_mistyped_fields_are_refused() {
    let unknown = edited(FAKE, "shared = \"rest\"", "shared = \"rest\"\nshraed = 1");
    assert!(parse_error(&unknown).contains("shraed"));
    let missing = edited(FAKE, "parser = \"fake-usage-v1\"\n", "");
    assert!(parse_error(&missing).contains("parser"));
    let unknown_section = format!("{FAKE}\n[actions.other]\nsteps = []\n");
    parse_error(&unknown_section);
    parse_error(&edited(
        FAKE,
        "lifecycle = \"persistent\"",
        "lifecycle = \"forever\"",
    ));
    parse_error(&edited(FAKE, "unit = \"ms\"", "unit = \"days\""));
    parse_error(&edited(FAKE, "id = \"fake\"", "id = \"Fake\""));
    parse_error(&edited(FAKE, "keys = [\"Enter\"]", "keys = [\"Return\"]"));
    parse_error("not toml [");
}

#[test]
fn every_pattern_must_compile() {
    for (from, to) in [
        ("'(?m)^\\s*>\\s'", "'(unclosed'"),
        ("'Select login method'", "'[z-a]'"),
        ("'Trust this folder\\?'", "'*'"),
        ("'(?i)current week'", "'(?P<x'"),
        ("'(?m)^\\s*>\\s*$'], quiet_s", "'a{99999999}'], quiet_s"),
    ] {
        let message = parse_error(&edited(FAKE, from, to));
        assert!(message.contains("does not compile"), "{from}: {message}");
    }
}

#[test]
fn steps_are_exactly_one_of_type_key_or_wait() {
    for (from, to) in [
        (
            "{ key = \"Enter\" },\n",
            "{ key = \"Enter\", type = \"x\" },\n",
        ),
        ("{ key = \"Enter\" },\n", "{ },\n"),
        (
            "{ wait = '(?i)current week', timeout_s = 30 }",
            "{ wait = '(?i)current week' }",
        ),
        (
            "{ key = \"Enter\" },\n",
            "{ key = \"Enter\", timeout_s = 3 },\n",
        ),
    ] {
        parse_error(&edited(FAKE, from, to));
    }
}

#[test]
fn values_are_checked() {
    let cases: &[(&str, &str, &str, &str)] = &[
        (
            FAKE,
            "binary = \"fake-tui\"",
            "binary = \"/usr/bin/fake\"",
            "kind.binary",
        ),
        (
            FAKE,
            "binary_env = \"ASWAP_FAKE_BIN\"",
            "binary_env = \"aswap-fake\"",
            "kind.binary_env",
        ),
        (
            FAKE,
            "versions = \">=1.2.3\"",
            "versions = \"latest\"",
            "kind.versions",
        ),
        (
            FAKE,
            "env = \"FAKE_CONFIG_DIR\"",
            "env = \"FAKE_CONFIG_DIR\"\nflag = \"--d={home}\"",
            "home",
        ),
        (FAKE, "env = \"FAKE_CONFIG_DIR\"\n", "", "home"),
        (
            FAKE,
            "credentials = [\".credentials.json\"]",
            "credentials = []",
            "home.credentials",
        ),
        (
            FAKE,
            "credentials = [\".credentials.json\"]",
            "credentials = [\"../x\"]",
            "home.credentials[0]",
        ),
        (
            FAKE,
            "file = \".fake.json\"",
            "file = \"/etc/x\"",
            "home.account_config.file",
        ),
        (
            FAKE,
            "access_only = \"fake-sentinel\"",
            "access_only = \"Fake Sentinel\"",
            "credentials.access_only",
        ),
        (
            FAKE,
            "pointer = \"/fakeOauth/expiresAt\"",
            "pointer = \"fakeOauth\"",
            "credentials.expiry.pointer",
        ),
        (
            FAKE,
            "identity = [\"/account/uuid\", \"/account/orgUuid\"]",
            "identity = []",
            "credentials.identity",
        ),
        (
            FAKE,
            "\"/account/orgUuid\"",
            "\"/a~9\"",
            "credentials.identity[1]",
        ),
        (
            FAKE,
            "refresh_lead_s = 240",
            "refresh_lead_s = 99999",
            "credentials.refresh_lead_s",
        ),
        (FAKE, "kind = \"tui-pty\"", "kind = \"\"", "harness.kind"),
        (
            FAKE,
            "FAKE_NO_UPDATES = \"1\"",
            "fake_lower = \"1\"",
            "harness.env.fake_lower",
        ),
        (
            FAKE,
            "FAKE_NO_UPDATES = \"1\"",
            "FAKE_X = \"{session}\"",
            "harness.env.FAKE_X",
        ),
        (FAKE, "size = [160, 50]", "size = [10, 50]", "harness.size"),
        (
            FAKE,
            "size = [160, 50]",
            "size = [160, 5000]",
            "harness.size",
        ),
        (
            FAKE,
            "recycle_after_s = 21600\n",
            "",
            "harness.recycle_after_s",
        ),
        (
            FAKE,
            "recycle_after_s = 21600",
            "recycle_after_s = 5",
            "harness.recycle_after_s",
        ),
        (
            FAKE,
            "timeout_s = 90",
            "timeout_s = 0",
            "harness.ready.timeout_s",
        ),
        (
            FAKE,
            "any = ['(?m)^\\s*>\\s'], timeout_s",
            "any = [], timeout_s",
            "harness.ready.any",
        ),
        (
            FAKE,
            "login_required = ['Select login method', 'Please log in']",
            "login_required = []",
            "harness.login_required",
        ),
        (
            FAKE,
            "keys = [\"Enter\"]",
            "keys = []",
            "harness.dialogs[0].keys",
        ),
        (
            FAKE,
            "{ wait = '(?i)current week', timeout_s = 30 }",
            "{ wait = '(?i)current week', timeout_s = 0 }",
            "usage.steps[2].timeout_s",
        ),
        (
            FAKE,
            "{ type = \"/usage\" }, { key = \"Enter\" },\n",
            "{ type = \"\" }, { key = \"Enter\" },\n",
            "usage.steps[0]",
        ),
        (
            FAKE,
            "parser = \"fake-usage-v1\"",
            "parser = \"fake usage\"",
            "usage.parser",
        ),
        (FAKE, "floor_s = 300", "floor_s = 1", "usage.floor_s"),
        (
            FAKE,
            "interval_s = 900",
            "interval_s = 120",
            "usage.interval_s",
        ),
        (
            FAKE,
            "new_session = [\"--session-id\", \"{session}\"]",
            "new_session = [\"--new\"]",
            "run.new_session",
        ),
        (
            FAKE,
            "resume = [\"--resume\", \"{session}\"]",
            "resume = [\"--resume\", \"{sesion}\"]",
            "run.resume",
        ),
        (
            FAKE,
            "resume = [\"--resume\", \"{session}\"]",
            "resume = [\"{session}\", \"{session}\"]",
            "run.resume",
        ),
        (
            FAKE,
            "limit_screen = \"fake-limit-v1\"",
            "limit_screen = \"\"",
            "run.limit_screen",
        ),
        (FAKE, "quiet_s = 5", "quiet_s = 0", "run.idle.quiet_s"),
        (
            FAKE,
            "transcripts = \"projects/*/{session}.jsonl\"",
            "transcripts = \"/abs/{session}\"",
            "run.transcripts",
        ),
        (
            FAKE,
            "switch_interval_s = 5",
            "switch_interval_s = 86400",
            "run.switch_interval_s",
        ),
        (
            FAKE,
            "binary_env = \"ASWAP_FAKE_BIN\"",
            "binary_env = \"ASWAP_FAKE_BIN\"\nenv_remove = [\"FAKE_KEY\", \"fake-key\"]",
            "kind.env_remove[1]",
        ),
        (
            FAKE,
            "switch_interval_s = 5",
            "switch_interval_s = 5\nearly_notice_s = 0",
            "run.early_notice_s",
        ),
        (
            FAKE,
            "switch_interval_s = 5",
            "switch_interval_s = 5\nearly_notice_s = 301",
            "run.early_notice_s",
        ),
        (
            FAKE,
            "window = \"fake-weekly\"\n",
            "",
            "actions.keeper.window",
        ),
        (
            FAKE,
            "parser = \"fake-credits-v1\"",
            "parser = \"X\"",
            "actions.redeem_reset.parser",
        ),
        (
            FAKE,
            "steps = [ { type = \"hi\" }, { key = \"Enter\" }, { wait = '(?m)^\\s*>\\s*$', timeout_s = 120 } ]",
            "steps = [ { type = \"hi\" } ]",
            "actions.keeper.steps",
        ),
        (
            FAKE_FLAG,
            "flag = \"--fake_dir={home}\"",
            "flag = \"--fake_dir\"",
            "home.flag",
        ),
        (
            FAKE_FLAG,
            "flag = \"--fake_dir={home}\"",
            "flag = \"{home}\"",
            "home.flag",
        ),
        (
            FAKE_FLAG,
            "ready = { any = ['ready'], timeout_s = 30 }",
            "recycle_after_s = 600\nready = { any = ['ready'], timeout_s = 30 }",
            "harness.recycle_after_s",
        ),
        (
            FAKE_FLAG,
            "file = \"config.toml\"",
            "file = \"auth/token.json\"",
            "home.seed[0].file",
        ),
        (
            FAKE_FLAG,
            "refuse_args = [\"--fake_dir\", \"--app_dir\"]",
            "refuse_args = [\"fake_dir\"]",
            "run.refuse_args[0]",
        ),
    ];
    for (base, from, to, field) in cases {
        assert_eq!(
            invalid_field(&edited(base, from, to)),
            *field,
            "{from} -> {to}"
        );
    }
}

#[test]
fn errors_name_the_field_and_never_echo_values() {
    let text = edited(
        FAKE,
        "binary_env = \"ASWAP_FAKE_BIN\"",
        "binary_env = \"synthetic-secret\"",
    );
    let message = Manifest::parse(&text).unwrap_err().to_string();
    assert_eq!(
        message,
        "manifest: kind.binary_env: not an environment variable name"
    );
}
