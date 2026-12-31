use codepursuit_core::{JournalCommit, ReducerAction, ReducerCommand, SemanticLedgerEntry, reduce};
use codepursuit_protocol::{CommandId, Revision, SessionId, TurnId};
use codepursuit_storage::{SqliteCommitStage, SqliteRuntimeJournal};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const CRASH_STAGE_ENV: &str = "CODEPURSUIT_SQLITE_CRASH_STAGE";
const DATABASE_PATH_ENV: &str = "CODEPURSUIT_SQLITE_CRASH_DATABASE";
const MARKER_PATH_ENV: &str = "CODEPURSUIT_SQLITE_CRASH_MARKER";

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-m1-sqlite-crash-{}-{}",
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

fn id<T>(
    value: &str,
    constructor: impl FnOnce(String) -> Result<T, codepursuit_protocol::InvalidIdentifier>,
) -> T {
    constructor(value.to_owned()).unwrap()
}

fn parse_stage(value: &str) -> SqliteCommitStage {
    match value {
        "before-commit" => SqliteCommitStage::BeforeCommit,
        "after-commit-before-acknowledge" => SqliteCommitStage::AfterCommitBeforeAcknowledge,
        other => panic!("unknown SQLite crash stage {other}"),
    }
}

fn start_turn(
    state: &codepursuit_core::SessionState,
) -> (codepursuit_core::Reduction, Vec<SemanticLedgerEntry>) {
    let turn_id = id("crash-turn", TurnId::new);
    let reduction = reduce(
        state,
        ReducerCommand {
            expected_revision: state.revision(),
            action: ReducerAction::StartTurn {
                turn_id: turn_id.clone(),
            },
        },
    )
    .unwrap();
    (
        reduction,
        vec![SemanticLedgerEntry::UserInputAccepted {
            attachments: Vec::new(),
            source: codepursuit_core::TurnInputSource::User,
            turn_id,
            input: "crash boundary".to_owned(),
        }],
    )
}

fn child_commit(database_path: &Path, marker_path: &Path, target: SqliteCommitStage) -> ! {
    let session_id = id("crash-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::open(database_path, session_id).unwrap();
    let marker = marker_path.to_path_buf();
    journal.set_commit_observer(move |stage| {
        if stage == target {
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&marker)
                .unwrap();
            writeln!(file, "{stage:?}").unwrap();
            file.sync_all().unwrap();
            std::process::exit(91);
        }
    });
    let (reduction, ledger) = start_turn(journal.projection());
    let result = journal.commit(
        id("crash-command", CommandId::new),
        Revision(0),
        reduction,
        ledger,
    );
    panic!("crash observer did not terminate the child: {result:?}");
}

#[test]
fn sqlite_crash_child() {
    let Ok(stage) = std::env::var(CRASH_STAGE_ENV) else {
        return;
    };
    let database = PathBuf::from(std::env::var_os(DATABASE_PATH_ENV).unwrap());
    let marker = PathBuf::from(std::env::var_os(MARKER_PATH_ENV).unwrap());
    child_commit(&database, &marker, parse_stage(&stage));
}

fn run_crash(stage: &str) -> (TestDirectory, PathBuf) {
    let directory = TestDirectory::new();
    let database = directory.path().join("runtime.db");
    let marker = directory.path().join("stage-reached");
    drop(SqliteRuntimeJournal::create(&database, id("crash-session", SessionId::new)).unwrap());
    let output = Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("sqlite_crash_child")
        .arg("--nocapture")
        .env(CRASH_STAGE_ENV, stage)
        .env(DATABASE_PATH_ENV, &database)
        .env(MARKER_PATH_ENV, &marker)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(91), "{output:?}");
    assert!(marker.is_file(), "child exited before reaching {stage}");
    (directory, database)
}

#[test]
fn process_death_before_commit_publishes_no_command_fact() {
    let stage = "before-commit";
    let (_directory, database) = run_crash(stage);
    let session_id = id("crash-session", SessionId::new);
    let mut reopened = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
    assert_eq!(reopened.projection().revision(), Revision(0), "{stage}");
    assert_eq!(reopened.last_event_sequence().0, 0, "{stage}");
    let counts = reopened.durable_counts().unwrap();
    assert_eq!(counts.commands, 0, "{stage}");
    assert_eq!(counts.events, 0, "{stage}");
    assert_eq!(counts.ledger_entries, 0, "{stage}");
    assert_eq!(counts.projection_rows, 1, "{stage}");
    assert_eq!(
        reopened.replay().unwrap().projection,
        codepursuit_core::SessionState::new(session_id)
    );

    let (reduction, ledger) = start_turn(reopened.projection());
    assert_eq!(
        reopened
            .commit(
                id("crash-command", CommandId::new),
                Revision(0),
                reduction,
                ledger,
            )
            .unwrap(),
        JournalCommit::Committed,
        "{stage}"
    );
    drop(reopened);
    let durable =
        SqliteRuntimeJournal::open(&database, id("crash-session", SessionId::new)).unwrap();
    let counts = durable.durable_counts().unwrap();
    assert_eq!(counts.commands, 1, "{stage}");
    assert_eq!(counts.events, 1, "{stage}");
    assert_eq!(counts.ledger_entries, 1, "{stage}");
    assert_eq!(durable.projection().revision(), Revision(1), "{stage}");
}

#[test]
fn process_death_after_commit_before_acknowledgement_recovers_one_command() {
    let (_directory, database) = run_crash("after-commit-before-acknowledge");
    let session_id = id("crash-session", SessionId::new);
    let initial = codepursuit_core::SessionState::new(session_id.clone());
    let (expected_reduction, expected_ledger) = start_turn(&initial);
    let mut reopened = SqliteRuntimeJournal::open(&database, session_id).unwrap();
    assert_eq!(reopened.projection().revision(), Revision(1));
    assert_eq!(reopened.last_event_sequence().0, 1);
    assert_eq!(reopened.projection(), expected_reduction.state());
    assert_eq!(reopened.ledger(), expected_ledger);
    assert_eq!(reopened.records().len(), 1);
    assert_eq!(
        reopened.records()[0].command_id(),
        &id("crash-command", CommandId::new)
    );
    assert_eq!(
        reopened.records()[0]
            .events()
            .iter()
            .map(codepursuit_core::ExecutionEventRecord::event)
            .collect::<Vec<_>>(),
        expected_reduction.events().iter().collect::<Vec<_>>()
    );
    assert_eq!(
        &reopened.replay().unwrap().projection,
        expected_reduction.state()
    );
    assert_eq!(reopened.replay().unwrap().ledger, reopened.ledger());
    let before = reopened.durable_counts().unwrap();
    assert_eq!(before.commands, 1);
    assert_eq!(before.events, 1);
    assert_eq!(before.ledger_entries, 1);

    assert_eq!(
        reopened
            .commit(
                id("crash-command", CommandId::new),
                Revision(0),
                expected_reduction,
                expected_ledger,
            )
            .unwrap(),
        JournalCommit::AlreadyCommitted
    );
    assert_eq!(reopened.durable_counts().unwrap(), before);
}
