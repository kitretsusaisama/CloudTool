#![cfg(feature = "fault-injection")]

use std::process::Command;

/// Child-only test target. The parent sets this marker and the fault plan;
/// aborting the child proves the production call-site API can deterministically
/// terminate a process without killing the test runner.
#[test]
fn fault_point_child_process() {
    if std::env::var_os("SOVEREIGN_FAULT_CHILD").is_some() {
        sovereign_faults::at("test.process_crash");
    }
}

#[test]
fn crash_action_aborts_only_the_child_process() {
    let executable = std::env::current_exe().expect("test executable path");
    let status = Command::new(executable)
        .args(["--exact", "fault_point_child_process", "--nocapture"])
        .env("SOVEREIGN_FAULT_CHILD", "1")
        .env("SOVEREIGN_FAULT_AT", "test.process_crash=crash")
        .status()
        .expect("spawn fault child process");
    assert!(!status.success(), "fault-injection child unexpectedly exited successfully");
}
