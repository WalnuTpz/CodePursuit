//! Exercise the CLI, SQLite replay and HTTP request boundary in isolated workspaces.
#![cfg(target_os = "linux")]

#[test]
fn managed_edits_use_the_rules_seen_by_the_proposing_request() {
    let output = std::process::Command::new("python3")
        .args(["-B", "tests/g1_rules.py", "-v"])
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
