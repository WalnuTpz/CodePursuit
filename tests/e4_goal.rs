//! Exercise Session Goal completion through the interactive CLI.
#![cfg(target_os = "linux")]

#[test]
fn completion_requires_current_checks() {
    let output = std::process::Command::new("python3")
        .args(["-B", "tests/support/e4_goal.py", "-v"])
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
