//! Errors of commands that finish before logging is set up.

use std::process::Command;

#[test]
fn auth_reset_failure_prints_its_reason() {
    // Never the real data directory: the reset stops before touching it,
    // but a mistake here must not reach user data.
    let data_dir = std::env::temp_dir().join(format!(
        "videnoa-cli-errors-{}-does-not-exist",
        std::process::id()
    ));
    let output = Command::new(env!("CARGO_BIN_EXE_videnoa"))
        .args(["auth", "reset", "--data-dir"])
        .arg(&data_dir)
        .output()
        .expect("run videnoa");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("Error: Pass --yes to confirm the reset."),
        "the reason must be printed: {stderr}"
    );
    assert!(!data_dir.exists());
}
