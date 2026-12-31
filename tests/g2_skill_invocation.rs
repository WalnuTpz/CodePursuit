//! Exercise the installed Skill and the model's actual tool results across CLI restarts.
#![cfg(target_os = "linux")]

#[test]
fn shared_skill_invocation_policy() {
    let output = std::process::Command::new("python3")
        .args(["-B", "tests/support/skill_invocation.py"])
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
