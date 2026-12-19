use aswap::update::{
    ApplyRequest, BinaryWatch, InstallMode, apply_update, backup_path_for, detect_install_mode,
    hex_encode, read_state, rollback_update, sha256_file,
};
use ring::{
    rand::SystemRandom,
    signature::{Ed25519KeyPair, KeyPair},
};
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Barrier, Mutex, MutexGuard},
    thread,
    time::Duration,
};
use tempfile::TempDir;

/// Every test here writes a script and then executes it. A fork from another
/// test thread in this process inherits the writer's descriptor for that
/// script until the child execs (O_CLOEXEC only closes it at exec), and
/// executing a file some process still holds open for writing fails with
/// ETXTBSY ("Text file busy"). Running these tests one at a time leaves no
/// other thread to fork while a script is being written.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn write_exec_script(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn healthy_script(version: &str) -> String {
    format!(
        "#!/bin/sh\n\
         if [ \"$1\" = \"update\" ] && [ \"$2\" = \"healthcheck\" ]; then\n\
           echo '{{\"ok\":true,\"version\":\"{version}\"}}'\n\
           exit 0\n\
         fi\n\
         if [ \"$1\" = \"--sleep-session\" ]; then\n\
           echo \"started:{version}\" > \"$2\"\n\
           sleep 0.4\n\
           echo \"finished:{version}\" >> \"$2\"\n\
           exit 0\n\
         fi\n\
         echo \"{version}\"\n"
    )
}

#[test]
fn atomic_swap_with_sha256_and_ed25519_verification() {
    let _serial = serial();
    let dir = TempDir::new().unwrap();
    let bin_dir = dir.path().join("bin");
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&bin_dir).unwrap();

    let target = bin_dir.join("aswap");
    write_exec_script(&target, &healthy_script("1.0.0"));
    let v1_ino = fs::metadata(&target).unwrap().ino();
    let v1_sha = sha256_file(&target).unwrap();

    let candidate = dir.path().join("aswap-v2");
    write_exec_script(&candidate, &healthy_script("2.0.0"));
    let v2_sha = sha256_file(&candidate).unwrap();

    // Generate Ed25519 keypair and sign candidate bytes.
    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
    let keypair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
    let pub_hex = hex_encode(keypair.public_key().as_ref());
    let sig = keypair.sign(&fs::read(&candidate).unwrap());
    let sig_hex = hex_encode(sig.as_ref());

    // Wrong SHA-256 must fail without touching target.
    let bad_sha_req = ApplyRequest {
        candidate_binary: candidate.clone(),
        expected_sha256: "0".repeat(64),
        signature_hex: Some(sig_hex.clone()),
        public_key_hex: Some(pub_hex.clone()),
        target_path: target.clone(),
        state_dir: state_dir.clone(),
        healthcheck_timeout: Duration::from_secs(5),
        keep_backups: true,
        require_enabled: true,
        enabled: true,
        force: false,
    };
    assert!(apply_update(&bad_sha_req).is_err());
    assert_eq!(fs::metadata(&target).unwrap().ino(), v1_ino);

    // Wrong Ed25519 signature must fail without touching target.
    let mut bad_sig_req = bad_sha_req.clone();
    bad_sig_req.expected_sha256 = v2_sha.clone();
    bad_sig_req.signature_hex = Some("ff".repeat(64));
    assert!(apply_update(&bad_sig_req).is_err());
    assert_eq!(fs::metadata(&target).unwrap().ino(), v1_ino);

    // Valid SHA-256 + Ed25519 signature succeeds atomically.
    let good_req = ApplyRequest {
        candidate_binary: candidate.clone(),
        expected_sha256: v2_sha.clone(),
        signature_hex: Some(sig_hex),
        public_key_hex: Some(pub_hex),
        target_path: target.clone(),
        state_dir: state_dir.clone(),
        healthcheck_timeout: Duration::from_secs(5),
        keep_backups: true,
        require_enabled: true,
        enabled: true,
        force: false,
    };
    let report = apply_update(&good_req).unwrap();
    assert_eq!(report.install_mode, InstallMode::Standalone);
    assert_eq!(report.previous_sha256.as_deref(), Some(v1_sha.as_str()));
    assert_eq!(report.new_sha256, v2_sha);
    assert!(report.verified_signature);
    assert_eq!(report.reported_version.as_deref(), Some("2.0.0"));

    // Atomic rename creates a new inode.
    let v2_ino = fs::metadata(&target).unwrap().ino();
    assert_ne!(v1_ino, v2_ino);

    // New invocation immediately executes v2.
    let out = Command::new(&target).output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "2.0.0");

    // Backup exists and state file was persisted.
    assert!(backup_path_for(&target).is_file());
    let state = read_state(&state_dir).unwrap();
    assert_eq!(state.last_action, "apply");
    assert_eq!(state.current_sha256, v2_sha);
}

#[test]
fn running_session_continues_uninterrupted_during_atomic_swap() {
    let _serial = serial();
    let dir = TempDir::new().unwrap();
    let bin_dir = dir.path().join("bin");
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&bin_dir).unwrap();

    let target = bin_dir.join("aswap");
    write_exec_script(&target, &healthy_script("1.0.0"));
    let watch = BinaryWatch::capture(target.clone()).unwrap();
    assert!(!watch.has_changed());

    // Start an active v1 session before the update.
    let session_log = dir.path().join("session.log");
    let mut running_v1 = Command::new(&target)
        .args(["--sleep-session", session_log.to_str().unwrap()])
        .spawn()
        .unwrap();

    // Wait briefly so v1 is actively executing.
    for _ in 0..50 {
        if session_log.is_file() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    // Perform atomic update to v2 while v1 is running.
    let candidate = dir.path().join("aswap-v2");
    write_exec_script(&candidate, &healthy_script("2.0.0"));
    let v2_sha = sha256_file(&candidate).unwrap();
    let req = ApplyRequest {
        candidate_binary: candidate,
        expected_sha256: v2_sha,
        signature_hex: None,
        public_key_hex: None,
        target_path: target.clone(),
        state_dir,
        healthcheck_timeout: Duration::from_secs(5),
        keep_backups: true,
        require_enabled: false,
        enabled: true,
        force: false,
    };
    apply_update(&req).unwrap();

    // BinaryWatch detects the atomic swap immediately.
    assert!(watch.has_changed());

    // New invocation immediately picks up v2.
    let out = Command::new(&target).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "2.0.0");

    // Running v1 session finishes cleanly with ZERO disruption!
    let status = running_v1.wait().unwrap();
    assert!(status.success());
    let log = fs::read_to_string(&session_log).unwrap();
    assert!(log.contains("started:1.0.0"));
    assert!(log.contains("finished:1.0.0"));
}

#[test]
fn bad_binary_rejected_and_post_swap_failure_auto_rolls_back() {
    let _serial = serial();
    let dir = TempDir::new().unwrap();
    let bin_dir = dir.path().join("bin");
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&bin_dir).unwrap();

    let target = bin_dir.join("aswap");
    write_exec_script(&target, &healthy_script("1.0.0"));
    let v1_sha = sha256_file(&target).unwrap();

    // 1. Pre-swap healthcheck failure (exits non-zero).
    let broken = dir.path().join("aswap-broken");
    write_exec_script(&broken, "#!/bin/sh\nexit 1\n");
    let req_broken = ApplyRequest {
        candidate_binary: broken.clone(),
        expected_sha256: sha256_file(&broken).unwrap(),
        signature_hex: None,
        public_key_hex: None,
        target_path: target.clone(),
        state_dir: state_dir.clone(),
        healthcheck_timeout: Duration::from_secs(2),
        keep_backups: true,
        require_enabled: false,
        enabled: true,
        force: false,
    };
    assert!(apply_update(&req_broken).is_err());
    assert_eq!(sha256_file(&target).unwrap(), v1_sha);

    // 2. Post-swap failure: passes when invoked via .tmp staging path, fails
    //    when invoked at the final `aswap` path -> triggers automatic rollback!
    let post_fail = dir.path().join("aswap-post-fail");
    write_exec_script(
        &post_fail,
        "#!/bin/sh\n\
         case \"$0\" in\n\
           *.tmp) echo '{\"ok\":true,\"version\":\"bad-2.0.0\"}'; exit 0 ;;\n\
           *) exit 1 ;;\n\
         esac\n",
    );
    let req_post_fail = ApplyRequest {
        candidate_binary: post_fail.clone(),
        expected_sha256: sha256_file(&post_fail).unwrap(),
        signature_hex: None,
        public_key_hex: None,
        target_path: target.clone(),
        state_dir: state_dir.clone(),
        healthcheck_timeout: Duration::from_secs(2),
        keep_backups: true,
        require_enabled: false,
        enabled: true,
        force: false,
    };
    assert!(apply_update(&req_post_fail).is_err());
    // Target was automatically rolled back to v1!
    assert_eq!(sha256_file(&target).unwrap(), v1_sha);
    let out = Command::new(&target).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1.0.0");

    // 3. Explicit manual rollback after a successful v1 -> v2 swap.
    let v2 = dir.path().join("aswap-v2");
    write_exec_script(&v2, &healthy_script("2.0.0"));
    let req_v2 = ApplyRequest {
        candidate_binary: v2.clone(),
        expected_sha256: sha256_file(&v2).unwrap(),
        signature_hex: None,
        public_key_hex: None,
        target_path: target.clone(),
        state_dir: state_dir.clone(),
        healthcheck_timeout: Duration::from_secs(5),
        keep_backups: true,
        require_enabled: false,
        enabled: true,
        force: false,
    };
    apply_update(&req_v2).unwrap();
    let rb = rollback_update(&target, &state_dir, Duration::from_secs(5)).unwrap();
    assert_eq!(rb.restored_sha256, v1_sha);
    assert_eq!(rb.reported_version.as_deref(), Some("1.0.0"));
    let out = Command::new(&target).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1.0.0");
}

#[test]
fn concurrent_updates_serialize_safely_under_flock() {
    let _serial = serial();
    let dir = TempDir::new().unwrap();
    let bin_dir = dir.path().join("bin");
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&bin_dir).unwrap();

    let target = bin_dir.join("aswap");
    write_exec_script(&target, &healthy_script("1.0.0"));

    let threads = 4usize;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::new();

    for i in 0..threads {
        let candidate = dir.path().join(format!("aswap-v2-{i}"));
        write_exec_script(&candidate, &healthy_script(&format!("2.0.{i}")));
        let sha = sha256_file(&candidate).unwrap();
        let target_c = target.clone();
        let state_c = state_dir.clone();
        let b = Arc::clone(&barrier);

        handles.push(thread::spawn(move || {
            b.wait();
            let req = ApplyRequest {
                candidate_binary: candidate,
                expected_sha256: sha,
                signature_hex: None,
                public_key_hex: None,
                target_path: target_c,
                state_dir: state_c,
                healthcheck_timeout: Duration::from_secs(5),
                keep_backups: true,
                require_enabled: false,
                enabled: true,
                force: false,
            };
            apply_update(&req).unwrap();
        }));
    }

    for h in handles {
        h.join().unwrap();
    }

    // Final binary is valid and healthy, and no stray .tmp files remain.
    let out = Command::new(&target).output().unwrap();
    assert!(out.status.success());
    let ver = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(ver.starts_with("2.0."), "unexpected version: {ver}");

    let leftovers: Vec<_> = fs::read_dir(&bin_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
}

#[test]
fn opt_in_gate_and_nix_store_protection() {
    let _serial = serial();
    let dir = TempDir::new().unwrap();
    let candidate = dir.path().join("cand");
    write_exec_script(&candidate, &healthy_script("2.0.0"));
    let sha = sha256_file(&candidate).unwrap();

    // Opt-in disabled without --force must fail.
    let req_disabled = ApplyRequest {
        candidate_binary: candidate.clone(),
        expected_sha256: sha.clone(),
        signature_hex: None,
        public_key_hex: None,
        target_path: dir.path().join("aswap"),
        state_dir: dir.path().join("state"),
        healthcheck_timeout: Duration::from_secs(5),
        keep_backups: true,
        require_enabled: true,
        enabled: false,
        force: false,
    };
    assert!(apply_update(&req_disabled).is_err());

    // Nix store target must always be refused.
    let nix_target = PathBuf::from("/nix/store/00000000000000000000000000000000-aswap/bin/aswap");
    assert_eq!(detect_install_mode(&nix_target), InstallMode::NixStore);
    let req_nix = ApplyRequest {
        candidate_binary: candidate,
        expected_sha256: sha,
        signature_hex: None,
        public_key_hex: None,
        target_path: nix_target,
        state_dir: dir.path().join("state"),
        healthcheck_timeout: Duration::from_secs(5),
        keep_backups: true,
        require_enabled: false,
        enabled: true,
        force: true,
    };
    assert!(apply_update(&req_nix).is_err());
}

#[test]
fn cli_update_healthcheck_and_status_json() {
    let _serial = serial();
    let exe = env!("CARGO_BIN_EXE_aswap");
    let out = Command::new(exe)
        .args(["update", "healthcheck", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ok"], true);
    assert!(v["version"].is_string());

    let dir = TempDir::new().unwrap();
    let status_out = Command::new(exe)
        .env("ASWAP_HOME", dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .args([
            "update",
            "status",
            "--json",
            "--target",
            dir.path().join("aswap").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(status_out.status.success());
    let sv: serde_json::Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(sv["install_mode"], "standalone");
    assert_eq!(sv["enabled"], false);
    assert_eq!(sv["auto_reexec"], true);
}
