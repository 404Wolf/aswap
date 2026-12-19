//! aswapd: the aswap hub daemon. A skeleton for now: it prints its version
//! and exits. See "Target layout" in docs/ASWAPD-DESIGN.md.

fn main() {
    println!("aswapd {}", env!("CARGO_PKG_VERSION"));
}
