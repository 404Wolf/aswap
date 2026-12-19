//! Scenario parsing and validation.

use aswap_testkit::scenario::{Effect, Scenario};
use aswap_testkit::scenarios_dir;

#[test]
fn bundled_scenarios_parse() {
    let mut count = 0;
    for entry in std::fs::read_dir(scenarios_dir()).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "toml") {
            Scenario::load(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            count += 1;
        }
    }
    assert!(count >= 5, "expected the bundled scenarios, found {count}");
}

#[test]
fn parses_all_fields() {
    let scenario = Scenario::parse(
        r#"
        name = "full"
        start = "a"
        start_delay_ms = 10
        alt_screen = true
        raw_mode = false
        ignore_sigterm = true
        version = "v1"
        home_env = "SOME_DIR"
        [stream]
        interval_ms = 3
        prefix = "@"
        [states.a]
        screen = "A"
        stream = true
        effects = [{ kind = "output", text = "hi" }]
        on = [{ input = "x", goto = "b", effects = [{ kind = "remove", path = "f" }] }]
        after = { ms = 5, effects = [{ kind = "append", path = "t/l", contents = "e" }] }
        [states.b]
        wedge = true
        effects = [{ kind = "write", path = "c", contents = "{gen}" }, { kind = "exit", code = 3 }]
        "#,
    )
    .unwrap();
    assert_eq!(scenario.start_delay_ms, 10);
    assert!(scenario.alt_screen && !scenario.raw_mode && scenario.ignore_sigterm);
    assert_eq!(scenario.stream.as_ref().unwrap().prefix, "@");
    assert_eq!(scenario.states["a"].on[0].goto.as_deref(), Some("b"));
    assert_eq!(scenario.states["b"].effects[1], Effect::Exit { code: 3 });
}

#[test]
fn defaults() {
    let scenario = Scenario::parse("name = \"d\"\nstart = \"a\"\n[states.a]\n").unwrap();
    assert!(scenario.raw_mode);
    assert!(!scenario.alt_screen && !scenario.ignore_sigterm);
    assert_eq!(scenario.start_delay_ms, 0);
    assert!(scenario.stream.is_none());
}

fn rejected(text: &str, message: &str) {
    let error = Scenario::parse(text).expect_err(text).to_string();
    assert!(error.contains(message), "{error:?} lacks {message:?}");
}

#[test]
fn rejects_invalid_scenarios() {
    let head = "name = \"bad\"\nstart = \"a\"\n";
    rejected(
        "name = \"bad\"\nstart = \"zz\"\n[states.a]\n",
        "start state `zz`",
    );
    rejected(
        &format!("{head}[states.a]\non = [{{ input = \"x\", goto = \"nope\" }}]\n"),
        "undefined state `nope`",
    );
    rejected(
        &format!("{head}[states.a]\nafter = {{ ms = 1, goto = \"nope\" }}\n"),
        "undefined state `nope`",
    );
    rejected(
        &format!("{head}[states.a]\non = [{{ input = \"\" }}]\n"),
        "empty input",
    );
    rejected(
        &format!("{head}[states.a]\nstream = true\n"),
        "[stream] is not set",
    );
    rejected(
        &format!("{head}[stream]\ninterval_ms = 0\n[states.a]\n"),
        "interval_ms",
    );
    rejected(
        &format!("{head}[states.a]\nwedge = true\nafter = {{ ms = 1 }}\n"),
        "cannot have transitions",
    );
    for path in ["/etc/x", "../x", "a/../../x", ""] {
        rejected(
            &format!("{head}[states.a]\neffects = [{{ kind = \"remove\", path = \"{path}\" }}]\n"),
            "must be relative",
        );
    }
    rejected(
        &format!("{head}surprise = 1\n[states.a]\n"),
        "unknown field",
    );
    rejected(
        &format!("{head}[states.a]\neffects = [{{ kind = \"launch\" }}]\n"),
        "unknown variant",
    );
}
