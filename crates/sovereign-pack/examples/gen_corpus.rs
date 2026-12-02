// Seed-corpus generator for the cargo-fuzz targets in `fuzz/`.
//
// libFuzzer cannot stumble onto a valid zstd frame header (28 B5 2F FD)
// by random mutation in any reasonable time, so the archive targets
// (`inspect_sov`, `validate_sov`) start from an empty corpus and stall
// at ~120 edges — they never reach the tar or manifest code we actually
// want covered. This example emits one minimal-but-valid `.sov` plus a
// manifest JSON, so fuzzing mutates *structure* rather than magic bytes.
//
// Usage (from the workspace root):
//   cargo run -p sovereign-pack --example gen_corpus
//
// Output goes to fuzz/corpus/<target>/, which cargo-fuzz reads as the
// initial corpus for each target.

use sovereign_pack::{create, PackFile, RuntimeKind, SovManifest};
use std::collections::HashMap;

fn manifest() -> SovManifest {
    SovManifest {
        app: "fuzz-seed".into(),
        version: "0.1.0".into(),
        runtime: RuntimeKind::Native,
        image_ref: None,
        binary_path: Some("binary".into()),
        systemd_exec: None,
        health_path: Some("/health".into()),
        port: 8080,
        env: HashMap::new(),
        created_at: 1_717_785_600,
        built_by: "gen_corpus".into(),
    }
}

fn main() {
    // CARGO_MANIFEST_DIR is <root>/crates/sovereign-pack, so the
    // workspace root is two levels up (NOT one — one lands in crates/).
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(std::path::Path::parent)
        .expect("sovereign-pack is two levels below the workspace root");
    let corpus = root.join("fuzz").join("corpus");

    // 1. A valid .sov archive -> seeds inspect_sov and validate_sov.
    let staging = std::env::temp_dir().join("sov-fuzz-seed");
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).expect("create staging dir");

    let payload = staging.join("binary");
    std::fs::write(&payload, b"#!/bin/sh\necho seed\n").expect("write payload");

    for target in ["inspect_sov", "validate_sov"] {
        std::fs::create_dir_all(corpus.join(target)).expect("mkdir corpus");
        let out = staging.join(format!("{target}.sov"));
        create(
            &manifest(),
            &[PackFile {
                path: payload.clone(),
                name: "binary".into(),
            }],
            &out,
        )
        .expect("create seed .sov");
        let bytes = std::fs::read(&out).expect("read seed .sov");
        std::fs::write(corpus.join(target).join("valid.sov"), &bytes).expect("write corpus seed");
        println!(
            "seeded {target}: {} bytes -> {}",
            bytes.len(),
            corpus.join(target).join("valid.sov").display()
        );
    }

    // 2. A valid manifest.json -> seeds manifest_json with real structure
    //    for the schema fuzzer to mutate.
    std::fs::create_dir_all(corpus.join("manifest_json")).expect("mkdir corpus");
    let json = serde_json::to_vec_pretty(&manifest()).expect("serialize manifest");
    std::fs::write(corpus.join("manifest_json").join("valid.json"), &json)
        .expect("write manifest seed");
    println!("seeded manifest_json: {} bytes", json.len());

    let _ = std::fs::remove_dir_all(&staging);
}
