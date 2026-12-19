//! Sets `ASWAP_REV`, the release a daemon lease records: the `ASWAP_REV`
//! environment variable at build time (a git or Nix rev), else the crate
//! version. The one place to change what a "rev" is.
fn main() {
    println!("cargo:rerun-if-env-changed=ASWAP_REV");
    let rev = std::env::var("ASWAP_REV")
        .ok()
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| std::env::var("CARGO_PKG_VERSION").unwrap());
    println!("cargo:rustc-env=ASWAP_REV={rev}");
}
