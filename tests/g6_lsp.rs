//! Exercise both diagnostic modes with the product CLI and a loopback model.
#![cfg(target_os = "linux")]

#[test]
fn correction_feedback_uses_the_current_document() {
    let output = std::process::Command::new("python3")
        .args(["-B", "tests/support/g6_lsp.py", "-v"])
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
