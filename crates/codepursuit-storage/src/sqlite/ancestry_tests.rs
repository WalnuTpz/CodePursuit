use super::*;
use codepursuit_core::{
    AccountProfileIdentity, CommittedAssistantItem, EffectRecovery, PlannedEffect,
    PlatformFileIdentityV1, ProviderApiSurfaceV1, ProviderEndpointV1, ProviderKind,
    ProviderTargetV1, ProviderTerminal, ProviderTransportOptionsFingerprint, ToolIntent,
    ToolPrincipal, ToolPrincipalKind, ToolProposal,
};
use codepursuit_protocol::{AssistantItemId, ToolCallId, WorkspaceId};
use std::cell::Cell;
use std::time::Instant;
use tempfile::TempDir;

// Counts codec calls made while loading ancestor local ledgers. The target
// session's replay uses load_events/load_ledger and is deliberately separate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
struct DecodeCounts {
    event_rows: usize,
    event_bytes: usize,
    ledger_rows: usize,
    ledger_bytes: usize,
}

thread_local! {
    static DECODE_COUNTS: Cell<DecodeCounts> = const { Cell::new(DecodeCounts {
        event_rows: 0,
        event_bytes: 0,
        ledger_rows: 0,
        ledger_bytes: 0,
    }) };
}

pub(super) fn count_event_decode(payload: &str) {
    DECODE_COUNTS.with(|counts| {
        let mut value = counts.get();
        value.event_rows += 1;
        value.event_bytes += payload.len();
        counts.set(value);
    });
}

pub(super) fn count_ledger_decode(payload: &str) {
    DECODE_COUNTS.with(|counts| {
        let mut value = counts.get();
        value.ledger_rows += 1;
        value.ledger_bytes += payload.len();
        counts.set(value);
    });
}

fn open_measured(path: &Path, session: &SessionId) -> (SqliteRuntimeJournal, DecodeCounts, u128) {
    DECODE_COUNTS.with(|counts| counts.set(DecodeCounts::default()));
    let start = Instant::now();
    let journal = SqliteRuntimeJournal::open(path, session.clone()).unwrap();
    let elapsed_ns = start.elapsed().as_nanos();
    let counts = DECODE_COUNTS.with(Cell::get);
    (journal, counts, elapsed_ns)
}

fn descriptor() -> SessionDescriptor {
    SessionDescriptor::new(
        ProviderTargetV1::new(
            ProviderKind::new("fixture").unwrap(),
            ProviderEndpointV1::new("https://fixture.invalid", "/v1", "fixture-destination")
                .unwrap(),
            AccountProfileIdentity::Anonymous,
            ProviderApiSurfaceV1::new("fixture", "current").unwrap(),
            ProviderModelIdentity::new("fixture-model").unwrap(),
            ProviderTransportOptionsFingerprint::new("fixture-options").unwrap(),
        ),
        "{}",
    )
    .unwrap()
}

fn new_root(path: &Path) -> SqliteRuntimeJournal {
    let mut journal =
        SqliteRuntimeJournal::create(path, SessionId::new("ancestry-0").unwrap()).unwrap();
    journal.bind_session_descriptor(&descriptor()).unwrap();
    journal
        .bind_workspace_root(&WorkspaceRootBindingV1::new(
            WorkspaceId::new("ancestry-workspace").unwrap(),
            PlatformFileIdentityV1::new(vec![7, 2, 4]).unwrap(),
        ))
        .unwrap();
    journal
}

// Same reducer and journal entry point used by sqlite_journal_contract.
fn commit_action(
    journal: &mut SqliteRuntimeJournal,
    command: &str,
    action: ReducerAction,
    ledger: Vec<SemanticLedgerEntry>,
) {
    let revision = journal.projection().revision();
    let reduction = reduce(
        journal.projection(),
        ReducerCommand {
            expected_revision: revision,
            action,
        },
    )
    .unwrap();
    assert_eq!(
        journal
            .commit(
                CommandId::new(command).unwrap(),
                revision,
                reduction,
                ledger
            )
            .unwrap(),
        JournalCommit::Committed
    );
}

fn commit_exchange(journal: &mut SqliteRuntimeJournal, label: &str) {
    commit_exchange_items(journal, label, false);
}

#[test]
fn resume_replays_unchanged_local_history_once_and_reloads_changed_history() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("resume.db");
    let mut writer = new_root(&path);
    commit_exchange(&mut writer, "original");
    let session = writer.session_id.clone();
    let prepare = || {
        JournalOpen::preflight(&path, session.clone(), |journal| {
            assert_eq!(journal.records(), writer.records());
        })
        .unwrap()
        .1
    };
    resume::REPLAYS.set(0);
    let reopened = prepare().open(&path).unwrap();
    assert_eq!(reopened.projection(), writer.projection());
    assert_eq!(reopened.ledger(), writer.ledger());
    assert_eq!(resume::REPLAYS.get(), 1);
    drop(reopened);

    let prepared = prepare();
    commit_exchange(&mut writer, "later");
    let latest = prepared.open(&path).unwrap();
    assert_eq!(latest.records(), writer.records());
    assert_eq!(latest.projection(), writer.projection());
    assert_eq!(latest.ledger(), writer.ledger());
}

#[test]
fn resume_reads_the_replacement_database_at_the_same_path() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("original.db");
    let replacement = directory.path().join("replacement.db");
    let mut original = new_root(&path);
    commit_exchange(&mut original, "same");
    let session = original.session_id.clone();
    drop(original);
    let (_, prepared) = JournalOpen::preflight(&path, session, |_| ()).unwrap();

    // A new exchange would also change event timestamps. Only alter the ledger.
    std::fs::copy(&path, &replacement).unwrap();
    let other = Connection::open(&replacement).unwrap();
    assert_eq!(
        other
            .execute(
                "UPDATE semantic_ledger
                 SET payload_json = replace(payload_json, 'same question', 'next question')
                 WHERE command_id = 'same-start'",
                [],
            )
            .unwrap(),
        1
    );
    drop(other);
    std::fs::rename(replacement, &path).unwrap();
    let current = prepared.open(&path).unwrap();
    assert!(matches!(
        &current.ledger()[0],
        SemanticLedgerEntry::UserInputAccepted { input, .. } if input == "next question"
    ));
    assert_eq!(current.replay().unwrap().ledger, current.ledger());
}

fn commit_exchange_items(journal: &mut SqliteRuntimeJournal, label: &str, two_items: bool) {
    let turn = TurnId::new(format!("{label}-turn")).unwrap();
    let attempt = ModelAttemptId::new(format!("{label}-attempt")).unwrap();
    let item = CommittedAssistantItem::new(
        AssistantItemId::new(format!("{label}-assistant")).unwrap(),
        format!("{label} answer"),
    )
    .unwrap();
    let mut items = vec![item];
    if two_items {
        items.push(
            CommittedAssistantItem::new(
                AssistantItemId::new(format!("{label}-assistant-2")).unwrap(),
                format!("{label} second answer"),
            )
            .unwrap(),
        );
    }
    let ledger = items
        .iter()
        .map(|item| SemanticLedgerEntry::FinalAssistantItemCommitted {
            turn_id: turn.clone(),
            attempt_id: attempt.clone(),
            assistant_item_id: item.assistant_item_id().clone(),
            text: item.text().to_owned(),
            continuation: None,
        })
        .collect();
    commit_action(
        journal,
        &format!("{label}-start"),
        ReducerAction::StartTurn {
            turn_id: turn.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn.clone(),
            source: TurnInputSource::User,
            input: format!("{label} question"),
            attachments: Vec::new(),
        }],
    );
    commit_action(
        journal,
        &format!("{label}-attempt"),
        ReducerAction::StartModelAttempt {
            attempt_id: attempt.clone(),
        },
        Vec::new(),
    );
    commit_action(
        journal,
        &format!("{label}-reply"),
        ReducerAction::RecordProviderBatch {
            attempt_id: attempt.clone(),
            observation: None,
            continuation_offer: None,
            assistant_items: items,
            proposals: Vec::new(),
            usage: Vec::new(),
            diagnostics: Vec::new(),
            terminal: ProviderTerminal::completed(),
        },
        ledger,
    );
    commit_action(
        journal,
        &format!("{label}-begin-commit"),
        ReducerAction::BeginTurnCommit,
        Vec::new(),
    );
    commit_action(
        journal,
        &format!("{label}-commit"),
        ReducerAction::CommitTurn,
        Vec::new(),
    );
}

struct Chain {
    _directory: TempDir,
    path: PathBuf,
    child: SessionId,
    inherited: Vec<SemanticLedgerEntry>,
}

fn chain(depth: usize, suffix_exchanges: usize) -> Chain {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("ancestry.db");
    let mut parent = new_root(&path);
    let mut inherited = Vec::new();
    for level in 0..depth {
        commit_exchange(&mut parent, &format!("prefix-{level}"));
        inherited = parent.ledger().to_vec();
        let child = SessionId::new(format!("ancestry-{}", level + 1)).unwrap();
        parent
            .fork_current(child.clone(), parent.projection().revision())
            .unwrap();
        for index in 0..suffix_exchanges {
            commit_exchange(&mut parent, &format!("suffix-{level}-{index}"));
        }
        drop(parent);
        parent = SqliteRuntimeJournal::open(&path, child).unwrap();
        assert_eq!(parent.ledger(), inherited);
    }
    let child = parent.projection().session_id().clone();
    drop(parent);
    Chain {
        _directory: directory,
        path,
        child,
        inherited,
    }
}

fn assert_suffix_does_not_increase_decoding(depth: usize) {
    let control = chain(depth, 0);
    let with_suffix = chain(depth, 3);
    assert_eq!(control.inherited, with_suffix.inherited);
    let (control_child, control_counts, _) = open_measured(&control.path, &control.child);
    let (suffix_child, suffix_counts, _) = open_measured(&with_suffix.path, &with_suffix.child);
    assert_eq!(control_child.ledger(), control.inherited);
    assert_eq!(suffix_child.ledger(), with_suffix.inherited);
    assert_eq!(suffix_counts.ledger_rows, with_suffix.inherited.len());
    assert_eq!(suffix_counts, control_counts);
}

#[test]
fn fixed_prefix_does_not_decode_ancestor_suffix() {
    for depth in [1, 8] {
        assert_suffix_does_not_increase_decoding(depth);
    }
}

#[test]
fn ancestry_prefix_queries_use_indexed_order() {
    use rusqlite::types::Value;

    let directory = TempDir::new().unwrap();
    let path = directory.path().join("explain.db");
    let journal = new_root(&path);
    let text = |value: &str| Value::Text(value.to_owned());
    for (name, sql, params, index) in [
        (
            "commands",
            ANCESTRY_COMMANDS_SQL,
            vec![text("session")],
            "sqlite_autoindex_runtime_commands_2",
        ),
        (
            "ledger",
            ANCESTRY_LEDGER_SQL,
            vec![text("session"), text("command"), Value::Integer(2)],
            "sqlite_autoindex_semantic_ledger_1",
        ),
        (
            "event_end",
            ANCESTRY_EVENT_END_SQL,
            vec![text("session"), text("command")],
            "sqlite_autoindex_execution_events_3",
        ),
        (
            "proposals",
            ANCESTRY_PROPOSALS_SQL,
            vec![text("session"), text("attempt"), Value::Integer(10)],
            "execution_events_by_attempt",
        ),
        (
            "event",
            ANCESTRY_EVENT_SQL,
            vec![text("session"), Value::Integer(10)],
            "sqlite_autoindex_execution_events_2",
        ),
    ] {
        let mut statement = journal
            .connection
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        let plan: Vec<String> = statement
            .query_map(rusqlite::params_from_iter(params), |row| row.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(plan.iter().any(|detail| detail.contains(index)), "{plan:?}");
        assert!(
            plan.iter().all(|detail| !detail.contains("TEMP B-TREE")),
            "{plan:?}"
        );
        println!("{}", serde_json::json!({"query": name, "plan": plan}));
    }
}

#[test]
fn zero_frontier_decodes_no_ancestor_rows() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("zero.db");
    let mut root = new_root(&path);
    commit_exchange(&mut root, "first");
    commit_exchange(&mut root, "later");
    let first = root.fork_requests()[0].clone();
    let child_id = SessionId::new("zero-child").unwrap();
    root.fork_before_request(child_id.clone(), &first).unwrap();
    drop(root);

    let (child, counts, _) = open_measured(&path, &child_id);
    assert!(child.ledger().is_empty());
    assert_eq!(counts, DecodeCounts::default());
}

#[test]
fn shortened_inherited_prefix_skips_later_ancestor_and_parent_entries() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("shortened.db");
    let mut root = new_root(&path);
    for index in 0..3 {
        commit_exchange(&mut root, &format!("root-{index}"));
    }
    let expected = root.ledger()[..2].to_vec();
    let parent_id = SessionId::new("short-parent").unwrap();
    root.fork_current(parent_id.clone(), root.projection().revision())
        .unwrap();
    commit_exchange(&mut root, "root-suffix");
    drop(root);

    let mut parent = SqliteRuntimeJournal::open(&path, parent_id).unwrap();
    commit_exchange(&mut parent, "parent-local");
    let request = parent.fork_requests()[1].clone();
    assert_eq!(request.ledger_index, expected.len());
    let child_id = SessionId::new("short-child").unwrap();
    parent
        .fork_before_request(child_id.clone(), &request)
        .unwrap();
    drop(parent);

    let (child, counts, _) = open_measured(&path, &child_id);
    assert_eq!(child.ledger(), expected);
    assert_eq!(counts.ledger_rows, expected.len());
    let db = Connection::open(&path).unwrap();
    let prefix_events: i64 = db
        .query_row(
            "SELECT count(*) FROM execution_events WHERE session_id = 'ancestry-0'
             AND command_id IN ('root-0-start', 'root-0-attempt', 'root-0-reply')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        counts.event_rows <= usize::try_from(prefix_events).unwrap(),
        "{counts:?}"
    );
}

#[test]
fn prefix_ends_inside_or_at_boundary_of_a_multi_entry_command() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("command-boundary.db");
    let mut root = new_root(&path);
    commit_exchange_items(&mut root, "multi", true);
    assert_eq!(root.ledger().len(), 3);
    let expected = root.ledger().to_vec();
    let middle = SessionId::new("inside-command").unwrap();
    let boundary = SessionId::new("after-command").unwrap();
    root.fork_current(middle.clone(), root.projection().revision())
        .unwrap();
    root.fork_current(boundary.clone(), root.projection().revision())
        .unwrap();
    commit_exchange(&mut root, "after-fork");
    drop(root);

    // A fork checkpoint carries a ledger ordinal frontier. Set it between two
    // rows from the real RecordProviderBatch command to exercise that boundary.
    let db = Connection::open(&path).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE checkpoints SET ledger_entry_count = 2 WHERE checkpoint_id = ?1",
            ["fork-current:inside-command"],
        )
        .unwrap(),
        1
    );
    drop(db);
    let (middle_child, middle_counts, _) = open_measured(&path, &middle);
    assert_eq!(middle_child.ledger(), &expected[..2]);
    assert_eq!(middle_counts.ledger_rows, 2);
    let (boundary_child, boundary_counts, _) = open_measured(&path, &boundary);
    assert_eq!(boundary_child.ledger(), expected);
    assert_eq!(boundary_counts.ledger_rows, 3);
    drop(middle_child);
    drop(boundary_child);

    // The second item is outside the middle child's frontier even though its
    // event and ledger row share the same command as the first item.
    let db = Connection::open(&path).unwrap();
    for table in ["execution_events", "semantic_ledger"] {
        let sql = format!(
            "UPDATE {table} SET payload_json = '{{}}' WHERE session_id = 'ancestry-0'
             AND command_id = 'multi-reply' AND ordinal = 1"
        );
        assert_eq!(db.execute(&sql, []).unwrap(), 1);
    }
    drop(db);
    let middle_child = SqliteRuntimeJournal::open(&path, middle).unwrap();
    assert_eq!(middle_child.ledger(), &expected[..2]);
    assert!(matches!(
        SqliteRuntimeJournal::open(&path, boundary),
        Err(SqliteJournalError::Codec { .. })
    ));
}

#[test]
fn frontier_exceeding_parent_history_is_rejected() {
    let fixture = chain(1, 0);
    let db = Connection::open(&fixture.path).unwrap();
    db.execute(
        "UPDATE checkpoints SET ledger_entry_count = 3 WHERE checkpoint_id = 'fork-current:ancestry-1'",
        [],
    )
    .unwrap();
    drop(db);
    assert!(matches!(
        SqliteRuntimeJournal::open(&fixture.path, fixture.child.clone()),
        Err(SqliteJournalError::CorruptDatabase { .. })
    ));
}

#[test]
fn unselected_suffix_codec_is_checked_by_parent_and_backup_not_child() {
    for event in [false, true] {
        let fixture = chain(1, 1);
        let db = Connection::open(&fixture.path).unwrap();
        let sql = if event {
            "UPDATE execution_events SET payload_json = '{}' WHERE session_id = 'ancestry-0'
             AND command_id = 'suffix-0-0-reply' AND ordinal = 0"
        } else {
            "UPDATE semantic_ledger SET payload_json = '{}' WHERE session_id = 'ancestry-0'
             AND command_id = 'suffix-0-0-reply' AND ordinal = 0"
        };
        assert_eq!(db.execute(sql, []).unwrap(), 1);
        drop(db);

        let child = SqliteRuntimeJournal::open(&fixture.path, fixture.child.clone()).unwrap();
        assert_eq!(child.ledger(), fixture.inherited);
        assert!(matches!(
            SqliteRuntimeJournal::open(&fixture.path, SessionId::new("ancestry-0").unwrap()),
            Err(SqliteJournalError::Codec { .. })
        ));
        assert!(matches!(
            validate_database_backup(&fixture.path, &fixture._directory.path().join("cas")),
            Err(SqliteJournalError::Codec { .. })
        ));
    }
}

#[test]
fn corrupt_required_ledger_and_child_local_replay_are_rejected() {
    for corrupt_child in [false, true] {
        let fixture = chain(1, 1);
        if corrupt_child {
            let mut child =
                SqliteRuntimeJournal::open(&fixture.path, fixture.child.clone()).unwrap();
            commit_exchange(&mut child, "child-local");
        }
        let (_, prepared) =
            JournalOpen::preflight(&fixture.path, fixture.child.clone(), |_| ()).unwrap();
        let db = Connection::open(&fixture.path).unwrap();
        let (session, command) = if corrupt_child {
            ("ancestry-1", "child-local-reply")
        } else {
            ("ancestry-0", "prefix-0-reply")
        };
        assert_eq!(
            db.execute(
                "UPDATE semantic_ledger SET payload_json = '{}' WHERE session_id = ?1
                 AND command_id = ?2 AND ordinal = 0",
                params![session, command],
            )
            .unwrap(),
            1
        );
        drop(db);
        assert!(matches!(
            SqliteRuntimeJournal::open(&fixture.path, fixture.child.clone()),
            Err(SqliteJournalError::Codec { .. })
        ));
        assert!(matches!(
            prepared.open(&fixture.path),
            Err(SqliteJournalError::Codec { .. })
        ));
    }
}

#[test]
fn foreign_keys_are_checked_across_the_whole_database() {
    let fixture = chain(1, 1);
    let (_, prepared) =
        JournalOpen::preflight(&fixture.path, fixture.child.clone(), |_| ()).unwrap();
    let db = Connection::open(&fixture.path).unwrap();
    db.pragma_update(None, "foreign_keys", "OFF").unwrap();
    assert_eq!(
        db.execute(
            "DELETE FROM runtime_commands WHERE session_id = 'ancestry-0'
             AND command_id = 'suffix-0-0-reply'",
            [],
        )
        .unwrap(),
        1
    );
    drop(db);
    assert!(matches!(
        SqliteRuntimeJournal::open(&fixture.path, fixture.child.clone()),
        Err(SqliteJournalError::CorruptDatabase { .. })
    ));
    assert!(matches!(
        prepared.open(&fixture.path),
        Err(SqliteJournalError::CorruptDatabase { .. })
    ));
}

fn commit_rejected_call(
    journal: &mut SqliteRuntimeJournal,
    label: &str,
    call: &ToolCallId,
    include_hook: bool,
) {
    let turn = TurnId::new(format!("{label}-turn")).unwrap();
    let attempt = ModelAttemptId::new(format!("{label}-attempt")).unwrap();
    let proposal = ToolProposal::new(call.clone(), format!("tool.{label}"), "{}").unwrap();
    commit_action(
        journal,
        &format!("{label}-start"),
        ReducerAction::StartTurn {
            turn_id: turn.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn.clone(),
            source: TurnInputSource::User,
            input: format!("{label} question"),
            attachments: Vec::new(),
        }],
    );
    commit_action(
        journal,
        &format!("{label}-attempt"),
        ReducerAction::StartModelAttempt {
            attempt_id: attempt.clone(),
        },
        Vec::new(),
    );
    commit_action(
        journal,
        &format!("{label}-batch"),
        ReducerAction::RecordProviderBatch {
            attempt_id: attempt.clone(),
            observation: None,
            continuation_offer: None,
            assistant_items: Vec::new(),
            proposals: vec![proposal.clone()],
            usage: Vec::new(),
            diagnostics: Vec::new(),
            terminal: ProviderTerminal::completed(),
        },
        Vec::new(),
    );
    let message = format!("{label} rejected");
    commit_action(
        journal,
        &format!("{label}-reject"),
        ReducerAction::CommitToolProposalRejection {
            attempt_id: attempt.clone(),
            tool_call_id: call.clone(),
            message: message.clone(),
        },
        vec![SemanticLedgerEntry::ToolProposalRejected {
            turn_id: turn.clone(),
            attempt_id: attempt.clone(),
            tool_call_id: call.clone(),
            proposal,
            message,
        }],
    );
    if include_hook {
        let hook_call = ToolCallId::new(format!("{label}-hook-call")).unwrap();
        let intent = ToolIntent::new(
            hook_call.clone(),
            ToolPrincipal::new(
                ToolPrincipalKind::Hook,
                "fixture-check",
                WorkspaceId::new("ancestry-workspace").unwrap(),
            )
            .unwrap(),
            "hook.fixture_check.v1",
            "{}",
            vec!["workspace:read-only".to_owned()],
            Vec::new(),
            vec![PlannedEffect::new(
                EffectId::new(format!("{label}-hook-effect")).unwrap(),
                EffectRecovery::ManualRecovery,
            )],
        )
        .unwrap();
        let hook_proposal = ToolProposal::new(
            hook_call.clone(),
            intent.normalized_operation(),
            intent.normalized_arguments(),
        )
        .unwrap();
        commit_action(
            journal,
            &format!("{label}-hook"),
            ReducerAction::RecordHookIntent {
                attempt_id: attempt.clone(),
                intent: intent.clone(),
            },
            vec![SemanticLedgerEntry::CanonicalToolIntentRecorded {
                turn_id: turn,
                attempt_id: attempt,
                tool_call_id: hook_call,
                proposal: hook_proposal,
                intent,
            }],
        );
    }
    commit_action(
        journal,
        &format!("{label}-fail"),
        ReducerAction::FailTurn { reason: None },
        Vec::new(),
    );
}

#[test]
fn inherited_proposals_keep_attempt_and_hook_identity() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("proposal-identity.db");
    let mut root = new_root(&path);
    let shared_call = ToolCallId::new("shared-call").unwrap();
    commit_rejected_call(&mut root, "first", &shared_call, true);
    let first_expected = root.ledger().to_vec();
    let first_child = SessionId::new("first-child").unwrap();
    root.fork_current(first_child.clone(), root.projection().revision())
        .unwrap();
    commit_rejected_call(&mut root, "second", &shared_call, false);
    let both_expected = root.ledger().to_vec();
    let both_child = SessionId::new("both-child").unwrap();
    root.fork_current(both_child.clone(), root.projection().revision())
        .unwrap();
    commit_exchange(&mut root, "proposal-suffix");
    drop(root);

    let first = SqliteRuntimeJournal::open(&path, first_child.clone()).unwrap();
    let both = SqliteRuntimeJournal::open(&path, both_child).unwrap();
    assert_eq!(first.ledger(), first_expected);
    assert_eq!(both.ledger(), both_expected);
    let rejected: Vec<_> = both
        .ledger()
        .iter()
        .filter_map(|entry| match entry {
            SemanticLedgerEntry::ToolProposalRejected {
                attempt_id,
                tool_call_id,
                proposal,
                ..
            } => Some((
                attempt_id.clone(),
                tool_call_id.clone(),
                proposal.name().to_owned(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(rejected.len(), 2);
    assert_ne!(rejected[0].0, rejected[1].0);
    assert_eq!(rejected[0].1, rejected[1].1);
    assert_eq!(
        (rejected[0].2.as_str(), rejected[1].2.as_str()),
        ("tool.first", "tool.second")
    );
    assert!(first.ledger().iter().any(|entry| matches!(
        entry,
        SemanticLedgerEntry::CanonicalToolIntentRecorded { proposal, .. }
            if proposal.name() == "hook.fixture_check.v1"
    )));
    drop(first);
    drop(both);

    let db = Connection::open(&path).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE execution_events SET payload_json = '{}' WHERE session_id = 'ancestry-0'
             AND command_id = 'first-hook'",
            [],
        )
        .unwrap(),
        1
    );
    drop(db);
    assert!(matches!(
        SqliteRuntimeJournal::open(&path, first_child),
        Err(SqliteJournalError::Codec { .. })
    ));
}

#[test]
#[ignore = "manual ancestry open measurement"]
fn measure_ancestry_open() {
    let suffixes =
        std::env::var("CODEPURSUIT_B20_ANCESTRY_SUFFIXES").unwrap_or_else(|_| "0,4,32".to_owned());
    let repeats: usize = std::env::var("CODEPURSUIT_B20_ANCESTRY_REPEATS")
        .unwrap_or_else(|_| "3".to_owned())
        .parse()
        .unwrap();
    for depth in [1, 8] {
        for suffix in suffixes
            .split(',')
            .map(|value| value.parse::<usize>().unwrap())
        {
            let fixture = chain(depth, suffix);
            for iteration in 0..repeats {
                let (child, counts, elapsed_ns) = open_measured(&fixture.path, &fixture.child);
                assert_eq!(child.ledger(), fixture.inherited);
                println!(
                    "{}",
                    serde_json::json!({
                        "depth": depth,
                        "suffix_exchanges_per_ancestor": suffix,
                        "inherited_ledger_entries": fixture.inherited.len(),
                        "iteration": iteration,
                        "ancestor_decoded": counts,
                        "open_ns": elapsed_ns as u64,
                    })
                );
            }
        }
    }
}
