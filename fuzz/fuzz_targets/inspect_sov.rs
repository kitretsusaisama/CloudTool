#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Untrusted-upload path: zstd frame -> tar entries -> manifest.json.
    // A panic here means a malicious .sov upload can crash the daemon.
    let _ = sovereign_pack::inspect(data);
});
