#![cfg(unix)]

#[test]
fn headless_wire_replays_into_editor_and_text_consumer() {
    let status = std::process::Command::new("python3")
        .arg("-B")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/support/headless_wire.py"
        ))
        .arg(env!("CARGO_BIN_EXE_codepursuit"))
        .status()
        .expect("start Headless wire driver");
    assert!(
        status.success(),
        "Headless wire driver exited with {status}"
    );
}

#[test]
fn documented_controller_observes_a_new_session() {
    let status = std::process::Command::new("python3")
        .arg("-IB")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/support/documented_controller.py"
        ))
        .arg(env!("CARGO_BIN_EXE_codepursuit"))
        .status()
        .expect("start documented Headless controller");
    assert!(
        status.success(),
        "documented controller exited with {status}"
    );
}

#[test]
fn editor_denial_survives_a_disconnected_provider_and_reopen() {
    local_handoff("LocalHandoff.test_offline_denial");
}

#[test]
fn closed_output_prompts_inspection_before_retrying_the_turn() {
    local_handoff("LocalHandoff.test_closed_output");
}

fn local_handoff(case: &str) {
    let status = std::process::Command::new("python3")
        .args(["-IB", "tests/support/local_handoff.py", case])
        .env("CODEPURSUIT_BIN", env!("CARGO_BIN_EXE_codepursuit"))
        .status()
        .expect("start local handoff driver");
    assert!(status.success(), "{case} exited with {status}");
}
