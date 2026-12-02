#![no_main]
use libfuzzer_sys::fuzz_target;
use sovereign_pack::{RuntimeKind, SovManifest};

fuzz_target!(|data: &[u8]| {
    // The manifest layer has no compression barrier, so libFuzzer can
    // explore the JSON schema directly: field shapes, port ranges,
    // unicode in names, unknown/missing keys.
    if let Ok(manifest) = serde_json::from_slice::<SovManifest>(data) {
        // Semantic validation must never panic on any deserializable
        // manifest, however odd the field values are.
        let _ = manifest.validate();
    }

    // RuntimeKind is a small stringly-typed enum parsed from config;
    // fuzz it on lossy-decoded bytes so non-UTF-8 input is covered too.
    let text = String::from_utf8_lossy(data);
    let _ = text.parse::<RuntimeKind>();
});
