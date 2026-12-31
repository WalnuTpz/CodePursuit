//! Exercise live MCP catalogs through the CLI and a loopback model.
#![cfg(target_os = "linux")]

#[test]
fn live_mcp_catalogs() {
    let output = std::process::Command::new("python3")
        .args(["-B", "tests/support/g4_mcp.py", "-v"])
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
