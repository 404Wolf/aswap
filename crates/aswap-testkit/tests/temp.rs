//! TempHome, TempStore and synthetic credentials.

use aswap_testkit::{TempHome, TempStore, creds};
use std::os::unix::fs::PermissionsExt;

fn mode(path: &std::path::Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn temp_home_is_private_and_isolated() {
    let home = TempHome::new().unwrap();
    let root = home.root().to_path_buf();
    for dir in [
        home.home(),
        home.data(),
        home.config(),
        home.cache(),
        home.state(),
        home.runtime(),
    ] {
        assert!(dir.starts_with(&root));
        assert_eq!(mode(&dir), 0o700, "{}", dir.display());
    }
    let extra = home.dir("kind/config").unwrap();
    assert_eq!(mode(&extra), 0o700);

    let output = home.command("sh").args(["-c", "pwd"]).output().unwrap();
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        home.home().display().to_string()
    );

    // A cleared environment: exactly PATH, TERM, LANG and the home variables.
    let output = home.command("env").output().unwrap();
    assert!(output.status.success());
    let mut names: Vec<String> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| line.split('=').next().unwrap().to_owned())
        .collect();
    names.sort();
    let mut expected: Vec<String> = ["PATH", "TERM", "LANG"].map(String::from).to_vec();
    expected.extend(
        home.envs()
            .into_iter()
            .map(|(name, _)| name.into_string().unwrap()),
    );
    expected.sort();
    assert_eq!(names, expected);
    let envs = home.envs();
    let value = |name: &str| {
        envs.iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
            .unwrap()
    };
    assert_eq!(value("HOME"), home.home().into_os_string());
    assert_eq!(value("XDG_RUNTIME_DIR"), home.runtime().into_os_string());

    drop(home);
    assert!(!root.exists(), "removed on drop");
}

#[test]
fn temp_store_writes_private_files() {
    let store = TempStore::new().unwrap();
    assert_eq!(mode(store.path()), 0o700);
    let path = store.write("accounts/a/creds.json", b"{}").unwrap();
    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(path.parent().unwrap()), 0o700);
    store
        .write_json("state.json", &serde_json::json!({ "v": 1 }))
        .unwrap();
    assert_eq!(store.read("state.json").unwrap(), b"{\n  \"v\": 1\n}");
    assert!(store.too_open().unwrap().is_empty());

    let loose = store.join("accounts/a/loose");
    std::fs::write(&loose, b"x").unwrap();
    std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(store.too_open().unwrap(), vec![loose]);

    let root = store.path().to_path_buf();
    drop(store);
    assert!(!root.exists());
}

#[test]
fn synthetic_credentials() {
    let email = creds::email("Second");
    assert!(email.ends_with("@example.invalid"));
    let token = creds::jwt_for("second", 1_900_000_000);
    let claims = creds::claims(&token).unwrap();
    assert_eq!(claims["email"], email);
    assert_eq!(claims["synthetic"], true);
    assert!(token.ends_with(creds::FAKE_SIGNATURE));
    assert!(creds::claims("not-a-jwt").is_none());
}
