use codepursuit::{
    BuiltinToolPolicy, CancellableProviderPort, CliOptions, DataBackupReport, RunExit,
    SessionApproval, SessionRuntime, WorkspaceInstructionPolicy, backup_data, restore_data,
    serve_cli,
};
use codepursuit_core::{
    AccountProfileIdentity, CasSensitivity, InputAttachment, InputAttachmentPath,
    InputAttachmentSelection, JournalCommit, ProviderApiSurfaceV1, ProviderCancellationOutcome,
    ProviderEndpointV1, ProviderEvent, ProviderKind, ProviderModelIdentity, ProviderPort,
    ProviderRequest, ProviderTargetV1, ProviderTransportOptionsFingerprint, ReducerAction,
    ReducerCommand, RuntimePortError, SemanticLedgerEntry, TurnInputSource, reduce,
};
use codepursuit_platform::{ManagedWorkspace, ProcessCancellation};
use codepursuit_protocol::{
    CheckpointId, CommandId, EffectOutcome, ModelAttemptId, ReviewOutcomeCommittedPayload,
    ReviewStartedPayload, SessionId, TurnId, WorkspaceId,
};
use codepursuit_storage::{
    BackgroundCodingFileIdentity, BackgroundCodingMaterializationPolicy,
    BackgroundCodingObjectFormat, BackgroundCodingRootLifetime, BackgroundCodingRootSpec,
    BackgroundCodingSetupPhase, BackgroundCodingTaskSpec, BackgroundCodingTaskState,
    DeleteChildKind, FollowUpQueueKind, MutationBlobInput, SessionDescriptor, SqliteRuntimeJournal,
    backup_database,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::Cursor;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

const TEST_CREDENTIAL: &str = "CODEPURSUIT_N18_SESSION_DELETE_CREDENTIAL_MUST_NOT_BE_READ";

#[path = "n18_session_delete/retention.rs"]
mod retention;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-n18-session-delete-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn database(&self) -> PathBuf {
        self.path().join("runtime.db")
    }

    fn config(&self, database: &Path, default_session: &SessionId) -> PathBuf {
        self.config_at(&self.path().join("config.json"), database, default_session)
    }

    fn config_at(&self, path: &Path, database: &Path, default_session: &SessionId) -> PathBuf {
        let config = json!({
            "schema_version": 2,
            "database_path": database,
            "workspace_root": self.path().join("workspace-not-created-until-new"),
            "session_id": default_session,
            "workspace_id": "n18-session-delete-workspace",
            "provider": {
                "kind": "openai",
                "origin": "https://provider.invalid",
                "base_path": "/v1",
                "destination_fingerprint": "n18-session-delete-target",
                "api_revision": "2026-08-24",
                "model": "n18-session-delete-model",
                "transport_options_fingerprint": "n18-session-delete-transport",
                "credential_env": TEST_CREDENTIAL
            },
            "builtin_policy": "read_only",
            "approval_policy": "deny",
            "instruction_policy": "disabled",
            "egress": { "expires_at_unix_ms": u64::MAX }
        });
        fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();
        path.to_path_buf()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn descriptor(configuration_snapshot: &str) -> SessionDescriptor {
    SessionDescriptor::new(
        ProviderTargetV1::new(
            ProviderKind::new("fixture").unwrap(),
            ProviderEndpointV1::new("https://fixture.invalid", "/v1", "n18-delete-target").unwrap(),
            AccountProfileIdentity::Anonymous,
            ProviderApiSurfaceV1::new("fixture", "current").unwrap(),
            ProviderModelIdentity::new("n18-delete-model").unwrap(),
            ProviderTransportOptionsFingerprint::new("n18-delete-transport").unwrap(),
        ),
        configuration_snapshot,
    )
    .unwrap()
}

fn append_active_turn(journal: &mut SqliteRuntimeJournal, command: &str, turn: &str) {
    let revision = journal.projection().revision();
    let reduction = reduce(
        journal.projection(),
        ReducerCommand {
            expected_revision: revision,
            action: ReducerAction::StartTurn {
                turn_id: TurnId::new(turn).unwrap(),
            },
        },
    )
    .unwrap();
    assert_eq!(
        journal
            .commit(
                CommandId::new(command).unwrap(),
                revision,
                reduction,
                vec![SemanticLedgerEntry::UserInputAccepted {
                    turn_id: TurnId::new(turn).unwrap(),
                    source: TurnInputSource::User,
                    input: "fixture child turn".to_owned(),
                    attachments: Vec::new(),
                }],
            )
            .unwrap(),
        JournalCommit::Committed
    );
}

fn owner_lock_path(database: &Path) -> PathBuf {
    let mut name = database.file_name().unwrap().to_os_string();
    name.push(".owner.lock");
    database.with_file_name(name)
}

fn hold_owner(database: &Path) -> File {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(owner_lock_path(database))
        .unwrap();
    lock.try_lock().unwrap();
    lock
}

fn run_delete(config: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["sessions", "delete", "--config"])
        .arg(config)
        .args(["--json"])
        .args(arguments)
        .env_remove(TEST_CREDENTIAL)
        .output()
        .unwrap()
}

fn report(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "invalid JSON (status {:?}): {error}; stdout={} stderr={}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn session_ids(database: &Path) -> Vec<SessionId> {
    SqliteRuntimeJournal::list_sessions(database)
        .unwrap()
        .into_iter()
        .map(|entry| entry.session_id().clone())
        .collect()
}

fn sibling_cas(database: &Path) -> PathBuf {
    let mut name = database.file_name().unwrap().to_os_string();
    name.push(".cas");
    database.with_file_name(name)
}

fn create_pending_delete_with_queued_cas(
    database: &Path,
    session_id: SessionId,
) -> codepursuit_storage::PendingSessionDelete {
    let cas_root = sibling_cas(database);
    let mut journal =
        SqliteRuntimeJournal::create_in_database(database, session_id.clone()).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let path = InputAttachmentPath::new("pending.txt").unwrap();
    let input = MutationBlobInput::new(
        b"N18 nested pending CAS candidate".to_vec(),
        "text/plain",
        CasSensitivity::Workspace,
    )
    .unwrap();
    let reference = journal.publish_input_attachment(&cas_root, &input).unwrap();
    journal
        .enqueue_follow_up(
            "PRIVATE_NESTED_PENDING_BODY_MARKER".to_owned(),
            vec![InputAttachmentSelection::whole_file(path.clone())],
            vec![InputAttachment::new(path, reference).unwrap()],
            FollowUpQueueKind::FollowUp,
        )
        .unwrap();
    drop(journal);

    let scope = SqliteRuntimeJournal::delete_scope(database, &session_id).unwrap();
    let preview = SqliteRuntimeJournal::preview_session_delete(scope, &[]).unwrap();
    SqliteRuntimeJournal::apply_session_delete(
        database,
        &session_id,
        &preview.children,
        &preview.scope_token,
        true,
    )
    .unwrap()
}

#[test]
fn binary_delete_rejects_stale_scope_then_removes_descendants_and_allows_new_after_last() {
    let fixture = Fixture::new();
    let database = fixture.database();
    let root = SessionId::new("n18-delete-root").unwrap();
    let selected = SessionId::new("n18-delete-selected").unwrap();
    let descendant = SessionId::new("n18-delete-descendant").unwrap();
    let seed_workspace_root = fixture.path().join("seed-workspace");
    fs::create_dir(&seed_workspace_root).unwrap();
    let seed_workspace = ManagedWorkspace::open(
        &seed_workspace_root,
        WorkspaceId::new("n18-delete-seed-workspace").unwrap(),
    )
    .unwrap();

    let mut journal = SqliteRuntimeJournal::create(&database, root.clone()).unwrap();
    journal.bind_session_descriptor(&descriptor("{}")).unwrap();
    journal
        .bind_workspace_root(seed_workspace.binding())
        .unwrap();
    let root_checkpoint = CheckpointId::new("n18-delete-root-checkpoint").unwrap();
    journal
        .create_checkpoint(root_checkpoint.clone(), journal.projection().revision())
        .unwrap();
    drop(journal);

    let mut selected_journal =
        SqliteRuntimeJournal::fork_from_checkpoint(&database, root_checkpoint, selected.clone())
            .unwrap();
    selected_journal
        .save_input_draft("PRIVATE_DRAFT_BODY_MARKER".to_owned(), Vec::new())
        .unwrap();
    assert_eq!(
        selected_journal.input_draft().unwrap().unwrap().input,
        "PRIVATE_DRAFT_BODY_MARKER"
    );
    let selected_checkpoint = CheckpointId::new("n18-delete-selected-checkpoint").unwrap();
    selected_journal
        .create_checkpoint(
            selected_checkpoint.clone(),
            selected_journal.projection().revision(),
        )
        .unwrap();
    drop(selected_journal);
    drop(
        SqliteRuntimeJournal::fork_from_checkpoint(
            &database,
            selected_checkpoint,
            descendant.clone(),
        )
        .unwrap(),
    );

    let config = fixture.config(&database, &selected);
    let config_before = fs::read(&config).unwrap();
    let busy_main = hold_owner(&database);
    let blocked = run_delete(&config, &["--preview", selected.as_str()]);
    assert!(
        !blocked.status.success(),
        "a busy main owner must block deletion"
    );
    drop(busy_main);

    let preview_output = run_delete(&config, &["--preview", selected.as_str()]);
    assert!(
        preview_output.status.success(),
        "{}",
        String::from_utf8_lossy(&preview_output.stderr)
    );
    let preview = report(&preview_output);
    assert_eq!(preview["status"], "preview");
    assert_eq!(preview["configured_default_deleted"], true);
    let selected_ids = preview["selected_session_ids"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    assert!(selected_ids.contains(&selected.as_str()));
    assert!(selected_ids.contains(&descendant.as_str()));
    let preview_text = format!(
        "{}{}",
        String::from_utf8_lossy(&preview_output.stdout),
        String::from_utf8_lossy(&preview_output.stderr)
    );
    assert!(!preview_text.contains("PRIVATE_DRAFT_BODY_MARKER"));
    assert!(!preview_text.contains("DRAFT_BODY_MARKER"));
    assert!(
        !fixture
            .path()
            .join("workspace-not-created-until-new")
            .exists()
    );
    let token = preview["scope_token"].as_str().unwrap().to_owned();

    let mut selected_journal = SqliteRuntimeJournal::open(&database, selected.clone()).unwrap();
    selected_journal
        .save_input_draft("DRAFT_BODY_MARKER after preview".to_owned(), Vec::new())
        .unwrap();
    drop(selected_journal);
    let stale = run_delete(
        &config,
        &["--apply", "--confirm-scope", &token, selected.as_str()],
    );
    assert_eq!(stale.status.code(), Some(4));
    let stale_report = report(&stale);
    assert_eq!(stale_report["status"], "blocked");
    assert_eq!(
        session_ids(&database).len(),
        3,
        "stale confirmation must not delete rows"
    );

    let preview = report(&run_delete(&config, &["--preview", selected.as_str()]));
    let fresh_token = preview["scope_token"].as_str().unwrap();
    let applied = run_delete(
        &config,
        &["--apply", "--confirm-scope", fresh_token, selected.as_str()],
    );
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    let applied = report(&applied);
    assert_eq!(applied["status"], "deleted");
    assert_eq!(applied["configured_default_deleted"], true);
    assert_eq!(session_ids(&database), vec![root.clone()]);

    let last_preview = report(&run_delete(&config, &["--preview", root.as_str()]));
    let last_token = last_preview["scope_token"].as_str().unwrap();
    let last = run_delete(
        &config,
        &["--apply", "--confirm-scope", last_token, root.as_str()],
    );
    assert!(
        last.status.success(),
        "{}",
        String::from_utf8_lossy(&last.stderr)
    );
    assert_eq!(report(&last)["status"], "deleted");
    assert!(session_ids(&database).is_empty());
    assert_eq!(
        fs::read(&config).unwrap(),
        config_before,
        "deletion must leave config intact"
    );

    let workspace = fixture.path().join("workspace-not-created-until-new");
    fs::create_dir(&workspace).unwrap();
    let new = run_new_cli_in_pty(Path::new(env!("CARGO_BIN_EXE_codepursuit")), &config);
    assert!(
        new.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&new.stdout),
        String::from_utf8_lossy(&new.stderr)
    );
    assert!(String::from_utf8_lossy(&new.stdout).contains("New Session:"));
    let after_new = session_ids(&database);
    assert_eq!(after_new.len(), 1);
    assert_ne!(after_new[0], selected);
}

const NEW_CLI_PTY_DRIVER: &str = r#"
import fcntl, os, pty, select, struct, subprocess, sys, termios, time
master, slave = pty.openpty()
fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", 100, 30, 0, 0))
def controlling_tty():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)
env = os.environ.copy()
env["CODEPURSUIT_N18_SESSION_DELETE_CREDENTIAL_MUST_NOT_BE_READ"] = "synthetic-fixture-only"
child = subprocess.Popen(
    [sys.argv[1], "new", "--config", sys.argv[2], "--cli"],
    stdin=slave, stdout=slave, stderr=slave, close_fds=True, env=env,
    preexec_fn=controlling_tty,
)
os.close(slave)
output = bytearray()

def fail(message):
    sys.stdout.buffer.write(output)
    sys.stdout.flush()
    raise RuntimeError(message + ": " + repr(bytes(output[-5000:])))

deadline = time.monotonic() + 10
ready = False
while time.monotonic() < deadline:
    ready, _, _ = select.select([master], [], [], 0.1)
    if ready:
        try:
            chunk = os.read(master, 65536)
        except OSError:
            break
        if not chunk:
            break
        output.extend(chunk)
        if b"New Session:" in output and b"You > " in output:
            break
    if child.poll() is not None:
        break
if child.poll() is not None or b"You > " not in output:
    fail("codepursuit new did not reach its interactive CLI prompt")

os.write(master, b"/quit\n")
exit_deadline = time.monotonic() + 5
while child.poll() is None and time.monotonic() < exit_deadline:
    if select.select([master], [], [], 0.1)[0]:
        try:
            output.extend(os.read(master, 65536))
        except OSError:
            break
if child.poll() is None:
    os.write(master, b"\x04")
    try:
        child.wait(timeout=4)
    except subprocess.TimeoutExpired:
        child.terminate()
        try:
            child.wait(timeout=2)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()
        fail("codepursuit new did not exit after /quit or terminal EOF")
if child.returncode != 0:
    fail("codepursuit new exited unsuccessfully")
sys.stdout.buffer.write(output)
sys.exit(child.returncode)
"#;

fn run_new_cli_in_pty(binary: &Path, config: &Path) -> Output {
    Command::new("python3")
        .args(["-c", NEW_CLI_PTY_DRIVER])
        .arg(binary)
        .arg(config)
        .env_remove(TEST_CREDENTIAL)
        .output()
        .unwrap()
}

#[test]
fn inherited_fork_keeps_ancestor_child_and_busy_or_unresolved_child_blocks_parent_delete() {
    let fork = SessionId::new("n18-delete-review-fork").unwrap();
    let DirectReviewChildFixture {
        fixture: _fixture,
        database,
        parent,
        review_task,
        checkpoint,
        child_id,
        child_database,
        parent_config: config,
        ..
    } = direct_review_child_fixture("inherited");

    let fork_journal =
        SqliteRuntimeJournal::fork_from_checkpoint(&database, checkpoint, fork.clone()).unwrap();
    assert!(fork_journal.ledger().iter().any(|entry| {
        matches!(entry, SemanticLedgerEntry::ReviewStarted { review }
            if review.child_session_id == child_id
                && review.task == review_task)
    }));
    drop(fork_journal);

    let mut child = SqliteRuntimeJournal::open(&child_database, child_id.clone()).unwrap();
    append_active_turn(
        &mut child,
        "n18-nested-pending-inherited-child-start",
        "n18-nested-pending-inherited-child-active-turn",
    );
    drop(child);

    let fork_preview = report(&run_delete(&config, &["--preview", fork.as_str()]));
    assert_eq!(fork_preview["status"], "preview");
    assert_eq!(fork_preview["selected_session_ids"], json!([fork.as_str()]));
    assert!(
        fork_preview["child_research_ids"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let fork_token = fork_preview["scope_token"].as_str().unwrap();
    let fork_deleted = run_delete(
        &config,
        &["--apply", "--confirm-scope", fork_token, fork.as_str()],
    );
    assert!(
        fork_deleted.status.success(),
        "{}",
        String::from_utf8_lossy(&fork_deleted.stderr)
    );
    assert_eq!(report(&fork_deleted)["status"], "deleted");
    assert_eq!(session_ids(&database), vec![parent.clone()]);
    assert!(
        child_database.exists(),
        "fork deletion must retain the ancestor's child database"
    );

    let child_lock = hold_owner(&child_database);
    let busy_child = run_delete(&config, &["--preview", parent.as_str()]);
    assert_eq!(busy_child.status.code(), Some(4));
    assert_eq!(report(&busy_child)["status"], "blocked");
    drop(child_lock);

    let parent_preview_output = run_delete(&config, &["--preview", parent.as_str()]);
    assert!(
        parent_preview_output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&parent_preview_output.stdout),
        String::from_utf8_lossy(&parent_preview_output.stderr)
    );
    let parent_preview = report(&parent_preview_output);
    assert_eq!(
        parent_preview["child_research_ids"],
        json!([child_id.as_str()])
    );
    assert_eq!(parent_preview["unresolved_counts"]["active_turn"], 1);
    let output_text = format!(
        "{}{}",
        String::from_utf8_lossy(&parent_preview_output.stdout),
        String::from_utf8_lossy(&parent_preview_output.stderr)
    );
    assert!(!output_text.contains("PRIVATE_REVIEW_TASK_MARKER"));
    let parent_token = parent_preview["scope_token"].as_str().unwrap();

    let rejected = run_delete(
        &config,
        &["--apply", "--confirm-scope", parent_token, parent.as_str()],
    );
    assert_eq!(rejected.status.code(), Some(4));
    assert_eq!(report(&rejected)["status"], "blocked");
    assert!(child_database.exists());
    assert_eq!(session_ids(&database), vec![parent.clone()]);

    let discarded = run_delete(
        &config,
        &[
            "--apply",
            "--confirm-scope",
            parent_token,
            "--discard-unresolved",
            parent.as_str(),
        ],
    );
    assert!(
        discarded.status.success(),
        "{}",
        String::from_utf8_lossy(&discarded.stderr)
    );
    let discarded = report(&discarded);
    assert_eq!(discarded["status"], "deleted");
    assert_eq!(discarded["configured_default_deleted"], true);
    assert!(!child_database.exists());
    assert!(session_ids(&database).is_empty());
}

fn direct_review_child_id(parent: &SessionId, turn: &TurnId, task: &str) -> SessionId {
    let identity = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(parent.as_str(), turn.as_str(), task)).unwrap())
    );
    SessionId::new(format!("research-{identity}")).unwrap()
}

struct DirectReviewChildFixture {
    fixture: Fixture,
    database: PathBuf,
    parent: SessionId,
    review_task: &'static str,
    checkpoint: CheckpointId,
    child_id: SessionId,
    child_database: PathBuf,
    parent_config: PathBuf,
}

fn direct_review_child_fixture(label: &str) -> DirectReviewChildFixture {
    review_child_fixture(label, true)
}

fn review_child_fixture(label: &str, bind_workspace: bool) -> DirectReviewChildFixture {
    let fixture = Fixture::new();
    let database = fixture.database();
    let parent = SessionId::new(format!("n18-nested-pending-{label}-parent")).unwrap();
    let review_turn = TurnId::new(format!("n18-nested-pending-{label}-turn")).unwrap();
    let review_task = "PRIVATE_REVIEW_TASK_MARKER inspect locally";
    let child_id = direct_review_child_id(&parent, &review_turn, review_task);
    let child_database = database.with_added_extension("research-data").join(format!(
        "{}.db",
        child_id.as_str().strip_prefix("research-").unwrap()
    ));
    fs::create_dir_all(child_database.parent().unwrap()).unwrap();
    let workspace_root = fixture.path().join(format!("{label}-workspace"));
    fs::create_dir(&workspace_root).unwrap();
    let workspace = ManagedWorkspace::open(
        &workspace_root,
        WorkspaceId::new(format!("n18-nested-pending-{label}-workspace")).unwrap(),
    )
    .unwrap();

    let mut journal = SqliteRuntimeJournal::create(&database, parent.clone()).unwrap();
    journal.bind_session_descriptor(&descriptor("{}")).unwrap();
    journal.bind_workspace_root(workspace.binding()).unwrap();
    assert_eq!(
        journal
            .commit_review_started(
                CommandId::new(format!("n18-nested-pending-{label}-start")).unwrap(),
                journal.projection().revision(),
                ReviewStartedPayload {
                    turn_id: review_turn.clone(),
                    workspace_id: codepursuit_protocol::WorkspaceId::new("review-test-root")
                        .unwrap(),
                    target: "worktree (unstaged + untracked)".to_owned(),
                    task: review_task.to_owned(),
                    scope: "worktree".to_owned(),
                    resolved_base: None,
                    resolved_head: None,
                    branch: None,
                    selected_paths: vec!["note.txt".to_owned()],
                    child_session_id: child_id.clone(),
                    provider: "fixture".to_owned(),
                    model: "n18-delete-model".to_owned(),
                },
            )
            .unwrap(),
        JournalCommit::Committed
    );
    assert_eq!(
        journal
            .commit_review_outcome(
                CommandId::new(format!("n18-nested-pending-{label}-outcome")).unwrap(),
                journal.projection().revision(),
                ReviewOutcomeCommittedPayload {
                    turn_id: review_turn.clone(),
                    outcome: EffectOutcome::OutcomeUnknown,
                    result: None,
                },
            )
            .unwrap(),
        JournalCommit::Committed
    );
    let checkpoint = CheckpointId::new(format!("n18-nested-pending-{label}-checkpoint")).unwrap();
    journal
        .create_checkpoint(checkpoint.clone(), journal.projection().revision())
        .unwrap();
    drop(journal);

    let grant = json!({
        "parent_session_id": parent,
        "parent_review_turn_id": review_turn,
        "parent_intent": "local-review",
        "grant": { "origin": "direct_local_review" }
    });
    let mut child = SqliteRuntimeJournal::create(&child_database, child_id.clone()).unwrap();
    child
        .bind_session_descriptor(&descriptor(&grant.to_string()))
        .unwrap();
    if bind_workspace {
        child.bind_workspace_root(workspace.binding()).unwrap();
    }
    drop(child);
    let parent_config = fixture.config(&database, &parent);
    DirectReviewChildFixture {
        fixture,
        database,
        parent,
        review_task,
        checkpoint,
        child_id,
        child_database,
        parent_config,
    }
}

#[test]
fn deleting_a_review_preserves_a_child_with_no_workspace_binding() {
    let case = review_child_fixture("without-binding", false);
    let before = fs::read(&case.child_database).unwrap();
    let output = run_delete(&case.parent_config, &["--preview", case.parent.as_str()]);
    let preview = report(&output);
    let confirm = preview["scope_token"].as_str().unwrap_or("unavailable");
    let applied = report(&run_delete(
        &case.parent_config,
        &[
            "--apply",
            "--confirm-scope",
            confirm,
            "--discard-unresolved",
            case.parent.as_str(),
        ],
    ));
    assert!(case.child_database.exists(), "{applied}");
    assert_eq!(fs::read(&case.child_database).unwrap(), before);
    assert_eq!(preview["status"], "blocked", "{preview}");
    assert!(
        preview["blockers"].to_string().contains("workspace"),
        "{preview}"
    );
}

#[test]
fn legacy_child_blocks_preview_and_apply_without_losing_the_parent_reference() {
    let case = direct_review_child_fixture("legacy");
    let saved = case.fixture.path().join("saved");
    fs::rename(case.child_database.parent().unwrap(), &saved).unwrap();
    let preview = ["--preview", case.parent.as_str()];
    let before = report(&run_delete(&case.parent_config, &preview));
    let apply = [
        "--apply",
        "--confirm-scope",
        before["scope_token"].as_str().unwrap(),
        "--discard-unresolved",
        case.parent.as_str(),
    ];

    let legacy = case.database.with_extension("research");
    fs::rename(saved, &legacy).unwrap();
    let child = legacy.join(case.child_database.file_name().unwrap());
    let original = fs::read(&child).unwrap();
    for args in [preview.as_slice(), apply.as_slice()] {
        let output = run_delete(&case.parent_config, args);
        let blocked = report(&output);
        assert_eq!(output.status.code(), Some(4), "{blocked}");
        assert_eq!(blocked["status"], "blocked", "{blocked}");
        let reason = blocked["blockers"][0].as_str().unwrap();
        assert!(reason.contains(legacy.to_str().unwrap()), "{blocked}");
        assert!(reason.contains(case.child_id.as_str()), "{blocked}");
    }
    let scope = SqliteRuntimeJournal::delete_scope(&case.database, &case.parent).unwrap();
    assert_eq!(scope.selected_child_refs[0].child_session_id, case.child_id);
    assert_eq!(fs::read(child).unwrap(), original);
}

#[test]
fn nested_child_pending_blocks_new_delete_and_preserves_cas_across_outer_retry() {
    let before_outer = direct_review_child_fixture("before");
    let before_preview = report(&run_delete(
        &before_outer.parent_config,
        &["--preview", before_outer.parent.as_str()],
    ));
    let pre_pending_token = before_preview["scope_token"].as_str().unwrap().to_owned();
    let child_config = before_outer.fixture.config_at(
        &before_outer.fixture.path().join("child-config.json"),
        &before_outer.child_database,
        &before_outer.child_id,
    );
    let first_inner_pending = create_pending_delete_with_queued_cas(
        &before_outer.child_database,
        SessionId::new("n18-nested-pending-before-root").unwrap(),
    );
    assert_eq!(first_inner_pending.cas_candidates.len(), 1);

    let blocked_preview_output = run_delete(
        &before_outer.parent_config,
        &["--preview", before_outer.parent.as_str()],
    );
    let blocked_preview_json = serde_json::from_slice::<Value>(&blocked_preview_output.stdout).ok();
    let preview_blocked = blocked_preview_output.status.code() == Some(4)
        && blocked_preview_json
            .as_ref()
            .is_some_and(|json| json["status"] == "blocked");
    let blocked_apply_output = if preview_blocked {
        Some(run_delete(
            &before_outer.parent_config,
            &[
                "--apply",
                "--confirm-scope",
                &pre_pending_token,
                "--discard-unresolved",
                before_outer.parent.as_str(),
            ],
        ))
    } else {
        None
    };
    let apply_blocked = blocked_apply_output.as_ref().is_some_and(|output| {
        output.status.code() == Some(4)
            && serde_json::from_slice::<Value>(&output.stdout)
                .ok()
                .is_some_and(|json| json["status"] == "blocked")
    });

    let child_retry_output = run_delete(&child_config, &["--retry"]);
    let child_retry_ok = child_retry_output.status.success()
        && SqliteRuntimeJournal::pending_session_delete(&before_outer.child_database)
            .unwrap()
            .is_none();
    let after_child_retry_preview = report(&run_delete(
        &before_outer.parent_config,
        &["--preview", before_outer.parent.as_str()],
    ));
    let after_child_retry_token = after_child_retry_preview["scope_token"]
        .as_str()
        .unwrap()
        .to_owned();
    let parent_apply_after_child_retry = run_delete(
        &before_outer.parent_config,
        &[
            "--apply",
            "--confirm-scope",
            &after_child_retry_token,
            "--discard-unresolved",
            before_outer.parent.as_str(),
        ],
    );
    let parent_continued_after_child_retry = parent_apply_after_child_retry.status.success()
        && !before_outer.child_database.exists()
        && session_ids(&before_outer.database).is_empty();

    let after_outer = direct_review_child_fixture("after");
    let outer_scope =
        SqliteRuntimeJournal::delete_scope(&after_outer.database, &after_outer.parent).unwrap();
    let outer_child_scope = SqliteRuntimeJournal::delete_child_scope(
        &after_outer.child_database,
        DeleteChildKind::Research,
        &after_outer.child_id,
        &after_outer.parent,
    )
    .unwrap();
    let outer_preview =
        SqliteRuntimeJournal::preview_session_delete(outer_scope, &[outer_child_scope]).unwrap();
    let outer_pending = SqliteRuntimeJournal::apply_session_delete(
        &after_outer.database,
        &after_outer.parent,
        &outer_preview.children,
        &outer_preview.scope_token,
        true,
    )
    .unwrap();
    assert_eq!(outer_pending.child_candidates.len(), 1);

    let inner_pending = create_pending_delete_with_queued_cas(
        &after_outer.child_database,
        SessionId::new("n18-nested-pending-after-root").unwrap(),
    );
    let inner_candidate = inner_pending.cas_candidates.first().unwrap();
    let inner_cas_blob = sibling_cas(&after_outer.child_database)
        .join("objects")
        .join(&inner_candidate.digest);
    let retry_output = run_delete(&after_outer.parent_config, &["--retry"]);
    let retry_json = serde_json::from_slice::<Value>(&retry_output.stdout).ok();
    let retained_child_pending = after_outer.child_database.exists()
        && SqliteRuntimeJournal::pending_session_delete(&after_outer.child_database)
            .ok()
            .flatten()
            .is_some_and(|pending| {
                pending
                    .cas_candidates
                    .iter()
                    .any(|candidate| candidate.digest == inner_candidate.digest)
            });
    let retained_outer_candidate =
        SqliteRuntimeJournal::pending_session_delete(&after_outer.database)
            .ok()
            .flatten()
            .is_some_and(|pending| {
                pending.child_candidates.iter().any(|candidate| {
                    candidate.kind == DeleteChildKind::Research
                        && candidate.id == after_outer.child_id
                })
            });
    let nested_retry_preserved_state = retry_output.status.code() == Some(4)
        && retry_json
            .as_ref()
            .is_some_and(|json| json["status"] == "cleanup_pending")
        && retained_child_pending
        && retained_outer_candidate
        && inner_cas_blob.exists();

    let after_child_config = after_outer.fixture.config_at(
        &after_outer.fixture.path().join("child-config.json"),
        &after_outer.child_database,
        &after_outer.child_id,
    );
    let nested_child_retry = run_delete(&after_child_config, &["--retry"]);
    let nested_child_retry_cleared = nested_child_retry.status.success()
        && SqliteRuntimeJournal::pending_session_delete(&after_outer.child_database)
            .unwrap()
            .is_none()
        && !inner_cas_blob.exists();
    let final_outer_retry = run_delete(&after_outer.parent_config, &["--retry"]);
    let final_outer_report = serde_json::from_slice::<Value>(&final_outer_retry.stdout).ok();
    let final_outer_retry_completed = final_outer_retry.status.success()
        && final_outer_report
            .as_ref()
            .is_some_and(|json| json["status"] == "deleted")
        && SqliteRuntimeJournal::pending_session_delete(&after_outer.database)
            .unwrap()
            .is_none()
        && !after_outer.child_database.exists()
        && !inner_cas_blob.exists();

    assert!(
        preview_blocked
            && apply_blocked
            && child_retry_ok
            && parent_continued_after_child_retry
            && nested_retry_preserved_state
            && nested_child_retry_cleared
            && final_outer_retry_completed,
        "nested-child deletion safety contract failed: preview_blocked={preview_blocked} ({blocked_preview_json:?}); apply_blocked={apply_blocked} ({:?}); child_retry_ok={child_retry_ok} and parent_continued={parent_continued_after_child_retry}; outer_retry={retry_json:?}, child_db_exists={}, child_pending_preserved={retained_child_pending}, outer_candidate_preserved={retained_outer_candidate}, nested_blob_exists={}; child_retry={:?}, nested_child_retry_cleared={nested_child_retry_cleared}, final_outer_retry={final_outer_report:?}, completed={final_outer_retry_completed}",
        blocked_apply_output.as_ref().map(|output| (
            output.status.code(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )),
        after_outer.child_database.exists(),
        inner_cas_blob.exists(),
        String::from_utf8_lossy(&nested_child_retry.stdout),
    );
}

#[test]
fn cleanup_pending_survives_native_backup_restore_and_retry_removes_saved_cas_candidate() {
    let fixture = Fixture::new();
    let database = fixture.database();
    let target = SessionId::new("n18-delete-cleanup-target").unwrap();
    let survivor = SessionId::new("n18-delete-cleanup-survivor").unwrap();
    let cas_root = sibling_cas(&database);
    let mut journal = SqliteRuntimeJournal::create(&database, target.clone()).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let path = InputAttachmentPath::new("queued.txt").unwrap();
    let selection = InputAttachmentSelection::whole_file(path.clone());
    let input = MutationBlobInput::new(
        b"N18 cleanup fixture blob".to_vec(),
        "text/plain",
        CasSensitivity::Workspace,
    )
    .unwrap();
    let reference = journal.publish_input_attachment(&cas_root, &input).unwrap();
    let attachment = InputAttachment::new(path, reference.clone()).unwrap();
    journal
        .enqueue_follow_up(
            "PRIVATE_QUEUE_BODY_MARKER".to_owned(),
            vec![selection],
            vec![attachment],
            FollowUpQueueKind::FollowUp,
        )
        .unwrap();
    drop(journal);
    drop(SqliteRuntimeJournal::create_in_database(&database, survivor.clone()).unwrap());
    let config = fixture.config(&database, &target);
    let workspace = fixture.path().join("workspace-not-created-until-new");
    fs::create_dir(&workspace).unwrap();

    let preview_output = run_delete(&config, &["--preview", target.as_str()]);
    assert!(preview_output.status.success());
    let preview = report(&preview_output);
    assert_eq!(preview["cas_candidates"], 1);
    assert_eq!(
        preview["cas_candidate_bytes"],
        b"N18 cleanup fixture blob".len()
    );
    assert!(!String::from_utf8_lossy(&preview_output.stdout).contains("PRIVATE_QUEUE_BODY_MARKER"));
    let token = preview["scope_token"].as_str().unwrap();

    let object_path = cas_root
        .join("objects")
        .join(reference.digest().to_lower_hex());
    let objects = cas_root.join("objects");
    fs::set_permissions(&objects, fs::Permissions::from_mode(0o500)).unwrap();
    let apply = run_delete(
        &config,
        &["--apply", "--confirm-scope", token, target.as_str()],
    );
    assert_eq!(apply.status.code(), Some(4));
    let pending = report(&apply);
    assert_eq!(pending["status"], "cleanup_pending");
    assert!(pending["pending_operation_id"].as_str().is_some());
    assert_eq!(session_ids(&database), vec![survivor.clone()]);
    assert!(
        object_path.exists(),
        "post-commit unlink failure must retain the CAS object"
    );

    let backup = fixture.path().join("native-backup");
    let backup_report: DataBackupReport = backup_data(&config, &backup).unwrap();
    assert_eq!(backup_report.sessions, 1);
    fs::set_permissions(&objects, fs::Permissions::from_mode(0o700)).unwrap();
    let restored_path = fixture.path().join("restored");
    let restore = restore_data(&backup, &restored_path).unwrap();
    let restored_database = restored_path.join("data/runtime.db");
    let restored_cas = sibling_cas(&restored_database);
    fs::set_permissions(
        restored_cas.join("objects"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let retry = run_delete(&restore.config_path, &["--retry"]);
    assert!(
        retry.status.success(),
        "{}",
        String::from_utf8_lossy(&retry.stderr)
    );
    let retried = report(&retry);
    assert_eq!(retried["status"], "deleted");
    assert_eq!(retried["pending_operation_id"], Value::Null);
    assert_eq!(session_ids(&restored_database), vec![survivor]);
    assert!(
        !restored_cas
            .join("objects")
            .join(reference.digest().to_lower_hex())
            .exists(),
        "retry must remove the saved candidate after restore"
    );
    assert!(
        SqliteRuntimeJournal::pending_session_delete(&restored_database)
            .unwrap()
            .is_none()
    );
}

#[derive(Clone, Copy)]
enum CodingDeleteState {
    AllocatedFailed,
    AllocatedUnsettled,
    BoundFailed,
    Released,
}

struct CodingDeleteFixture {
    parent: SessionId,
    child: SessionId,
    task_id: String,
    workspace: PathBuf,
    child_database: PathBuf,
    root: BackgroundCodingRootSpec,
}

fn coding_directory_identity(path: &Path) -> BackgroundCodingFileIdentity {
    let metadata = fs::symlink_metadata(path).unwrap();
    BackgroundCodingFileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
        mode: u64::from(metadata.mode()),
        uid: u64::from(metadata.uid()),
    }
}

fn coding_delete_fixture(fixture: &Fixture, state: CodingDeleteState) -> CodingDeleteFixture {
    let database = fixture.database();
    let parent = SessionId::new("n18-coding-parent").unwrap();
    let attempt = "n18-coding-attempt";
    let intent = format!("sha256:{}", "a".repeat(64));
    let mut hash = Sha256::new();
    hash.update(parent.as_str().as_bytes());
    hash.update([0]);
    hash.update(attempt.as_bytes());
    hash.update([0]);
    hash.update(intent.as_bytes());
    let child = SessionId::new(format!(
        "coding-{}",
        &format!("{:x}", hash.finalize())[..24]
    ))
    .unwrap();
    let suffix = child.as_str().strip_prefix("coding-").unwrap();
    let task_id = "n18-coding-task".to_owned();
    let container = database.with_added_extension("coding-roots");
    fs::create_dir(&container).unwrap();
    let staging = container.join(format!("{suffix}.preparing"));
    fs::create_dir(&staging).unwrap();
    // These synthetic roots have no initial checkout inventory. Any file must be preserved.
    if !matches!(state, CodingDeleteState::BoundFailed) {
        fs::write(staging.join("original.txt"), b"original isolated workspace").unwrap();
    }
    let root = BackgroundCodingRootSpec {
        child_session_id: child.as_str().to_owned(),
        root_owner_task_id: task_id.clone(),
        base_commit: "a".repeat(40),
        object_format: BackgroundCodingObjectFormat::Sha1,
        materialization_policy: BackgroundCodingMaterializationPolicy {
            autocrlf: "false".to_owned(),
            eol: "lf".to_owned(),
            safecrlf: "false".to_owned(),
            check_roundtrip_encoding: "SHIFT-JIS".to_owned(),
        },
        owner_container_path: fs::canonicalize(&container)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned(),
        owner_container_identity: coding_directory_identity(&container),
        workspace_id: format!("coding-workspace-{suffix}"),
        root_identity: coding_directory_identity(&staging),
    };
    let task = BackgroundCodingTaskSpec {
        task_id: task_id.clone(),
        child_session_id: child.as_str().to_owned(),
        turn_id: "n18-parent-turn".to_owned(),
        attempt_id: attempt.to_owned(),
        tool_call_id: "n18-coding-call".to_owned(),
        effect_id: "n18-coding-effect".to_owned(),
        intent_digest: intent.clone(),
        task: "implement the requested change".to_owned(),
        acceptance: "verify the requested change".to_owned(),
        model: "fixture-model".to_owned(),
        effort: None,
        child_turn_id: "n18-child-turn".to_owned(),
        start_command_id: "n18-child-start".to_owned(),
        deadline_at_milliseconds: i64::MAX,
    };
    let mut journal = SqliteRuntimeJournal::create(&database, parent.clone()).unwrap();
    journal.bind_session_descriptor(&descriptor("{}")).unwrap();
    journal.bind_cas_root(sibling_cas(&database)).unwrap();
    journal
        .prepare_background_coding_task(&root, &task)
        .unwrap();
    let child_root = database.with_added_extension("coding-data");
    let child_database = child_root.join(format!("{suffix}.db"));
    let workspace = if matches!(
        state,
        CodingDeleteState::BoundFailed | CodingDeleteState::Released
    ) {
        journal
            .advance_background_coding_root(&task_id, BackgroundCodingSetupPhase::Prepared)
            .unwrap();
        let published = container.join(suffix);
        fs::rename(&staging, &published).unwrap();
        journal
            .advance_background_coding_root(&task_id, BackgroundCodingSetupPhase::Published)
            .unwrap();
        fs::create_dir(&child_root).unwrap();
        let grant = json!({
            "schema_version": 2, "operation": "agent.coding",
            "parent_session_id": parent.as_str(), "parent_turn_id": task.turn_id.as_str(),
            "parent_attempt_id": task.attempt_id.as_str(), "parent_intent_digest": task.intent_digest.as_str(),
            "max_model_requests": 32, "timeout_ms": 600000, "depth": 1,
            "scope": "background Build-only coding child in isolated Strong Workspace with network denied",
            "execution_scope": {"kind": "isolated", "root": &root},
        });
        let mut child_journal =
            SqliteRuntimeJournal::create(&child_database, child.clone()).unwrap();
        child_journal
            .bind_session_descriptor(&descriptor(&grant.to_string()))
            .unwrap();
        let isolated = ManagedWorkspace::open(
            &published,
            WorkspaceId::new(root.workspace_id.clone()).unwrap(),
        )
        .unwrap();
        child_journal
            .bind_workspace_root(isolated.binding())
            .unwrap();
        drop(child_journal);
        journal
            .advance_background_coding_root(&task_id, BackgroundCodingSetupPhase::ChildBound)
            .unwrap();
        journal
            .mark_background_coding_task_started(&task_id, 1)
            .unwrap();
        published
    } else {
        staging
    };
    if !matches!(state, CodingDeleteState::AllocatedUnsettled) {
        journal
            .record_background_coding_task_terminal(
                &task_id,
                BackgroundCodingTaskState::Failed,
                r#"{"reason":"known worker failure"}"#,
                None,
            )
            .unwrap();
    }
    if matches!(state, CodingDeleteState::Released) {
        journal
            .mark_background_coding_root_release_pending(child.as_str())
            .unwrap();
        fs::remove_dir_all(&workspace).unwrap();
        File::open(&container).unwrap().sync_all().unwrap();
        journal
            .mark_background_coding_root_released(child.as_str())
            .unwrap();
    }
    drop(journal);
    CodingDeleteFixture {
        parent,
        child,
        task_id,
        workspace,
        child_database,
        root,
    }
}

fn preview_coding_delete(config: &Path, parent: &SessionId) -> String {
    let output = run_delete(config, &["--preview", parent.as_str()]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let preview = report(&output);
    assert_eq!(preview["status"], "preview");
    preview["scope_token"].as_str().unwrap().to_owned()
}

#[test]
fn coding_delete_removes_allocated_failed_root_without_creating_child_database() {
    let fixture = Fixture::new();
    let coding = coding_delete_fixture(&fixture, CodingDeleteState::AllocatedFailed);
    let config = fixture.config(&fixture.database(), &coding.parent);
    assert!(!coding.child_database.exists());
    let token = preview_coding_delete(&config, &coding.parent);
    let blocked = report(&run_delete(
        &config,
        &["--apply", "--confirm-scope", &token, coding.parent.as_str()],
    ));
    assert_eq!(blocked["status"], "blocked", "{blocked}");
    assert!(blocked["blockers"].to_string().contains("original.txt"));
    let saved = fixture.path().join("saved.txt");
    fs::rename(coding.workspace.join("original.txt"), &saved).unwrap();
    let token = preview_coding_delete(&config, &coding.parent);
    let output = run_delete(
        &config,
        &["--apply", "--confirm-scope", &token, coding.parent.as_str()],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(report(&output)["status"], "deleted");
    assert!(!coding.workspace.exists());
    assert_eq!(fs::read(saved).unwrap(), b"original isolated workspace");
    assert!(!coding.child_database.exists());
    assert!(
        SqliteRuntimeJournal::pending_session_delete(fixture.database())
            .unwrap()
            .is_none()
    );
}

#[test]
fn coding_delete_checks_bound_and_released_child_grants_before_cleanup() {
    for state in [CodingDeleteState::BoundFailed, CodingDeleteState::Released] {
        let fixture = Fixture::new();
        let coding = coding_delete_fixture(&fixture, state);
        let config = fixture.config(&fixture.database(), &coding.parent);
        let lock = hold_owner(&coding.child_database);
        let busy = run_delete(&config, &["--preview", coding.parent.as_str()]);
        assert_eq!(report(&busy)["status"], "blocked");
        drop(lock);
        let token = preview_coding_delete(&config, &coding.parent);
        let output = run_delete(
            &config,
            &["--apply", "--confirm-scope", &token, coding.parent.as_str()],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(report(&output)["status"], "deleted");
        assert!(!coding.workspace.exists());
        assert!(!coding.child_database.exists());
        assert!(
            SqliteRuntimeJournal::pending_session_delete(fixture.database())
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn coding_delete_blocks_changes_even_with_discard_and_a_fresh_preview() {
    let fixture = Fixture::new();
    let coding = coding_delete_fixture(&fixture, CodingDeleteState::BoundFailed);
    let database = fixture.database();
    let config = fixture.config(&database, &coding.parent);
    let mut parent = SqliteRuntimeJournal::open(&database, coding.parent.clone()).unwrap();
    let continuation = BackgroundCodingTaskSpec {
        task_id: "n18-continuation".to_owned(),
        attempt_id: "continuation-attempt".to_owned(),
        effect_id: "continuation-effect".to_owned(),
        child_turn_id: "continuation-turn".to_owned(),
        start_command_id: "continuation-start".to_owned(),
        ..parent.background_coding_task(&coding.task_id).unwrap().spec
    };
    parent
        .prepare_background_coding_continuation_task(
            &continuation,
            &coding.task_id,
            &coding.root.base_commit,
        )
        .unwrap();
    parent
        .record_background_coding_task_terminal(
            &continuation.task_id,
            BackgroundCodingTaskState::Cancelled,
            r#"{"reason":"cancelled before child startup"}"#,
            None,
        )
        .unwrap();
    drop(parent);
    let token = preview_coding_delete(&config, &coding.parent);
    let file = coding.workspace.join("result.txt");
    fs::write(&file, b"after preview").unwrap();
    let apply = |token: &str| {
        let output = run_delete(
            &config,
            &[
                "--apply",
                "--confirm-scope",
                token,
                "--discard-unresolved",
                coding.parent.as_str(),
            ],
        );
        let blocked = report(&output);
        assert_eq!(blocked["status"], "blocked", "{blocked}");
        let reasons = blocked["blockers"].to_string();
        for detail in [
            coding.child.as_str(),
            "result.txt",
            coding.workspace.to_str().unwrap(),
            "/tasks release n18-continuation",
        ] {
            assert!(reasons.contains(detail), "{blocked}");
        }
        assert_eq!(session_ids(&database), vec![coding.parent.clone()]);
        assert!(
            SqliteRuntimeJournal::pending_session_delete(&database)
                .unwrap()
                .is_none()
        );
        assert!(coding.child_database.exists());
        assert_eq!(fs::read(&file).unwrap(), b"after preview");
    };
    apply(&token);
    let human = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["sessions", "delete", "--config"])
        .arg(&config)
        .args(["--preview", coding.parent.as_str()])
        .env_remove(TEST_CREDENTIAL)
        .output()
        .unwrap();
    let screen = String::from_utf8(human.stdout).unwrap();
    assert!(
        screen.contains("/tasks release n18-continuation"),
        "{screen}"
    );
    assert!(!screen.contains("To delete this scope"), "{screen}");
    let preview = report(&run_delete(&config, &["--preview", coding.parent.as_str()]));
    assert_eq!(preview["status"], "preview");
    assert!(
        preview["blockers"].to_string().contains("result.txt"),
        "{preview}"
    );
    apply(preview["scope_token"].as_str().unwrap());
    assert_eq!(
        report(&run_delete(&config, &["--retry"]))["status"],
        "no_pending"
    );
}

#[test]
fn coding_delete_discard_keeps_root_and_child_with_unsettled_turn() {
    let fixture = Fixture::new();
    let coding = coding_delete_fixture(&fixture, CodingDeleteState::BoundFailed);
    let config = fixture.config(&fixture.database(), &coding.parent);
    let mut child =
        SqliteRuntimeJournal::open(&coding.child_database, coding.child.clone()).unwrap();
    append_active_turn(
        &mut child,
        "n18-coding-active-command",
        "n18-coding-active-turn",
    );
    drop(child);
    let token = preview_coding_delete(&config, &coding.parent);
    let output = run_delete(
        &config,
        &[
            "--apply",
            "--confirm-scope",
            &token,
            "--discard-unresolved",
            coding.parent.as_str(),
        ],
    );
    assert_eq!(report(&output)["status"], "cleanup_pending");
    let pending = SqliteRuntimeJournal::pending_session_delete(fixture.database())
        .unwrap()
        .unwrap();
    assert!(
        pending.coding_roots[0]
            .retained_reason
            .as_deref()
            .unwrap()
            .contains("active_turn=1")
    );
    assert_eq!(pending.child_candidates.len(), 1);
    assert!(coding.child_database.exists());
    let file = coding.workspace.join("original.txt");
    fs::write(&file, b"original isolated workspace").unwrap();
    let retry = run_delete(&config, &["--retry"]);
    assert_eq!(report(&retry)["status"], "cleanup_pending");
    assert_eq!(fs::read(file).unwrap(), b"original isolated workspace");
    assert!(coding.child_database.exists());
    assert!(coding.workspace.exists());
}

#[test]
fn coding_delete_retains_unsettled_task_with_specific_reason() {
    let fixture = Fixture::new();
    let coding = coding_delete_fixture(&fixture, CodingDeleteState::AllocatedUnsettled);
    let config = fixture.config(&fixture.database(), &coding.parent);
    let token = preview_coding_delete(&config, &coding.parent);
    let output = run_delete(
        &config,
        &[
            "--apply",
            "--confirm-scope",
            &token,
            "--discard-unresolved",
            coding.parent.as_str(),
        ],
    );
    assert_eq!(report(&output)["status"], "cleanup_pending");
    let pending = SqliteRuntimeJournal::pending_session_delete(fixture.database())
        .unwrap()
        .unwrap();
    assert_eq!(
        pending.coding_roots[0].root.spec.child_session_id,
        coding.child.as_str()
    );
    let reason = pending.coding_roots[0].retained_reason.as_deref().unwrap();
    assert!(
        reason.contains(&coding.task_id) && reason.contains("preparing"),
        "{reason}"
    );
    assert!(!coding.child_database.exists());
    let retry = run_delete(&config, &["--retry"]);
    assert_eq!(report(&retry)["status"], "cleanup_pending");
    assert_eq!(
        fs::read(coding.workspace.join("original.txt")).unwrap(),
        b"original isolated workspace"
    );
}

#[test]
fn coding_delete_retains_replaced_root_before_commit_and_during_retry() {
    for interrupted in [false, true] {
        let fixture = Fixture::new();
        let database = fixture.database();
        let state = if interrupted {
            CodingDeleteState::BoundFailed
        } else {
            CodingDeleteState::AllocatedFailed
        };
        let coding = coding_delete_fixture(&fixture, state);
        let config = fixture.config(&database, &coding.parent);
        let token = preview_coding_delete(&config, &coding.parent);
        if interrupted {
            commit_coding_delete(&database, &coding);
            fs::write(
                coding.workspace.join("original.txt"),
                b"original isolated workspace",
            )
            .unwrap();
        }
        let saved_original = fixture.path().join("saved-original");
        fs::rename(&coding.workspace, &saved_original).unwrap();
        fs::create_dir(&coding.workspace).unwrap();
        fs::write(coding.workspace.join("replacement.txt"), b"replacement").unwrap();
        if interrupted {
            let retry = report(&run_delete(&config, &["--retry"]));
            assert_eq!(retry["status"], "cleanup_pending");
            let pending = SqliteRuntimeJournal::pending_session_delete(&database)
                .unwrap()
                .unwrap();
            assert!(
                pending.coding_roots[0]
                    .retained_reason
                    .as_deref()
                    .unwrap()
                    .contains("identity changed")
            );
            assert!(coding.child_database.exists());
        } else {
            let blocked = report(&run_delete(
                &config,
                &[
                    "--apply",
                    "--confirm-scope",
                    &token,
                    "--discard-unresolved",
                    coding.parent.as_str(),
                ],
            ));
            assert_eq!(blocked["status"], "blocked");
            assert!(blocked["blockers"].to_string().contains("identity changed"));
            assert_eq!(session_ids(&database), vec![coding.parent]);
            assert!(!coding.child_database.exists());
        }
        let retry = run_delete(&config, &["--retry"]);
        assert_eq!(
            report(&retry)["status"],
            if interrupted {
                "cleanup_pending"
            } else {
                "no_pending"
            }
        );
        assert_eq!(
            fs::read(coding.workspace.join("replacement.txt")).unwrap(),
            b"replacement"
        );
        assert_eq!(
            fs::read(saved_original.join("original.txt")).unwrap(),
            b"original isolated workspace"
        );
    }
}

#[test]
fn coding_delete_on_restored_data_preserves_original_workspace_and_reason() {
    let fixture = Fixture::new();
    let coding = coding_delete_fixture(&fixture, CodingDeleteState::AllocatedFailed);
    let config = fixture.config(&fixture.database(), &coding.parent);
    fs::create_dir(fixture.path().join("workspace-not-created-until-new")).unwrap();
    let backup = fixture.path().join("coding-delete-backup");
    backup_data(&config, &backup).unwrap();
    let restored = fixture.path().join("coding-delete-restored");
    let restored_config = restore_data(&backup, &restored).unwrap().config_path;
    let restored_database = restored.join("data/runtime.db");
    let token = preview_coding_delete(&restored_config, &coding.parent);
    let output = run_delete(
        &restored_config,
        &["--apply", "--confirm-scope", &token, coding.parent.as_str()],
    );
    assert_eq!(report(&output)["status"], "cleanup_pending");
    let pending = SqliteRuntimeJournal::pending_session_delete(&restored_database)
        .unwrap()
        .unwrap();
    let reason = pending.coding_roots[0].retained_reason.as_deref().unwrap();
    assert!(reason.contains("original data group"), "{reason}");
    assert_eq!(
        pending.coding_roots[0].root.spec.owner_container_path,
        coding.root.owner_container_path
    );
    assert_eq!(
        fs::read(coding.workspace.join("original.txt")).unwrap(),
        b"original isolated workspace"
    );
    assert_eq!(session_ids(&fixture.database()), vec![coding.parent]);
    assert!(!coding.child_database.exists());
}

#[test]
fn coding_delete_after_release_and_native_restore_cleans_only_restored_child() {
    struct NoProvider;
    impl ProviderPort for NoProvider {
        fn send(&mut self, _: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            panic!("release must not dispatch a Provider request")
        }

        fn cancel(
            &mut self,
            _: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            panic!("release must not cancel a Provider request")
        }
    }
    impl CancellableProviderPort for NoProvider {
        type Cancellation = ProcessCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            panic!("release must not prepare a Provider request")
        }

        fn set_tool_directory(
            &mut self,
            _: Vec<codepursuit_providers::ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            Ok(())
        }
    }

    let fixture = Fixture::new();
    let coding = coding_delete_fixture(&fixture, CodingDeleteState::BoundFailed);
    let database = fixture.database();
    let config = fixture.config(&database, &coding.parent);
    let workspace_path = fixture.path().join("workspace-not-created-until-new");
    fs::create_dir(&workspace_path).unwrap();
    let workspace_id = WorkspaceId::new("n18-session-delete-workspace").unwrap();
    let workspace = ManagedWorkspace::open(&workspace_path, workspace_id.clone()).unwrap();
    let mut parent = SqliteRuntimeJournal::open(&database, coding.parent.clone()).unwrap();
    parent.bind_workspace_root(workspace.binding()).unwrap();
    let task_before_release = parent.background_coding_task(&coding.task_id).unwrap();
    drop(parent);
    drop(workspace);

    let original_child_cas = sibling_cas(&coding.child_database);
    let mut child =
        SqliteRuntimeJournal::open(&coding.child_database, coding.child.clone()).unwrap();
    child.bind_cas_root(&original_child_cas).unwrap();
    let material = child
        .create_input_material(&original_child_cas, "evidence", "released child evidence")
        .unwrap();
    let blob_name = material.source_blob.digest().to_lower_hex();
    let original_blob = original_child_cas.join("objects").join(&blob_name);
    drop(child);

    let mut runtime = SessionRuntime::open(
        &database,
        &workspace_path,
        coding.parent.clone(),
        workspace_id,
        &descriptor("{}"),
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let commands = format!("/tasks release {}\n/exit\n", coding.task_id);
    let exit = serve_cli(
        &mut runtime,
        &mut NoProvider,
        Cursor::new(commands.into_bytes()),
        &mut output,
        &mut diagnostics,
        CliOptions {
            prompt: None,
            attachments: Vec::new(),
            interactive: true,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: false,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    assert!(
        String::from_utf8_lossy(&diagnostics).contains("workspace released"),
        "{}",
        String::from_utf8_lossy(&diagnostics)
    );
    drop(runtime);
    assert!(!coding.workspace.exists());
    let original_parent =
        SqliteRuntimeJournal::open_read_only(&database, coding.parent.clone()).unwrap();
    let original_task = original_parent
        .background_coding_task(&coding.task_id)
        .unwrap();
    assert_eq!(original_task, task_before_release);
    let original_root = original_parent
        .background_coding_root(coding.child.as_str())
        .unwrap();
    assert_eq!(
        original_root.lifetime,
        BackgroundCodingRootLifetime::Released
    );
    drop(original_parent);

    let backup = fixture.path().join("released-coding-backup");
    backup_data(&config, &backup).unwrap();
    let restored = fixture.path().join("released-coding-restored");
    let restored_config = restore_data(&backup, &restored).unwrap().config_path;
    let restored_database = restored.join("data/runtime.db");
    let restored_child = restored_database
        .with_added_extension("coding-data")
        .join(coding.child_database.file_name().unwrap());
    let restored_blob = sibling_cas(&restored_child)
        .join("objects")
        .join(&blob_name);
    assert!(restored_child.exists());
    assert!(restored_blob.exists());
    let token = preview_coding_delete(&restored_config, &coding.parent);
    let applied = run_delete(
        &restored_config,
        &["--apply", "--confirm-scope", &token, coding.parent.as_str()],
    );
    let applied_report = report(&applied);

    let original_parent =
        SqliteRuntimeJournal::open_read_only(&database, coding.parent.clone()).unwrap();
    assert_eq!(
        original_parent
            .background_coding_task(&coding.task_id)
            .unwrap(),
        original_task
    );
    assert_eq!(
        original_parent
            .background_coding_root(coding.child.as_str())
            .unwrap(),
        original_root
    );
    assert!(coding.child_database.exists());
    assert_eq!(
        fs::read(&original_blob).unwrap(),
        b"released child evidence"
    );
    assert!(!coding.workspace.exists());
    assert_eq!(
        coding_directory_identity(Path::new(&original_root.spec.owner_container_path)),
        original_root.spec.owner_container_identity
    );
    assert_eq!(
        applied_report["status"], "deleted",
        "restored Released root must permit local child cleanup: {applied_report:?}"
    );
    assert!(!restored_child.exists());
    assert!(!restored_blob.exists());
    assert!(
        SqliteRuntimeJournal::pending_session_delete(&restored_database)
            .unwrap()
            .is_none()
    );
}

#[test]
fn coding_delete_retry_after_release_and_restore_checks_local_child_and_cleans_it() {
    let fixture = Fixture::new();
    let coding = coding_delete_fixture(&fixture, CodingDeleteState::Released);
    let database = fixture.database();
    let config = fixture.config(&database, &coding.parent);
    fs::create_dir(fixture.path().join("workspace-not-created-until-new")).unwrap();

    let original_child_cas = sibling_cas(&coding.child_database);
    let mut child =
        SqliteRuntimeJournal::open(&coding.child_database, coding.child.clone()).unwrap();
    child.bind_cas_root(&original_child_cas).unwrap();
    let material = child
        .create_input_material(&original_child_cas, "retry", "released retry evidence")
        .unwrap();
    let blob_name = material.source_blob.digest().to_lower_hex();
    let original_blob = original_child_cas.join("objects").join(&blob_name);
    drop(child);
    let original_parent =
        SqliteRuntimeJournal::open_read_only(&database, coding.parent.clone()).unwrap();
    let original_task = original_parent
        .background_coding_task(&coding.task_id)
        .unwrap();
    let original_root = original_parent
        .background_coding_root(coding.child.as_str())
        .unwrap();
    assert_eq!(
        original_root.lifetime,
        BackgroundCodingRootLifetime::Released
    );
    drop(original_parent);

    let backup = fixture.path().join("released-retry-backup");
    backup_data(&config, &backup).unwrap();
    for root_confirmed in [false, true] {
        let restored = fixture
            .path()
            .join(format!("released-retry-{root_confirmed}"));
        let restored_config = restore_data(&backup, &restored).unwrap().config_path;
        let restored_database = restored.join("data/runtime.db");
        let restored_child = restored_database
            .with_added_extension("coding-data")
            .join(coding.child_database.file_name().unwrap());
        let restored_blob = sibling_cas(&restored_child)
            .join("objects")
            .join(&blob_name);
        assert!(restored_child.exists());
        assert!(restored_blob.exists());

        let scope = SqliteRuntimeJournal::delete_scope(&restored_database, &coding.parent).unwrap();
        let child = SqliteRuntimeJournal::delete_child_scope(
            &restored_child,
            DeleteChildKind::Coding,
            &coding.child,
            &coding.parent,
        )
        .unwrap();
        let preview =
            SqliteRuntimeJournal::preview_session_delete(scope, std::slice::from_ref(&child))
                .unwrap();
        let pending = SqliteRuntimeJournal::apply_session_delete(
            &restored_database,
            &coding.parent,
            &[child],
            &preview.scope_token,
            false,
        )
        .unwrap();
        assert_eq!(pending.coding_roots.len(), 1);
        assert_eq!(pending.child_candidates.len(), 1);

        let lock = hold_owner(&restored_child);
        let busy = run_delete(&restored_config, &["--retry"]);
        assert_eq!(report(&busy)["status"], "cleanup_pending");
        let pending = SqliteRuntimeJournal::pending_session_delete(&restored_database)
            .unwrap()
            .unwrap();
        let reason = pending.coding_roots[0].retained_reason.as_deref().unwrap();
        assert!(reason.contains("owner is busy"), "{reason}");
        assert!(restored_child.exists());
        assert!(restored_blob.exists());
        if root_confirmed {
            let pending = SqliteRuntimeJournal::complete_pending_coding_root_cleanup(
                &restored_database,
                &pending.operation_id,
                &coding.parent,
                coding.child.as_str(),
            )
            .unwrap();
            assert!(pending.coding_roots.is_empty());
            assert_eq!(
                pending.child_candidates[0]
                    .coding_root
                    .as_ref()
                    .unwrap()
                    .root
                    .spec,
                original_root.spec
            );
        }
        drop(lock);
        let retry = run_delete(&restored_config, &["--retry"]);
        assert_eq!(report(&retry)["status"], "deleted");
        assert!(!restored_child.exists());
        assert!(!restored_blob.exists());
        assert!(
            SqliteRuntimeJournal::pending_session_delete(&restored_database)
                .unwrap()
                .is_none()
        );
    }
    let original_parent =
        SqliteRuntimeJournal::open_read_only(&database, coding.parent.clone()).unwrap();
    assert_eq!(
        original_parent
            .background_coding_task(&coding.task_id)
            .unwrap(),
        original_task
    );
    assert_eq!(
        original_parent
            .background_coding_root(coding.child.as_str())
            .unwrap(),
        original_root
    );
    assert!(coding.child_database.exists());
    assert_eq!(
        fs::read(&original_blob).unwrap(),
        b"released retry evidence"
    );
    assert!(!coding.workspace.exists());
}

#[test]
fn coding_delete_on_restored_released_root_retains_unsettled_local_child() {
    let fixture = Fixture::new();
    let coding = coding_delete_fixture(&fixture, CodingDeleteState::Released);
    let config = fixture.config(&fixture.database(), &coding.parent);
    fs::create_dir(fixture.path().join("workspace-not-created-until-new")).unwrap();
    let backup = fixture.path().join("released-unsettled-backup");
    backup_data(&config, &backup).unwrap();
    let restored = fixture.path().join("released-unsettled-restored");
    let restored_config = restore_data(&backup, &restored).unwrap().config_path;
    let restored_database = restored.join("data/runtime.db");
    let restored_child = restored_database
        .with_added_extension("coding-data")
        .join(coding.child_database.file_name().unwrap());
    let mut child = SqliteRuntimeJournal::open(&restored_child, coding.child.clone()).unwrap();
    append_active_turn(
        &mut child,
        "n18-restored-released-active-command",
        "n18-restored-released-active-turn",
    );
    drop(child);

    let token = preview_coding_delete(&restored_config, &coding.parent);
    let applied = run_delete(
        &restored_config,
        &[
            "--apply",
            "--confirm-scope",
            &token,
            "--discard-unresolved",
            coding.parent.as_str(),
        ],
    );
    assert_eq!(report(&applied)["status"], "cleanup_pending");
    let pending = SqliteRuntimeJournal::pending_session_delete(&restored_database)
        .unwrap()
        .unwrap();
    let reason = pending.coding_roots[0].retained_reason.as_deref().unwrap();
    assert!(reason.contains("active_turn=1"), "{reason}");
    assert!(restored_child.exists());
    let retry = run_delete(&restored_config, &["--retry"]);
    assert_eq!(report(&retry)["status"], "cleanup_pending");
    let pending = SqliteRuntimeJournal::pending_session_delete(&restored_database)
        .unwrap()
        .unwrap();
    let reason = pending.coding_roots[0].retained_reason.as_deref().unwrap();
    assert!(reason.contains("active_turn=1"), "{reason}");
    assert!(restored_child.exists());
    assert!(coding.child_database.exists());
    assert!(!coding.workspace.exists());
}

#[test]
fn coding_delete_on_restored_unknown_root_keeps_original_workspace() {
    let fixture = Fixture::new();
    let coding = coding_delete_fixture(&fixture, CodingDeleteState::AllocatedUnsettled);
    let mut parent = SqliteRuntimeJournal::open(fixture.database(), coding.parent.clone()).unwrap();
    parent
        .record_background_coding_task_terminal(
            &coding.task_id,
            BackgroundCodingTaskState::OutcomeUnknown,
            r#"{"reason":"worker outcome unknown"}"#,
            None,
        )
        .unwrap();
    assert_eq!(
        parent
            .background_coding_root(coding.child.as_str())
            .unwrap()
            .lifetime,
        BackgroundCodingRootLifetime::OutcomeUnknown
    );
    drop(parent);
    let config = fixture.config(&fixture.database(), &coding.parent);
    fs::create_dir(fixture.path().join("workspace-not-created-until-new")).unwrap();
    let backup = fixture.path().join("unknown-coding-backup");
    backup_data(&config, &backup).unwrap();
    let restored = fixture.path().join("unknown-coding-restored");
    let restored_config = restore_data(&backup, &restored).unwrap().config_path;
    let restored_database = restored.join("data/runtime.db");
    let token = preview_coding_delete(&restored_config, &coding.parent);
    let applied = run_delete(
        &restored_config,
        &[
            "--apply",
            "--confirm-scope",
            &token,
            "--discard-unresolved",
            coding.parent.as_str(),
        ],
    );
    assert_eq!(report(&applied)["status"], "cleanup_pending");
    let pending = SqliteRuntimeJournal::pending_session_delete(&restored_database)
        .unwrap()
        .unwrap();
    let reason = pending.coding_roots[0].retained_reason.as_deref().unwrap();
    assert!(
        reason.contains(&coding.task_id) && reason.contains("outcome_unknown"),
        "{reason}"
    );
    let retry = run_delete(&restored_config, &["--retry"]);
    assert_eq!(report(&retry)["status"], "cleanup_pending");
    assert_eq!(
        fs::read(coding.workspace.join("original.txt")).unwrap(),
        b"original isolated workspace"
    );
    assert!(!coding.child_database.exists());
}

fn commit_coding_delete(
    database: &Path,
    coding: &CodingDeleteFixture,
) -> codepursuit_storage::PendingSessionDelete {
    let scope = SqliteRuntimeJournal::delete_scope(database, &coding.parent).unwrap();
    let child = SqliteRuntimeJournal::delete_child_scope(
        &coding.child_database,
        DeleteChildKind::Coding,
        &coding.child,
        &coding.parent,
    )
    .unwrap();
    let preview =
        SqliteRuntimeJournal::preview_session_delete(scope, std::slice::from_ref(&child)).unwrap();
    SqliteRuntimeJournal::apply_session_delete(
        database,
        &coding.parent,
        &[child],
        &preview.scope_token,
        false,
    )
    .unwrap()
}

#[test]
fn legacy_child_retry_preserves_the_committed_delete_and_original_database() {
    let fixture = Fixture::new();
    let database = fixture.database();
    let mut coding = coding_delete_fixture(&fixture, CodingDeleteState::Released);
    let config = fixture.config(&database, &coding.parent);
    let legacy = database.with_extension("coding");
    fs::rename(coding.child_database.parent().unwrap(), &legacy).unwrap();
    coding.child_database = legacy.join(coding.child_database.file_name().unwrap());
    let pending = commit_coding_delete(&database, &coding);
    assert!(pending.child_candidates[0].database_id.is_some());
    let original = fs::read(&coding.child_database).unwrap();

    let output = run_delete(&config, &["--retry"]);
    let retry = report(&output);
    assert_eq!(output.status.code(), Some(4), "{retry}");
    assert_eq!(retry["status"], "cleanup_pending", "{retry}");
    assert_eq!(retry["pending_operation_id"], pending.operation_id);
    let reason = retry["message"].as_str().unwrap();
    assert!(reason.contains(legacy.to_str().unwrap()), "{retry}");
    assert!(reason.contains(coding.child.as_str()), "{retry}");
    assert_eq!(
        SqliteRuntimeJournal::pending_session_delete(&database).unwrap(),
        Some(pending)
    );
    assert_eq!(fs::read(coding.child_database).unwrap(), original);
}

#[test]
fn legacy_child_retry_preserves_cas_after_database_unlink() {
    let fixture = Fixture::new();
    let database = fixture.database();
    let mut coding = coding_delete_fixture(&fixture, CodingDeleteState::Released);
    let config = fixture.config(&database, &coding.parent);
    let legacy = database.with_extension("coding");
    fs::rename(coding.child_database.parent().unwrap(), &legacy).unwrap();
    coding.child_database = legacy.join(coding.child_database.file_name().unwrap());
    let cas = sibling_cas(&coding.child_database);
    let mut child =
        SqliteRuntimeJournal::open(&coding.child_database, coding.child.clone()).unwrap();
    child.bind_cas_root(&cas).unwrap();
    child
        .create_input_material(&cas, "legacy", "pending legacy blob")
        .unwrap();
    drop(child);

    let pending = commit_coding_delete(&database, &coding);
    let pending = SqliteRuntimeJournal::complete_pending_coding_root_cleanup(
        &database,
        &pending.operation_id,
        &coding.parent,
        coding.child.as_str(),
    )
    .unwrap();
    let candidate = &pending.child_candidates[0];
    assert!(candidate.cas_store_id.is_some());
    let blob = cas
        .join("objects")
        .join(&candidate.cas_candidates[0].digest);
    fs::remove_file(&coding.child_database).unwrap();

    let retry = report(&run_delete(&config, &["--retry"]));
    assert_eq!(retry["status"], "cleanup_pending", "{retry}");
    assert_eq!(retry["pending_operation_id"], pending.operation_id);
    let reason = retry["message"].as_str().unwrap();
    assert!(reason.contains(legacy.to_str().unwrap()), "{retry}");
    assert!(reason.contains("CAS"), "{retry}");
    assert_eq!(
        SqliteRuntimeJournal::pending_session_delete(&database).unwrap(),
        Some(pending)
    );
    assert_eq!(fs::read(blob).unwrap(), b"pending legacy blob");
}

#[test]
fn coding_delete_retry_preserves_writes_after_logical_deletion() {
    let fixture = Fixture::new();
    let coding = coding_delete_fixture(&fixture, CodingDeleteState::BoundFailed);
    let database = fixture.database();
    let config = fixture.config(&database, &coding.parent);
    let pending = commit_coding_delete(&database, &coding);
    let file = coding.workspace.join("late.txt");
    let copy_source = format!(
        "cp -aT -- {} ",
        shlex::try_quote(coding.workspace.to_str().unwrap()).unwrap()
    );
    for contents in ["late result", "newer result"] {
        fs::write(&file, contents).unwrap();
        let retry = report(&run_delete(&config, &["--retry"]));
        assert_eq!(retry["status"], "cleanup_pending", "{retry}");
        assert_eq!(retry["pending_operation_id"], pending.operation_id);
        assert_eq!(retry["blockers"].as_array().unwrap().len(), 1, "{retry}");
        let reason = retry["blockers"][0].as_str().unwrap();
        assert!(
            reason.contains("late.txt") && reason.contains(&copy_source),
            "{retry}"
        );
        assert!(
            reason.contains("move the listed changes outside") && reason.contains("--retry"),
            "{retry}"
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), contents);
        assert!(coding.child_database.exists());
    }
    let saved = fixture.path().join("saved.txt");
    fs::rename(&file, &saved).unwrap();
    let retry = report(&run_delete(&config, &["--retry"]));
    assert_eq!(retry["status"], "deleted", "{retry}");
    assert_eq!(retry["blockers"], json!([]), "{retry}");
    assert_eq!(fs::read(saved).unwrap(), b"newer result");
    assert!(!coding.workspace.exists());
    assert!(!coding.child_database.exists());
}

#[test]
fn coding_delete_retry_keeps_original_grant_after_workspace_confirmation() {
    let fixture = Fixture::new();
    let coding = coding_delete_fixture(&fixture, CodingDeleteState::BoundFailed);
    let database = fixture.database();
    let config = fixture.config(&database, &coding.parent);
    let pending = commit_coding_delete(&database, &coding);

    fs::remove_dir_all(&coding.workspace).unwrap();
    File::open(database.with_added_extension("coding-roots"))
        .unwrap()
        .sync_all()
        .unwrap();
    let pending = SqliteRuntimeJournal::complete_pending_coding_root_cleanup(
        &database,
        &pending.operation_id,
        &coding.parent,
        coding.child.as_str(),
    )
    .unwrap();
    assert!(pending.coding_roots.is_empty());
    assert_eq!(
        pending.child_candidates[0]
            .coding_root
            .as_ref()
            .unwrap()
            .root
            .spec,
        coding.root
    );

    let lock = hold_owner(&coding.child_database);
    let busy = run_delete(&config, &["--retry"]);
    assert_eq!(report(&busy)["status"], "cleanup_pending");
    let pending = SqliteRuntimeJournal::pending_session_delete(&database)
        .unwrap()
        .unwrap();
    assert!(
        pending.child_candidates[0]
            .coding_root
            .as_ref()
            .unwrap()
            .retained_reason
            .as_deref()
            .unwrap()
            .contains("owner is busy")
    );
    assert!(coding.child_database.exists());
    drop(lock);
    let retry = run_delete(&config, &["--retry"]);
    assert!(
        retry.status.success(),
        "{}",
        String::from_utf8_lossy(&retry.stderr)
    );
    assert_eq!(report(&retry)["status"], "deleted");
    assert!(!coding.child_database.exists());
    assert!(
        SqliteRuntimeJournal::pending_session_delete(&database)
            .unwrap()
            .is_none()
    );
}

#[test]
fn coding_delete_foreign_group_retains_child_without_opening_or_locking_it() {
    let fixture = Fixture::new();
    let coding = coding_delete_fixture(&fixture, CodingDeleteState::BoundFailed);
    fs::write(
        coding.workspace.join("original.txt"),
        b"original isolated workspace",
    )
    .unwrap();
    let copied = fixture.path().join("copied-group");
    fs::create_dir(&copied).unwrap();
    let copied_database = copied.join("runtime.db");
    backup_database(&fixture.database(), &copied_database).unwrap();
    let child_directory = copied_database.with_added_extension("coding-data");
    fs::create_dir(&child_directory).unwrap();
    let copied_child = child_directory.join(coding.child_database.file_name().unwrap());
    backup_database(&coding.child_database, &copied_child).unwrap();
    let config = fixture.config_at(
        &copied.join("config.json"),
        &copied_database,
        &coding.parent,
    );
    let original_child_bytes = fs::read(&copied_child).unwrap();
    let lock = hold_owner(&copied_child);
    let token = preview_coding_delete(&config, &coding.parent);
    let applied = run_delete(
        &config,
        &["--apply", "--confirm-scope", &token, coding.parent.as_str()],
    );
    assert_eq!(report(&applied)["status"], "cleanup_pending");
    assert_eq!(fs::read(&copied_child).unwrap(), original_child_bytes);
    assert_eq!(
        fs::read(coding.workspace.join("original.txt")).unwrap(),
        b"original isolated workspace"
    );
    let pending = SqliteRuntimeJournal::pending_session_delete(&copied_database)
        .unwrap()
        .unwrap();
    assert!(
        pending.coding_roots[0]
            .retained_reason
            .as_deref()
            .unwrap()
            .contains("original data group")
    );
    drop(lock);
}
