//! Kill the real owner at three confirmed child boundaries, then reopen the same data.
#![cfg(target_os = "linux")]

#[test]
fn interrupted_coding_child() {
    let status = std::process::Command::new("python3")
        .args(["-B", "tests/e7_coding_recovery.py"])
        .env("CODEPURSUIT_BIN", env!("CARGO_BIN_EXE_codepursuit"))
        .status()
        .unwrap();
    assert!(status.success());
}
