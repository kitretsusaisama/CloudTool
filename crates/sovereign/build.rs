// V4 (docs/plans/features/06-version-maintenance.md §2).
//
// `sovereign update` looks its artifact up in the release manifest by
// target triple. Before this build script existed the CLI *guessed*
// that triple by concatenating `std::env::consts::{ARCH,OS}` plus a
// libc suffix, which produces `x86_64-linux-gnu` — three components,
// no vendor — while every published manifest keys its artifacts by the
// real Rust target triple (`x86_64-unknown-linux-musl`). The lookup
// could therefore never match, and `update apply` failed with
// `UnsupportedTriple` on every host.
//
// Cargo already knows the answer: it exports `TARGET` to build
// scripts, set to the exact value passed to `rustc --target` (or the
// host triple for a native build). Publishing it as a rustc env var
// lets the binary read back the triple it was compiled for, with no
// guessing and no configuration.
fn main() {
    let target = std::env::var("TARGET")
        .expect("cargo always sets TARGET for build scripts; see the Cargo reference");
    // Fail the build rather than bake a key that cannot match a
    // manifest. `arch-vendor-os[-env]` at minimum.
    assert!(
        target.split('-').count() >= 3 && !target.contains(' '),
        "cargo handed build.rs a malformed TARGET: `{target}`"
    );
    println!("cargo:rustc-env=SOVEREIGN_TARGET_TRIPLE={target}");
}
