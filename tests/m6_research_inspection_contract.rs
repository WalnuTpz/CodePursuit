use codepursuit_core::{JournalCommit, ReducerAction, ReducerCommand, SemanticLedgerEntry, reduce};
use codepursuit_protocol::{CommandId, SessionId, TurnId};
use codepursuit_storage::SqliteRuntimeJournal;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

fn codepursuit() -> Command {
    Command::new(env!("CARGO_BIN_EXE_codepursuit"))
}

#[test]
fn research_inspect_reads_the_child_journal_without_parent_database_or_credentials() {
    let directory = TestDirectory::new();
    let config_path = directory.path().join("config.json");
    let parent_database = directory.path().join("parent.db");
    write_config(&config_path, &parent_database);

    let digest = "0123456789abcdef".repeat(4);
    let research_session = SessionId::new(format!("research-{digest}")).unwrap();
    let research_database = parent_database
        .with_added_extension("research-data")
        .join(format!("{digest}.db"));
    std::fs::create_dir_all(research_database.parent().unwrap()).unwrap();
    let mut journal =
        SqliteRuntimeJournal::create(&research_database, research_session.clone()).unwrap();
    let turn_id = TurnId::new("research-inspection-turn").unwrap();
    let revision = journal.projection().revision();
    let reduction = reduce(
        journal.projection(),
        ReducerCommand {
            expected_revision: revision,
            action: ReducerAction::StartTurn {
                turn_id: turn_id.clone(),
            },
        },
    )
    .unwrap();
    assert_eq!(
        journal
            .commit(
                CommandId::new("research-inspection-command").unwrap(),
                revision,
                reduction,
                vec![SemanticLedgerEntry::UserInputAccepted {
                    attachments: Vec::new(),
                    source: codepursuit_core::TurnInputSource::User,
                    turn_id,
                    input: "inspect the child evidence".to_owned(),
                }],
            )
            .unwrap(),
        JournalCommit::Committed
    );
    drop(journal);

    let output = codepursuit()
        .args(["inspect", "--config"])
        .arg(&config_path)
        .args(["--research", research_session.as_str(), "--json"])
        .env_remove("CODEPURSUIT_RESEARCH_INSPECTION_CREDENTIAL_MUST_NOT_BE_READ")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let inspected: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(inspected["session_id"], research_session.as_str());
    assert_eq!(
        inspected["items"][0]["content"]["value"]["text"],
        "inspect the child evidence"
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout)
            .contains("CODEPURSUIT_RESEARCH_INSPECTION_CREDENTIAL_MUST_NOT_BE_READ")
    );
    assert!(!parent_database.exists());
}

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-m6-research-inspection-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn write_config(path: &Path, database: &Path) {
    let config = json!({
        "schema_version": 2,
        "database_path": database,
        "workspace_root": database.parent().unwrap(),
        "session_id": "research-inspection-parent",
        "workspace_id": "research-inspection-workspace",
        "provider": {
            "kind": "openai",
            "origin": "https://provider.invalid",
            "base_path": "/v1",
            "destination_fingerprint": "research-inspection-destination-v1",
            "account_profile": "research-inspection-profile",
            "api_revision": "2026-08-24",
            "model": "research-inspection-model",
            "transport_options_fingerprint": "research-inspection-transport-v1",
            "credential_env": "CODEPURSUIT_RESEARCH_INSPECTION_CREDENTIAL_MUST_NOT_BE_READ"
        },
        "builtin_policy": "read_only",
        "approval_policy": "deny",
        "instruction_policy": "disabled",
        "egress": { "expires_at_unix_ms": u64::MAX }
    });
    std::fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();
}
