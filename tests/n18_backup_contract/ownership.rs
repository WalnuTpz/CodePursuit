use super::*;
use codepursuit::{BuiltinToolPolicy, SessionApproval, SessionRuntime, WorkspaceInstructionPolicy};
use codepursuit_core::JournalCommit;
use codepursuit_protocol::{
    EffectOutcome, ReviewOutcomeCommittedPayload, ReviewStartedPayload, ToolResult,
    ToolResultInjectionBoundary, ToolResultSensitivity,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::process::Output;

const WORKSPACE: &str = "n18-backup-workspace";
const FINDING: &str = "The local review found a missing boundary check.";

struct Project {
    config: PathBuf,
    database: PathBuf,
    workspace: PathBuf,
    session: SessionId,
}

fn project(root: &Path, name: &str, filename: &str) -> Project {
    let config = root.join(format!("{name}.json"));
    let database = root.join(filename);
    let workspace = root.join(name);
    let session = SessionId::new(name).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let managed = ManagedWorkspace::open(&workspace, WorkspaceId::new(WORKSPACE).unwrap()).unwrap();
    let mut journal = if database.exists() {
        SqliteRuntimeJournal::create_in_database(&database, session.clone())
    } else {
        SqliteRuntimeJournal::create(&database, session.clone())
    }
    .unwrap();
    journal.bind_workspace_root(managed.binding()).unwrap();
    journal.bind_session_descriptor(&descriptor()).unwrap();
    write_config(&config, &database, &workspace, &session);
    Project {
        config,
        database,
        workspace,
        session,
    }
}

fn completed_review(project: &Project) -> (SessionId, PathBuf) {
    let turn = TurnId::new("local-review-turn").unwrap();
    let task = "inspect both project files";
    let identity = serde_json::to_vec(&(project.session.as_str(), turn.as_str(), task)).unwrap();
    let digest = format!("{:x}", Sha256::digest(identity));
    let child_id = SessionId::new(format!("research-{digest}")).unwrap();
    let child_database = project
        .database
        .with_added_extension("research-data")
        .join(format!("{digest}.db"));
    let review = ReviewStartedPayload {
        turn_id: turn.clone(),
        workspace_id: WorkspaceId::new(WORKSPACE).unwrap(),
        target: "worktree (unstaged + untracked)".to_owned(),
        task: task.to_owned(),
        scope: "worktree".to_owned(),
        resolved_base: None,
        resolved_head: None,
        branch: None,
        selected_paths: vec!["note.txt".to_owned(), "lib.rs".to_owned()],
        child_session_id: child_id.clone(),
        provider: "fixture".to_owned(),
        model: "n18-model".to_owned(),
    };
    let grant = json!({
        "parent_session_id": project.session,
        "parent_review_turn_id": turn,
        "parent_target": review.target,
        "parent_intent": "local-review",
        "grant": {
            "origin": "direct_local_review",
            "workspace_id": review.workspace_id,
            "target": review.target,
            "scope": review.scope,
            "selected_paths": review.selected_paths
        }
    });
    let mut parent =
        SqliteRuntimeJournal::open(&project.database, project.session.clone()).unwrap();
    assert_eq!(
        parent
            .commit_review_started(
                CommandId::new("start-review").unwrap(),
                parent.projection().revision(),
                review,
            )
            .unwrap(),
        JournalCommit::Committed
    );
    let mut child = SessionRuntime::create(
        &child_database,
        &project.workspace,
        child_id.clone(),
        WorkspaceId::new(WORKSPACE).unwrap(),
        &descriptor()
            .with_configuration_snapshot(grant.to_string())
            .unwrap(),
        BuiltinToolPolicy::Research,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let mut provider = scripted_tools::ScriptedProvider {
        final_text: Some(FINDING),
        ..Default::default()
    };
    scripted_tools::run(&mut child, &mut provider);
    drop(child);
    let result = ToolResult::json(
        json!({
            "schema_version": 1, "child_session_id": child_id, "summary": FINDING,
            "model_requests": provider.requests.len(), "tool_calls": 0, "usage": []
        })
        .to_string(),
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::UntrustedExternal,
    )
    .unwrap();
    assert_eq!(
        parent
            .commit_review_outcome(
                CommandId::new("finish-review").unwrap(),
                parent.projection().revision(),
                ReviewOutcomeCommittedPayload {
                    turn_id: turn,
                    outcome: EffectOutcome::Applied,
                    result: Some(result),
                },
            )
            .unwrap(),
        JournalCommit::Committed
    );
    (child_id, child_database)
}

fn cli(action: &str, input: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_codepursuit"));
    command
        .arg(action)
        .arg(if action == "restore" {
            "--from"
        } else {
            "--config"
        })
        .arg(input)
        .arg("--json")
        .env_remove("CODEPURSUIT_N18_UNUSED_CREDENTIAL");
    command
}

fn success(output: Output) -> Value {
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn copy_data(action: &str, input: &Path, output: &Path, count: usize) {
    let report = success(
        cli(action, input)
            .arg("--output")
            .arg(output)
            .output()
            .unwrap(),
    );
    assert_eq!(report["databases"], count, "{action}: {report}");
    assert_eq!(report["sessions"], count, "{action}: {report}");
}

fn inspect_parent(config: &Path, session: &SessionId) -> Value {
    let parent = success(
        cli("inspect", config)
            .arg(session.as_str())
            .output()
            .unwrap(),
    );
    assert_eq!(parent["session_id"], session.as_str());
    parent
}

fn inspect_child(config: &Path, child: &SessionId) -> Output {
    cli("inspect", config)
        .args(["--research", child.as_str()])
        .output()
        .unwrap()
}

fn assert_child_history(config: &Path, child: &SessionId) {
    let history = success(inspect_child(config, child));
    assert_eq!(history["session_id"], child.as_str());
    let answer = &history["items"].as_array().unwrap().last().unwrap()["content"];
    assert_eq!(answer["kind"], "assistant");
    assert_eq!(answer["value"]["text"], FINDING);
}

#[test]
fn completed_review_restores_parent_and_child_without_source_data() {
    let directory = TestDirectory::new();
    let root = directory.path();
    let source = root.join("source");
    let project = project(&source, "reviewed", "session.db");
    let (child, _) = completed_review(&project);
    let backup = root.join("backup");
    copy_data("backup", &project.config, &backup, 2);
    fs::rename(&source, root.join("offline")).unwrap();
    let restored = root.join("restored");
    copy_data("restore", &backup, &restored, 2);
    let config = restored.join("config.json");
    let parent = inspect_parent(&config, &project.session);
    let review = &parent["items"][0]["content"]["value"];
    assert_eq!(review["child_session_id"], child.as_str());
    assert_eq!(review["state"], "completed");
    assert_child_history(&config, &child);
}

#[test]
fn missing_completed_review_child_blocks_backup_publication() {
    let directory = TestDirectory::new();
    let root = directory.path();
    let project = project(root, "reviewed", "session.db");
    let (child, database) = completed_review(&project);
    let moved = root.join("offline");
    fs::rename(database.parent().unwrap(), &moved).unwrap();
    let backup = root.join("backup");
    let output = cli("backup", &project.config)
        .arg("--output")
        .arg(&backup)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert!(!backup.exists());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(child.as_str()),
        "{output:?}"
    );
    assert!(moved.join(database.file_name().unwrap()).is_file());
}

#[test]
fn same_stem_database_without_reviews_backs_up_only_its_own_session() {
    let directory = TestDirectory::new();
    let root = directory.path();
    let reviewed = project(root, "reviewed", "session.db");
    let (child, database) = completed_review(&reviewed);
    let other = project(root, "other", "session.sqlite");
    let backup = root.join("backup");
    copy_data("backup", &other.config, &backup, 1);
    let foreign = backup
        .join("data")
        .join(database.strip_prefix(root).unwrap());
    assert!(!foreign.exists());
    assert!(!sibling_cas(&foreign).exists());
    let restored = root.join("restored");
    copy_data("restore", &backup, &restored, 1);
    let config = restored.join("config.json");
    let parent = inspect_parent(&config, &other.session);
    assert_eq!(parent["items"], json!([]));
    let missing = inspect_child(&config, &child);
    assert_eq!(missing.status.code(), Some(3), "{missing:?}");
    assert_child_history(&reviewed.config, &child);
}

#[test]
fn legacy_review_uses_its_grant_without_collecting_the_shared_directory() {
    let directory = TestDirectory::new();
    let root = directory.path();
    let reviewed = project(root, "reviewed", "session.db");
    fs::copy(&reviewed.config, root.join("session.json")).unwrap();
    let (child, database) = completed_review(&reviewed);
    let legacy = root.join("session.research");
    fs::rename(database.parent().unwrap(), &legacy).unwrap();
    let original = legacy.join(database.file_name().unwrap());
    let original_bytes = fs::read(&original).unwrap();
    let unrelated = legacy.join("other.db.cas");
    fs::create_dir(&unrelated).unwrap();
    fs::write(unrelated.join("note"), b"unrelated").unwrap();

    let backup = root.join("backup");
    copy_data("backup", &reviewed.config, &backup, 2);
    assert!(!backup.join("data/session.research").exists());
    assert!(
        !backup
            .join("data/session.db.research-data/other.db.cas")
            .exists()
    );
    let restored = root.join("restored");
    copy_data("restore", &backup, &restored, 2);
    assert_child_history(&restored.join("config.json"), &child);
    assert_eq!(fs::read(&original).unwrap(), original_bytes);
    assert_eq!(fs::read(unrelated.join("note")).unwrap(), b"unrelated");

    let _second = project(root, "other", "session.sqlite");
    let ambiguous = root.join("ambiguous");
    let err = backup_data(&reviewed.config, &ambiguous).unwrap_err();
    assert!(err.to_string().contains(child.as_str()), "{err}");
    assert!(!ambiguous.exists());
    assert_eq!(fs::read(&original).unwrap(), original_bytes);
}

#[test]
fn identical_review_ids_cannot_import_a_different_project_workspace() {
    let directory = TestDirectory::new();
    let root = directory.path();
    let first = project(&root.join("first"), "reviewed", "session.db");
    let second = project(&root.join("second"), "reviewed", "session.db");
    let (child, first_db) = completed_review(&first);
    let (same_child, second_db) = completed_review(&second);
    assert_eq!(child, same_child);
    let foreign = fs::read(&second_db).unwrap();
    fs::rename(first_db.parent().unwrap(), root.join("offline")).unwrap();
    fs::rename(second_db.parent().unwrap(), first_db.parent().unwrap()).unwrap();
    let backup = root.join("backup");
    let err = backup_data(&first.config, &backup).unwrap_err();
    assert!(err.to_string().contains(child.as_str()), "{err}");
    assert!(!backup.exists());
    assert_eq!(fs::read(first_db).unwrap(), foreign);
}

#[test]
fn deleting_a_review_preserves_same_id_children_from_different_workspaces() {
    use codepursuit::{SessionDeleteRequest, SessionDeleteStatus, delete_sessions};

    let directory = TestDirectory::new();
    let root = directory.path();
    let first = project(&root.join("first"), "reviewed", "session.db");
    let second = project(&root.join("second"), "reviewed", "session.db");
    let (child, first_db) = completed_review(&first);
    let (same_child, second_db) = completed_review(&second);
    assert_eq!(child, same_child);
    let legacy = first.database.with_extension("research");
    fs::rename(first_db.parent().unwrap(), &legacy).unwrap();
    fs::rename(second_db.parent().unwrap(), first_db.parent().unwrap()).unwrap();

    let check_blocked = |expected: &str| {
        let preview = delete_sessions(
            &first.config,
            SessionDeleteRequest::Preview {
                session_id: first.session.clone(),
            },
        )
        .unwrap();
        let applied = delete_sessions(
            &first.config,
            SessionDeleteRequest::Apply {
                session_id: first.session.clone(),
                confirm_scope: preview.scope_token.clone().unwrap_or_default(),
                discard_unresolved: true,
            },
        )
        .unwrap();
        assert!(
            first_db.exists(),
            "another project's child was deleted: preview={preview:?}, apply={applied:?}"
        );
        for report in [preview, applied] {
            assert_eq!(report.status, SessionDeleteStatus::Blocked, "{report:?}");
            let reason = report.blockers.join(" ");
            assert!(
                reason.contains(child.as_str()) && reason.contains(expected),
                "{reason}"
            );
        }
        inspect_parent(&first.config, &first.session);
    };
    check_blocked("legacy");
    let saved = root.join("saved");
    fs::rename(&legacy, &saved).unwrap();
    check_blocked("workspace");

    fs::rename(first_db.parent().unwrap(), second_db.parent().unwrap()).unwrap();
    fs::rename(saved, first_db.parent().unwrap()).unwrap();
    assert_child_history(&first.config, &child);
    assert_child_history(&second.config, &child);
}

#[test]
fn deleted_review_empty_cas_does_not_block_a_surviving_session() {
    use codepursuit::{SessionDeleteRequest, SessionDeleteStatus, delete_sessions};
    let directory = TestDirectory::new();
    let root = directory.path();
    let reviewed = project(root, "reviewed", "session.db");
    let (_, child) = completed_review(&reviewed);
    let survivor = project(root, "survivor", "session.db");
    let session_id = reviewed.session;
    let preview = delete_sessions(
        &survivor.config,
        SessionDeleteRequest::Preview {
            session_id: session_id.clone(),
        },
    )
    .unwrap();
    assert_eq!(preview.status, SessionDeleteStatus::Preview, "{preview:?}");
    let applied = delete_sessions(
        &survivor.config,
        SessionDeleteRequest::Apply {
            session_id,
            confirm_scope: preview.scope_token.unwrap(),
            discard_unresolved: true,
        },
    )
    .unwrap();
    assert_eq!(applied.status, SessionDeleteStatus::Deleted, "{applied:?}");
    assert!(!child.exists());
    let cas = sibling_cas(&child);
    assert!(cas.join("marker-v1").is_file());
    let backup = root.join("backup");
    copy_data("backup", &survivor.config, &backup, 1);
    copy_data("restore", &backup, &root.join("restored"), 1);
    assert!(!backup.join("data/session.db.research-data").exists());
    fs::write(cas.join("objects/unclaimed"), b"must be preserved").unwrap();
    let blocked = root.join("blocked");
    assert!(backup_data(&survivor.config, &blocked).is_err());
    assert!(!blocked.exists());
    assert_eq!(
        fs::read(cas.join("objects/unclaimed")).unwrap(),
        b"must be preserved"
    );
}

#[test]
fn restore_rechecks_the_parent_inventory_and_rejects_unowned_data() {
    let directory = TestDirectory::new();
    let root = directory.path();
    let reviewed = project(root, "reviewed", "session.db");
    let (child, database) = completed_review(&reviewed);
    let backup = root.join("backup");
    copy_data("backup", &reviewed.config, &backup, 2);
    let saved = backup
        .join("data")
        .join(database.strip_prefix(root).unwrap());
    let output = root.join("restore");
    let foreign = saved.with_file_name("other.db.cas");
    fs::create_dir(&foreign).unwrap();
    fs::write(foreign.join("note"), b"unrelated").unwrap();
    let err = restore_data(&backup, &output).unwrap_err();
    assert!(err.to_string().contains("other.db.cas"), "{err}");
    assert!(!output.exists());
    fs::rename(&foreign, root.join("preserved")).unwrap();
    fs::rename(&saved, root.join("offline.db")).unwrap();
    let err = restore_data(&backup, &output).unwrap_err();
    assert!(err.to_string().contains(child.as_str()), "{err}");
    assert!(!output.exists());
    assert_child_history(&reviewed.config, &child);
}

#[test]
fn a_child_database_with_the_right_name_still_needs_the_matching_grant() {
    let directory = TestDirectory::new();
    let root = directory.path();
    let reviewed = project(root, "reviewed", "session.db");
    let (child, database) = completed_review(&reviewed);
    fs::rename(&database, root.join("original.db")).unwrap();
    fs::rename(sibling_cas(&database), root.join("original.cas")).unwrap();
    let mut different = SqliteRuntimeJournal::create(&database, child.clone()).unwrap();
    let grant = json!({
        "parent_session_id": "other-project",
        "parent_review_turn_id": "local-review-turn",
        "parent_intent": "local-review",
        "grant": {"origin": "direct_local_review"}
    });
    different
        .bind_session_descriptor(
            &descriptor()
                .with_configuration_snapshot(grant.to_string())
                .unwrap(),
        )
        .unwrap();
    drop(different);
    let backup = root.join("backup");
    let err = backup_data(&reviewed.config, &backup).unwrap_err();
    assert!(err.to_string().contains(child.as_str()), "{err}");
    assert!(!backup.exists());
    assert!(database.is_file());
}
