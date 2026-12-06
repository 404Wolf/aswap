//! Stamps the source revision into `aswap --version`: the revision a
//! packager passes in ASWAP_SOURCE_REV (the nix flake passes self.shortRev,
//! or self.dirtyShortRev), else git's when building in a checkout, else
//! "unknown".
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn main() {
    println!("cargo:rerun-if-env-changed=ASWAP_SOURCE_REV");
    let given = std::env::var("ASWAP_SOURCE_REV")
        .ok()
        .map(|r| r.trim().to_owned())
        .filter(|r| !r.is_empty());
    let rev = given
        .or_else(|| {
            // A checkout: follow HEAD so a new commit restamps.
            if let Some(head) = git(&["rev-parse", "--git-path", "HEAD"]) {
                println!("cargo:rerun-if-changed={head}");
            }
            if let Some(index) = git(&["rev-parse", "--git-path", "index"]) {
                println!("cargo:rerun-if-changed={index}");
            }
            let rev = git(&["rev-parse", "--short=7", "HEAD"])?;
            let dirty = git(&["status", "--porcelain", "--untracked-files=no"])
                .is_none_or(|s| !s.is_empty());
            Some(if dirty { format!("{rev}-dirty") } else { rev })
        })
        .filter(|r| {
            r.len() <= 64
                && r
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
        })
        .unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=ASWAP_BUILD_REV={rev}");
    println!(
        "cargo:rustc-env=ASWAP_VERSION={} (rev {rev})",
        std::env::var("CARGO_PKG_VERSION").unwrap_or_default()
    );
}
