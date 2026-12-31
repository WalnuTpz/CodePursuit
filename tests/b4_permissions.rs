//! Check the approval shown to a local user against the process that actually ran.
#![cfg(target_os = "linux")]

#[test]
fn terminal_approvals_and_configuration_changes() {
    let output = std::process::Command::new("python3")
        .args(["-B", "tests/support/b4_permissions.py", "-v"])
        .env("CODEPURSUIT_BIN", env!("CARGO_BIN_EXE_codepursuit"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
