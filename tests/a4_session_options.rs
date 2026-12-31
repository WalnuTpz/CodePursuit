//! Configuration defaults and saved request options can differ on the same connection.
#![cfg(target_os = "linux")]

use rustix::pty::{OpenptFlags, grantpt, ioctl_tiocgptpeer, openpt, unlockpt};
use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::Write;
use std::process::{Command, Output};

fn checked(command: &mut Command) -> Output {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{command:?}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn exercise(kind: &str, option: &str, saved: Option<&str>, loaded: Option<&str>) {
    let home = tempfile::tempdir().unwrap();
    let workspace = home.path().join("project");
    fs::create_dir(&workspace).unwrap();
    let path = home.path().join("config.json");
    let mut config = json!({
        "schema_version": 2, "session_id": "original", "workspace_id": "example",
        "database_path": home.path().join("sessions.db"), "workspace_root": workspace,
        "provider": {
            "kind": kind, "origin": "https://127.0.0.1:1", "base_path": "/v1",
            "destination_fingerprint": "fixture", "account_profile": "fixture",
            "api_revision": "fixture-v1", "model": "model-a",
            "transport_options_fingerprint": "fixture", "credential_env": "FIXTURE_KEY"
        },
        "builtin_policy": "read_only", "approval_policy": "deny", "instruction_policy": "disabled",
        "egress": {"expires_at_unix_ms": u64::MAX}
    });
    if let Some(value) = saved {
        config["provider"][option] = json!(value);
    }
    fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    let cli = |name: &str| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_codepursuit"));
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home.path())
            .env("FIXTURE_KEY", "synthetic")
            .current_dir(&workspace)
            .arg(name);
        cmd
    };
    let disclose = |existing: bool| {
        let mut cmd = cli("headless");
        cmd.arg(&path);
        if existing {
            cmd.args(["--session", "original"]);
        }
        let stdout = checked(&mut cmd).stdout;
        let first: Value =
            serde_json::from_slice(stdout.split(|b| *b == b'\n').next().unwrap()).unwrap();
        assert_eq!(first["kind"], "invocation.disclosure");
        assert_eq!(first["session_id"], "original");
        assert_eq!(first["payload"]["schema_version"], 5);
        first["payload"]["provider"].clone()
    };
    let initial = disclose(false);
    let key = format!("provider.{option}");
    match loaded {
        Some(value) => checked(
            cli("config")
                .args(["set", "--config"])
                .arg(&path)
                .args([&key, value]),
        ),
        None => checked(
            cli("config")
                .args(["unset", "--config"])
                .arg(&path)
                .arg(&key),
        ),
    };
    let changed: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        changed["provider"].get(option),
        loaded.map(Value::from).as_ref()
    );
    let reopened = disclose(true);

    // A terminal stdin selects slash commands. No prompt is sent to a Provider.
    let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
    let mut master = File::from(openpt(flags).unwrap());
    grantpt(&master).unwrap();
    unlockpt(&master).unwrap();
    let slave = ioctl_tiocgptpeer(&master, flags).unwrap();
    master
        .write_all(b"/config preview\n/config keep\n/model model-b\n/status\n/config preview\n/config new\n/status\n/exit\n")
        .unwrap();
    let output = checked(
        cli("resume")
            .arg("--config")
            .arg(&path)
            .arg("original")
            .stdin(slave),
    );
    let screen = String::from_utf8(output.stderr).unwrap();
    let (original, fresh) = screen
        .split_once("Configuration adopted in new Session ")
        .unwrap_or_else(|| panic!("{screen}"));
    let switched = disclose(true);
    let inspect = checked(
        cli("inspect")
            .args(["--json", "--config"])
            .arg(&path)
            .arg("original")
            .env_remove("FIXTURE_KEY"),
    );
    let view: Value = serde_json::from_slice(&inspect.stdout).unwrap();
    let requested = format!("requested_{option}");
    let expected = saved.map(Value::from);
    assert_eq!(view.get(&requested), expected.as_ref());
    assert!(view["current_attempt"].is_null());
    for (provider, model) in [
        (&initial, "model-a"),
        (&reopened, "model-a"),
        (&switched, "model-b"),
    ] {
        assert_eq!(provider["model"], model, "{screen}");
        assert_eq!(provider.get(option), expected.as_ref(), "{provider}");
    }
    let saved = saved.unwrap_or("not specified");
    let loaded = loaded.unwrap_or("not specified");
    let invocation = original
        .lines()
        .find(|line| line.starts_with("[invocation "))
        .unwrap();
    assert!(
        invocation.contains(&format!("{requested}={saved}")),
        "{invocation}"
    );
    for line in [
        "Configuration preview discarded".to_owned(),
        format!("model={kind}/model-b source=saved Session settings"),
        format!("{requested}={saved} source=saved Session settings"),
        format!("loaded configuration {option}={loaded}"),
    ] {
        assert!(original.contains(&line), "missing {line}\n{original}");
    }
    for line in [
        format!("model={kind}/model-a source=saved Session settings"),
        format!("{requested}={loaded} source=saved Session settings"),
    ] {
        assert!(fresh.contains(&line), "missing {line}\n{fresh}");
    }
}

#[test]
fn messages_speed_survives_configuration_and_model_changes() {
    for (saved, loaded) in [
        (Some("fast"), Some("standard")),
        (Some("standard"), Some("fast")),
        (None, Some("fast")),
        (Some("fast"), None),
    ] {
        exercise("anthropic", "anthropic_speed", saved, loaded);
    }
}

#[test]
fn responses_service_tier_survives_configuration_and_model_changes() {
    for (saved, loaded) in [
        (Some("priority"), Some("default")),
        (Some("default"), Some("priority")),
        (None, Some("priority")),
        (Some("priority"), None),
    ] {
        exercise("openai", "service_tier", saved, loaded);
    }
}
