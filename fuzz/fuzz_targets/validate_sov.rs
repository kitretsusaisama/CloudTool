#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Checksum-verification path over an untrusted upload: zstd decode,
    // tar walk, sha256 of every entry, then parse checksums.sha256.
    let _ = sovereign_pack::validate(data);
});
