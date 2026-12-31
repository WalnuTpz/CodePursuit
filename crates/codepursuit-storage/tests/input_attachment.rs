use codepursuit_core::{
    AccountProfileIdentity, AuthorizationDecision, BUILTIN_TOOL_PRINCIPAL_ID_V1,
    CasBlobReferenceV1, CasSensitivity, CommittedAssistantItem, EffectRecovery, InputAttachment,
    InputAttachmentPath, InputAttachmentSelection, InputImageCropV1, InputImageOrigin,
    InputImageTransformV1, PlannedEffect, PlatformFileIdentityV1, ProviderApiSurfaceV1,
    ProviderEndpointV1, ProviderKind, ProviderModelIdentity, ProviderTargetV1,
    ProviderTransportOptionsFingerprint, ReducerAction, ReducerCommand, SemanticLedgerEntry,
    ToolEffectPhase, ToolIntent, ToolPrincipal, ToolPrincipalKind, ToolProposal,
    USER_ASK_OPERATION, WorkspaceRelativePathV1, WorkspaceRootBindingV1, reduce,
};
use codepursuit_protocol::{
    ApprovalDecision, ApprovalId, AssistantItemId, CanonicalToolOutcome, CheckpointId, CommandId,
    EffectId, EffectOutcome, EventSequence, McpResultMetadata, McpResultReference,
    McpResultRepresentation, ModelAttemptId, Revision, SessionId, ToolCallId, ToolImageReference,
    ToolOutputStream, ToolResult, ToolResultInjectionBoundary, ToolResultSensitivity, TurnId,
    WebSourceMetadata, WebSourceReference, WebSourceRepresentation, WorkspaceId,
};
use codepursuit_storage::{
    MutationBlobInput, SqliteCommitStage, SqliteJournalError, SqliteRuntimeJournal, ToolOutputStore,
};
use rusqlite::Connection;
use std::panic::{AssertUnwindSafe, catch_unwind};
use tempfile::TempDir;

fn id<T>(
    value: &str,
    constructor: impl FnOnce(String) -> Result<T, codepursuit_protocol::InvalidIdentifier>,
) -> T {
    constructor(value.to_owned()).unwrap()
}

fn descriptor() -> codepursuit_storage::SessionDescriptor {
    codepursuit_storage::SessionDescriptor::new(
        ProviderTargetV1::new(
            ProviderKind::new("fixture").unwrap(),
            ProviderEndpointV1::new("https://fixture.invalid", "/v1", "fixture-destination")
                .unwrap(),
            AccountProfileIdentity::Anonymous,
            ProviderApiSurfaceV1::new("fixture", "current").unwrap(),
            ProviderModelIdentity::new("fixture-model").unwrap(),
            ProviderTransportOptionsFingerprint::new("fixture-options").unwrap(),
        ),
        "{\"temperature\":0}",
    )
    .unwrap()
}

fn attachment(path: &str, bytes: &[u8]) -> (InputAttachment, MutationBlobInput) {
    let blob =
        MutationBlobInput::new(bytes.to_vec(), "text/plain", CasSensitivity::Workspace).unwrap();
    let attachment = InputAttachment::new(
        WorkspaceRelativePathV1::new(path).unwrap().into(),
        blob.reference(),
    )
    .unwrap();
    (attachment, blob)
}

fn commit_action(
    journal: &mut SqliteRuntimeJournal,
    command: &str,
    action: ReducerAction,
    ledger: Vec<SemanticLedgerEntry>,
) {
    let expected_revision = journal.projection().revision();
    let reduction = reduce(
        journal.projection(),
        ReducerCommand {
            expected_revision,
            action,
        },
    )
    .unwrap();
    journal
        .commit(
            id(command, CommandId::new),
            expected_revision,
            reduction,
            ledger,
        )
        .unwrap();
}

fn prepare_user_ask_effect(
    journal: &mut SqliteRuntimeJournal,
    label: &str,
) -> (TurnId, ModelAttemptId, ToolIntent) {
    prepare_named_test_effect(journal, label, USER_ASK_OPERATION, "{\"schema_version\":1}")
}

fn prepare_named_test_effect(
    journal: &mut SqliteRuntimeJournal,
    label: &str,
    operation: &str,
    arguments: &str,
) -> (TurnId, ModelAttemptId, ToolIntent) {
    let turn_id = id(&format!("tool-output-{label}-turn"), TurnId::new);
    let attempt_id = id(&format!("tool-output-{label}-attempt"), ModelAttemptId::new);
    // A provider may reuse a raw tool-call id in a later attempt; the builtin
    // effect id is derived from this value, so the storage owner must include
    // the attempt as well.
    let tool_call_id = id("tool-output-call", ToolCallId::new);
    let effect_id = id("tool-output-effect", EffectId::new);
    commit_action(
        journal,
        &format!("tool-output-{label}-start-turn"),
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: format!("tool output {label}"),
            attachments: Vec::new(),
        }],
    );
    commit_action(
        journal,
        &format!("tool-output-{label}-start-attempt"),
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
        Vec::new(),
    );
    let proposal = ToolProposal::new(tool_call_id.clone(), operation, arguments).unwrap();
    let proposal_action = if operation == USER_ASK_OPERATION {
        ReducerAction::RecordToolProposal {
            attempt_id: attempt_id.clone(),
            proposal: proposal.clone(),
        }
    } else {
        ReducerAction::RecordProviderBatch {
            attempt_id: attempt_id.clone(),
            observation: None,
            continuation_offer: None,
            assistant_items: Vec::new(),
            proposals: vec![proposal.clone()],
            usage: Vec::new(),
            diagnostics: Vec::new(),
            terminal: codepursuit_core::ProviderTerminal::completed(),
        }
    };
    commit_action(
        journal,
        &format!("tool-output-{label}-proposal"),
        proposal_action,
        Vec::new(),
    );
    let intent = ToolIntent::new(
        tool_call_id.clone(),
        ToolPrincipal::new(
            if operation == USER_ASK_OPERATION {
                ToolPrincipalKind::Builtin
            } else {
                ToolPrincipalKind::RuntimeSubagent
            },
            if operation == USER_ASK_OPERATION {
                BUILTIN_TOOL_PRINCIPAL_ID_V1
            } else {
                "research"
            },
            WorkspaceId::new("tool-output-workspace").unwrap(),
        )
        .unwrap(),
        operation,
        arguments,
        Vec::new(),
        Vec::new(),
        vec![PlannedEffect::new(effect_id, EffectRecovery::SafeRetry)],
    )
    .unwrap();
    commit_action(
        journal,
        &format!("tool-output-{label}-intent"),
        ReducerAction::RecordToolIntent {
            attempt_id: attempt_id.clone(),
            intent: intent.clone(),
        },
        vec![SemanticLedgerEntry::CanonicalToolIntentRecorded {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            tool_call_id: intent.tool_call_id().clone(),
            proposal,
            intent: intent.clone(),
        }],
    );
    commit_action(
        journal,
        &format!("tool-output-{label}-authorize"),
        ReducerAction::ResolveToolAuthorization {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            decision: AuthorizationDecision::Allowed,
        },
        Vec::new(),
    );
    if operation != USER_ASK_OPERATION {
        let approval_id = id(&format!("tool-output-{label}-approval"), ApprovalId::new);
        commit_action(
            journal,
            &format!("tool-output-{label}-approval-request"),
            ReducerAction::RequestToolApproval {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent.digest().clone(),
                approval_id: approval_id.clone(),
            },
            Vec::new(),
        );
        commit_action(
            journal,
            &format!("tool-output-{label}-approval-resolve"),
            ReducerAction::ResolveToolApproval {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent.digest().clone(),
                approval_id: approval_id.clone(),
                decision: ApprovalDecision::AllowOnce,
                rejection_note: None,
            },
            vec![SemanticLedgerEntry::ApprovalResolved {
                turn_id: turn_id.clone(),
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent.digest().clone(),
                approval_id,
                decision: ApprovalDecision::AllowOnce,
                rejection_note: None,
            }],
        );
    }
    commit_action(
        journal,
        &format!("tool-output-{label}-prepare"),
        ReducerAction::PrepareToolEffect {
            attempt_id: attempt_id.clone(),
            tool_call_id: intent.tool_call_id().clone(),
            intent_digest: intent.digest().clone(),
            effect_id: intent.effects()[0].effect_id().clone(),
        },
        Vec::new(),
    );
    (turn_id, attempt_id, intent)
}

fn tool_output_commit_parts(
    journal: &mut SqliteRuntimeJournal,
    turn_id: TurnId,
    attempt_id: ModelAttemptId,
    intent: &ToolIntent,
    result: ToolResult,
) -> (CommandId, Revision, codepursuit_core::Reduction) {
    let effect_id = intent.effects()[0].effect_id().clone();
    let expected_revision = journal.projection().revision();
    let reduction = reduce(
        journal.projection(),
        ReducerCommand {
            expected_revision,
            action: ReducerAction::RecordUserInteractionResponse {
                turn_id,
                attempt_id: attempt_id.clone(),
                tool_call_id: intent.tool_call_id().clone(),
                intent_digest: intent.digest().clone(),
                effect_id,
                result,
            },
        },
    )
    .unwrap();
    (
        id(
            &format!("tool-output-result-{}", attempt_id.as_str()),
            CommandId::new,
        ),
        expected_revision,
        reduction,
    )
}

fn commit_tool_output_result(
    journal: &mut SqliteRuntimeJournal,
    turn_id: TurnId,
    attempt_id: ModelAttemptId,
    intent: &ToolIntent,
    result: ToolResult,
) {
    let (command_id, expected_revision, reduction) =
        tool_output_commit_parts(journal, turn_id, attempt_id, intent, result);
    journal
        .commit(command_id, expected_revision, reduction, Vec::new())
        .unwrap();
}

fn commit_canonical_tool_outcome(
    journal: &mut SqliteRuntimeJournal,
    turn_id: TurnId,
    attempt_id: ModelAttemptId,
    intent: &ToolIntent,
    command: &str,
) {
    let expected_revision = journal.projection().revision();
    let reduction = reduce(
        journal.projection(),
        ReducerCommand {
            expected_revision,
            action: ReducerAction::CommitToolOutcome {
                attempt_id: attempt_id.clone(),
                tool_call_id: intent.tool_call_id().clone(),
                intent_digest: intent.digest().clone(),
            },
        },
    )
    .unwrap();
    let outcome = match reduction.events() {
        [codepursuit_core::ReducerEvent::ToolOutcomeCommitted { outcome, .. }] => outcome.clone(),
        events => panic!("expected one committed tool outcome, got {events:?}"),
    };
    journal
        .commit(
            id(command, CommandId::new),
            expected_revision,
            reduction,
            vec![SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                turn_id,
                attempt_id,
                tool_call_id: intent.tool_call_id().clone(),
                intent_digest: intent.digest().clone(),
                outcome,
            }],
        )
        .unwrap();
}

#[test]
fn input_attachment_publish_is_idempotent_and_reader_is_lazy_and_read_only() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("runtime.db");
    let cas_root = directory.path().join("cas");
    let missing_root = directory.path().join("not-created-yet");
    let mut journal =
        SqliteRuntimeJournal::create(&database, id("attachment-reader", SessionId::new)).unwrap();

    assert!(journal.attachment_reader(&missing_root).unwrap().is_none());
    journal.bind_cas_root(&cas_root).unwrap();

    // Binding only records the identity. Creating a reader must remain lazy and
    // must not require the supplied root to be readable at this point.
    let lazy = journal.attachment_reader(&missing_root).unwrap().unwrap();
    let (attachment, blob) = attachment("notes.txt", b"captured");
    let reference = journal.publish_input_attachment(&cas_root, &blob).unwrap();
    assert_eq!(&reference, attachment.blob());
    assert!(lazy.read(&reference).is_err());

    let reader = journal.attachment_reader(&cas_root).unwrap().unwrap();
    assert_eq!(reader.read(&reference).unwrap(), b"captured");
    assert_eq!(
        journal.publish_input_attachment(&cas_root, &blob).unwrap(),
        reference
    );

    let connection = Connection::open(&database).unwrap();
    let mutation_rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM managed_mutations", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(mutation_rows, 0);
}

#[test]
fn tool_output_store_publishes_before_commit_and_reads_bound_pages() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("tool-output.db");
    let cas_root = directory.path().join("cas");
    let session_id = id("tool-output-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    journal.bind_session_descriptor(&descriptor()).unwrap();
    journal
        .bind_workspace_root(&WorkspaceRootBindingV1::new(
            id("tool-output-workspace", WorkspaceId::new),
            PlatformFileIdentityV1::new(vec![5, 6, 7]).unwrap(),
        ))
        .unwrap();
    let store = journal.tool_output_store(&cas_root).unwrap();
    let (turn_id, attempt_id, intent) = prepare_user_ask_effect(&mut journal, "first");

    let reference = store
        .publish(ToolOutputStream::Stdout, b"0123456789", 4, 99)
        .unwrap();
    assert_eq!(reference.stored_bytes, 10);
    assert_eq!(reference.head_bytes, 4);
    assert_eq!(reference.unavailable_bytes, 99);
    commit_tool_output_result(
        &mut journal,
        turn_id,
        attempt_id.clone(),
        &intent,
        ToolResult::text(
            "summary",
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap()
        .with_output_references(vec![reference])
        .unwrap(),
    );

    let effect_id = intent.effects()[0].effect_id().clone();
    drop(journal);
    let mut journal = SqliteRuntimeJournal::open(&database, session_id).unwrap();
    let store = journal.tool_output_store(&cas_root).unwrap();
    let first = store
        .read(&attempt_id, &effect_id, ToolOutputStream::Stdout, 2, 4)
        .unwrap();
    assert_eq!(first.bytes, b"2345");
    assert_eq!(first.offset, 2);
    assert_eq!(first.stored_bytes, 10);
    assert_eq!(first.head_bytes, 4);
    assert_eq!(first.unavailable_bytes, 99);
    assert_eq!(first.next_offset, Some(6));
    let tail = store
        .read(&attempt_id, &effect_id, ToolOutputStream::Stdout, 6, 8)
        .unwrap();
    assert_eq!(tail.bytes, b"6789");
    assert_eq!(tail.next_offset, None);
    assert!(matches!(
        store.read(&attempt_id, &effect_id, ToolOutputStream::Stdout, 11, 4,),
        Err(SqliteJournalError::ToolOutputRangeOutOfBounds { .. })
    ));
    assert!(matches!(
        store.read(&attempt_id, &effect_id, ToolOutputStream::Stdout, 0, 0),
        Err(SqliteJournalError::ToolOutputPageSizeInvalid { requested: 0 })
    ));

    commit_action(
        &mut journal,
        "tool-output-fail-turn",
        ReducerAction::FailTurn { reason: None },
        Vec::new(),
    );
    let checkpoint = journal
        .create_checkpoint(
            id("tool-output-checkpoint", CheckpointId::new),
            journal.projection().revision(),
        )
        .unwrap();
    let child = SqliteRuntimeJournal::fork_from_checkpoint(
        &database,
        checkpoint.checkpoint_id().clone(),
        id("tool-output-child", SessionId::new),
    )
    .unwrap();
    let inherited_store = child.tool_output_store(&cas_root).unwrap();
    assert_eq!(
        inherited_store
            .read(&attempt_id, &effect_id, ToolOutputStream::Stdout, 2, 4,)
            .unwrap()
            .bytes,
        b"2345"
    );

    let (turn_id, after_attempt_id, after_intent) =
        prepare_user_ask_effect(&mut journal, "after-checkpoint");
    let after_effect_id = after_intent.effects()[0].effect_id().clone();
    let after_reference = store
        .publish(ToolOutputStream::Stdout, b"after-checkpoint", 16, 0)
        .unwrap();
    commit_tool_output_result(
        &mut journal,
        turn_id,
        after_attempt_id.clone(),
        &after_intent,
        ToolResult::text(
            "after checkpoint",
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap()
        .with_output_references(vec![after_reference])
        .unwrap(),
    );
    assert_eq!(
        store
            .read(
                &after_attempt_id,
                &after_effect_id,
                ToolOutputStream::Stdout,
                0,
                32,
            )
            .unwrap()
            .bytes,
        b"after-checkpoint"
    );
    assert!(matches!(
        inherited_store.read(
            &after_attempt_id,
            &after_effect_id,
            ToolOutputStream::Stdout,
            0,
            32,
        ),
        Err(SqliteJournalError::ToolOutputNotFound { .. })
    ));
}

#[test]
fn request_fork_cuts_off_outputs_in_an_inherited_ancestor_prefix() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("request-fork-outputs.db");
    let cas_root = directory.path().join("cas");
    let parent_id = id("output-ancestor", SessionId::new);
    let full_child_id = id("output-full-child", SessionId::new);
    let prefix_child_id = id("output-prefix-child", SessionId::new);
    let mut parent = SqliteRuntimeJournal::create(&database, parent_id).unwrap();
    parent.bind_session_descriptor(&descriptor()).unwrap();
    parent
        .bind_workspace_root(&WorkspaceRootBindingV1::new(
            id("tool-output-workspace", WorkspaceId::new),
            PlatformFileIdentityV1::new(vec![9, 4, 1]).unwrap(),
        ))
        .unwrap();
    parent.bind_cas_root(&cas_root).unwrap();
    let store = parent.tool_output_store(&cas_root).unwrap();
    let mut output_ids = Vec::new();
    for label in ["u1", "u2", "u3"] {
        let (turn_id, attempt_id, intent) = prepare_user_ask_effect(&mut parent, label);
        let reference = store
            .publish(ToolOutputStream::Stdout, label.as_bytes(), 2, 0)
            .unwrap();
        commit_tool_output_result(
            &mut parent,
            turn_id,
            attempt_id.clone(),
            &intent,
            ToolResult::text(
                label,
                ToolResultSensitivity::Workspace,
                ToolResultInjectionBoundary::ToolOutput,
            )
            .unwrap()
            .with_output_references(vec![reference])
            .unwrap(),
        );
        // A recorded effect result remains readable even when the failed
        // Turn never committed a canonical tool outcome to its ledger.
        commit_action(
            &mut parent,
            &format!("output-{label}-fail"),
            ReducerAction::FailTurn { reason: None },
            Vec::new(),
        );
        output_ids.push((attempt_id, intent.effects()[0].effect_id().clone()));
    }
    assert!(!parent.ledger().iter().any(|entry| matches!(
        entry,
        SemanticLedgerEntry::CanonicalToolOutcomeCommitted { .. }
    )));
    parent
        .fork_current(full_child_id.clone(), parent.projection().revision())
        .unwrap();
    let mut full_child = SqliteRuntimeJournal::open(&database, full_child_id).unwrap();
    let request = full_child.fork_requests()[1].clone();
    let expected_prefix = full_child.ledger()[..request.ledger_index].to_vec();
    full_child
        .fork_before_request(prefix_child_id.clone(), &request)
        .unwrap();
    let prefix_child = SqliteRuntimeJournal::open(&database, prefix_child_id.clone()).unwrap();
    assert_eq!(prefix_child.ledger(), expected_prefix);
    let inherited_store = prefix_child.tool_output_store(&cas_root).unwrap();
    assert_eq!(
        inherited_store
            .read(
                &output_ids[0].0,
                &output_ids[0].1,
                ToolOutputStream::Stdout,
                0,
                8,
            )
            .unwrap()
            .bytes,
        b"u1"
    );
    for (attempt_id, effect_id) in &output_ids[1..] {
        assert!(matches!(
            inherited_store.read(attempt_id, effect_id, ToolOutputStream::Stdout, 0, 8),
            Err(SqliteJournalError::ToolOutputNotFound { .. })
        ));
    }
    drop(prefix_child);
    let reopened = SqliteRuntimeJournal::open(&database, prefix_child_id).unwrap();
    assert_eq!(reopened.ledger(), expected_prefix);
    assert_eq!(
        reopened.input_draft().unwrap().unwrap().input,
        request.input
    );
    assert!(matches!(
        reopened.tool_output_store(&cas_root).unwrap().read(
            &output_ids[2].0,
            &output_ids[2].1,
            ToolOutputStream::Stdout,
            0,
            8,
        ),
        Err(SqliteJournalError::ToolOutputNotFound { .. })
    ));
}

#[test]
fn tool_output_store_keeps_reused_effect_ids_separate_by_attempt() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("reused-effect-output.db");
    let cas_root = directory.path().join("cas");
    let session_id = id("reused-effect-output-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session_id).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let store = journal.tool_output_store(&cas_root).unwrap();

    let (turn_id, attempt_id, intent) = prepare_user_ask_effect(&mut journal, "reuse-first");
    let first_reference = store
        .publish(ToolOutputStream::Stdout, b"first-attempt", 13, 0)
        .unwrap();
    commit_tool_output_result(
        &mut journal,
        turn_id,
        attempt_id.clone(),
        &intent,
        ToolResult::text(
            "first",
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap()
        .with_output_references(vec![first_reference])
        .unwrap(),
    );
    commit_action(
        &mut journal,
        "tool-output-reuse-first-fail",
        ReducerAction::FailTurn { reason: None },
        Vec::new(),
    );

    let (turn_id, second_attempt_id, second_intent) =
        prepare_user_ask_effect(&mut journal, "reuse-second");
    let second_reference = store
        .publish(ToolOutputStream::Stdout, b"second-attempt", 14, 0)
        .unwrap();
    commit_tool_output_result(
        &mut journal,
        turn_id,
        second_attempt_id.clone(),
        &second_intent,
        ToolResult::text(
            "second",
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap()
        .with_output_references(vec![second_reference])
        .unwrap(),
    );

    let effect_id = intent.effects()[0].effect_id().clone();
    assert_eq!(
        store
            .read(&attempt_id, &effect_id, ToolOutputStream::Stdout, 0, 32,)
            .unwrap()
            .bytes,
        b"first-attempt"
    );
    assert_eq!(
        store
            .read(
                &second_attempt_id,
                &effect_id,
                ToolOutputStream::Stdout,
                0,
                32,
            )
            .unwrap()
            .bytes,
        b"second-attempt"
    );
}

#[test]
fn tool_output_publish_before_failed_commit_is_reported_as_orphan() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("failed-tool-output.db");
    let cas_root = directory.path().join("cas");
    let session_id = id("failed-tool-output-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let store = journal.tool_output_store(&cas_root).unwrap();

    let (turn_id, attempt_id, intent) = prepare_user_ask_effect(&mut journal, "committed");
    let committed_reference = store
        .publish(ToolOutputStream::Stdout, b"committed-output", 16, 0)
        .unwrap();
    commit_tool_output_result(
        &mut journal,
        turn_id,
        attempt_id,
        &intent,
        ToolResult::text(
            "committed",
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap()
        .with_output_references(vec![committed_reference.clone()])
        .unwrap(),
    );
    commit_action(
        &mut journal,
        "tool-output-failed-commit-fail-turn",
        ReducerAction::FailTurn { reason: None },
        Vec::new(),
    );

    let (turn_id, orphan_attempt_id, orphan_intent) =
        prepare_user_ask_effect(&mut journal, "orphan");
    let orphan_reference = store
        .publish(ToolOutputStream::Stdout, b"orphan-output", 13, 0)
        .unwrap();
    let (command_id, expected_revision, reduction) = tool_output_commit_parts(
        &mut journal,
        turn_id,
        orphan_attempt_id.clone(),
        &orphan_intent,
        ToolResult::text(
            "orphan",
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap()
        .with_output_references(vec![orphan_reference.clone()])
        .unwrap(),
    );
    journal.set_commit_observer(|stage| {
        if stage == SqliteCommitStage::BeforeCommit {
            panic!("test commit failpoint");
        }
    });
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            let _ = journal.commit(command_id, expected_revision, reduction, Vec::new());
        }))
        .is_err()
    );
    drop(journal);

    let reopened = SqliteRuntimeJournal::open(&database, session_id).unwrap();
    assert_eq!(
        reopened
            .projection()
            .current_attempt()
            .unwrap()
            .tool_calls()[0]
            .effect()
            .unwrap()
            .phase(),
        ToolEffectPhase::Prepared
    );
    let report = reopened.startup_recovery_report(&cas_root).unwrap();
    assert!(
        report
            .orphan_blobs
            .iter()
            .any(|orphan| orphan.digest_sha256 == orphan_reference.digest)
    );
    assert!(
        !report
            .orphan_blobs
            .iter()
            .any(|orphan| orphan.digest_sha256 == committed_reference.digest)
    );
    let reopened_store = reopened.tool_output_store(&cas_root).unwrap();
    assert!(matches!(
        reopened_store.read(
            &orphan_attempt_id,
            orphan_intent.effects()[0].effect_id(),
            ToolOutputStream::Stdout,
            0,
            32,
        ),
        Err(SqliteJournalError::ToolOutputNotFound { .. })
    ));
}

#[test]
fn tool_image_is_bound_with_effect_commit_reopens_and_uncommitted_publish_is_orphaned() {
    const SCREENSHOT: &[u8] = b"bounded screenshot pixels";

    let directory = TempDir::new().unwrap();
    let database = directory.path().join("tool-image.db");
    let cas_root = directory.path().join("cas");
    let session_id = id("tool-image-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    journal.bind_session_descriptor(&descriptor()).unwrap();
    journal
        .bind_workspace_root(&WorkspaceRootBindingV1::new(
            id("tool-output-workspace", WorkspaceId::new),
            PlatformFileIdentityV1::new(vec![5, 6, 7]).unwrap(),
        ))
        .unwrap();
    let store = journal.tool_output_store(&cas_root).unwrap();

    let (turn_id, attempt_id, intent) = prepare_user_ask_effect(&mut journal, "committed-image");
    let committed_reference = store
        .publish_image(SCREENSHOT, "image/png", ToolResultSensitivity::Sensitive)
        .unwrap();
    assert_eq!(committed_reference.sensitivity(), CasSensitivity::Sensitive);
    let image_reference = ToolImageReference {
        digest: committed_reference.digest().to_lower_hex(),
        size_bytes: committed_reference.size_bytes(),
        media_type: committed_reference.media_type().to_owned(),
    };
    let result = ToolResult::text(
        "screenshot captured",
        ToolResultSensitivity::Sensitive,
        ToolResultInjectionBoundary::UntrustedExternal,
    )
    .unwrap()
    .with_image_references(vec![image_reference.clone()])
    .unwrap();
    let (command_id, expected_revision, reduction) = tool_output_commit_parts(
        &mut journal,
        turn_id.clone(),
        attempt_id.clone(),
        &intent,
        result,
    );
    journal
        .commit(command_id, expected_revision, reduction, Vec::new())
        .unwrap();
    commit_canonical_tool_outcome(
        &mut journal,
        turn_id,
        attempt_id.clone(),
        &intent,
        "tool-image-commit-outcome",
    );
    commit_action(
        &mut journal,
        "tool-image-fail-turn",
        ReducerAction::FailTurn { reason: None },
        Vec::new(),
    );
    let checkpoint = journal
        .create_checkpoint(
            id("tool-image-checkpoint", CheckpointId::new),
            journal.projection().revision(),
        )
        .unwrap();
    let child = SqliteRuntimeJournal::fork_from_checkpoint(
        &database,
        checkpoint.checkpoint_id().clone(),
        id("tool-image-child", SessionId::new),
    )
    .unwrap();
    assert!(child.ledger().iter().any(|entry| matches!(
        entry,
        SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
            outcome: CanonicalToolOutcome::Effect(effect),
            ..
        } if effect.result.as_ref().is_some_and(|result| {
            result.image_references().first() == Some(&image_reference)
        })
    )));
    assert!(
        !child
            .startup_recovery_report(&cas_root)
            .unwrap()
            .orphan_blobs
            .iter()
            .any(|entry| entry.digest_sha256 == committed_reference.digest().to_lower_hex())
    );
    drop(child);

    let (turn_id, orphan_attempt_id, orphan_intent) =
        prepare_user_ask_effect(&mut journal, "orphan-image");
    let orphan_reference = store
        .publish_image(
            b"orphan screenshot",
            "image/webp",
            ToolResultSensitivity::Workspace,
        )
        .unwrap();
    let orphan_result = ToolResult::text(
        "screenshot captured",
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::UntrustedExternal,
    )
    .unwrap()
    .with_image_references(vec![ToolImageReference {
        digest: orphan_reference.digest().to_lower_hex(),
        size_bytes: orphan_reference.size_bytes(),
        media_type: orphan_reference.media_type().to_owned(),
    }])
    .unwrap();
    let (command_id, expected_revision, reduction) = tool_output_commit_parts(
        &mut journal,
        turn_id,
        orphan_attempt_id,
        &orphan_intent,
        orphan_result,
    );
    journal.set_commit_observer(|stage| {
        if stage == SqliteCommitStage::BeforeCommit {
            panic!("test effect-outcome commit failpoint");
        }
    });
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            let _ = journal.commit(command_id, expected_revision, reduction, Vec::new());
        }))
        .is_err()
    );
    drop(journal);

    let reopened = SqliteRuntimeJournal::open(&database, session_id).unwrap();
    assert!(reopened.ledger().iter().any(|entry| matches!(
        entry,
        SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
            outcome: CanonicalToolOutcome::Effect(effect),
            ..
        } if effect.result.as_ref().is_some_and(|result| {
            result.sensitivity() == ToolResultSensitivity::Sensitive
                && result.injection_boundary() == ToolResultInjectionBoundary::UntrustedExternal
                && result.image_references().first() == Some(&image_reference)
        })
    )));
    let reader = reopened.attachment_reader(&cas_root).unwrap().unwrap();
    let read_reference = CasBlobReferenceV1::new(
        committed_reference.digest().clone(),
        committed_reference.size_bytes(),
        committed_reference.media_type(),
        committed_reference.sensitivity(),
    )
    .unwrap();
    assert_eq!(reader.read(&read_reference).unwrap(), SCREENSHOT);
    let report = reopened.startup_recovery_report(&cas_root).unwrap();
    assert!(
        !report
            .orphan_blobs
            .iter()
            .any(|entry| entry.digest_sha256 == committed_reference.digest().to_lower_hex())
    );
    assert!(
        report
            .orphan_blobs
            .iter()
            .any(|entry| entry.digest_sha256 == orphan_reference.digest().to_lower_hex())
    );
}

#[test]
fn tool_output_store_rejects_sensitive_rows_before_cas_read() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("sensitive-tool-output.db");
    let cas_root = directory.path().join("cas");
    let session_id = id("sensitive-tool-output-session", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session_id).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let store = journal.tool_output_store(&cas_root).unwrap();
    let (turn_id, attempt_id, intent) = prepare_user_ask_effect(&mut journal, "sensitive");
    let reference = store
        .publish(ToolOutputStream::Stderr, b"sensitive", 9, 0)
        .unwrap();
    commit_tool_output_result(
        &mut journal,
        turn_id,
        attempt_id.clone(),
        &intent,
        ToolResult::text(
            "summary",
            ToolResultSensitivity::Sensitive,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap()
        .with_output_references(vec![reference])
        .unwrap(),
    );

    let effect_id = intent.effects()[0].effect_id().clone();
    assert!(matches!(
        store.read(&attempt_id, &effect_id, ToolOutputStream::Stderr, 0, 4,),
        Err(SqliteJournalError::ToolOutputSensitive)
    ));
}

#[test]
fn fixed_image_ledger_checkpoint_and_request_fork_retain_original_and_result() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("fixed-ledger.db");
    let backup = directory.path().join("fixed-ledger-backup.db");
    let cas_root = directory.path().join("cas");
    let session_id = id("fixed-parent", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    journal.bind_session_descriptor(&descriptor()).unwrap();
    journal
        .bind_workspace_root(&WorkspaceRootBindingV1::new(
            id("fixed-workspace", WorkspaceId::new),
            PlatformFileIdentityV1::new(vec![7, 8, 9]).unwrap(),
        ))
        .unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let publish = |journal: &mut SqliteRuntimeJournal, bytes: &[u8]| {
        journal
            .publish_input_attachment(
                &cas_root,
                &MutationBlobInput::new(bytes.to_vec(), "image/png", CasSensitivity::Workspace)
                    .unwrap(),
            )
            .unwrap()
    };
    let original = publish(&mut journal, b"\x89PNG\0\xfforiginal");
    let result = publish(&mut journal, b"\x89PNG\0\xffresult");
    let attachment = InputAttachment::new_fixed_image(
        InputAttachmentPath::new("deleted.png").unwrap(),
        result.clone(),
        InputImageOrigin {
            original_blob: original.clone(),
            original_width: 6,
            original_height: 4,
            transform: Some(InputImageTransformV1 {
                crop: Some(InputImageCropV1 {
                    x: 1,
                    y: 1,
                    width: 3,
                    height: 2,
                }),
                fit: None,
            }),
            result_width: 3,
            result_height: 2,
        },
    )
    .unwrap();
    let selection = InputAttachmentSelection::from_accepted(&attachment).unwrap();
    let turn_id = id("fixed-turn", TurnId::new);
    let accepted = SemanticLedgerEntry::UserInputAccepted {
        turn_id: turn_id.clone(),
        source: codepursuit_core::TurnInputSource::User,
        input: "fixed image".to_owned(),
        attachments: vec![attachment],
    };
    commit_action(
        &mut journal,
        "fixed-start",
        ReducerAction::StartTurn { turn_id },
        vec![accepted.clone()],
    );
    commit_action(
        &mut journal,
        "fixed-finish",
        ReducerAction::FailTurn { reason: None },
        Vec::new(),
    );
    let checkpoint = journal
        .create_checkpoint(
            id("fixed-checkpoint", CheckpointId::new),
            journal.projection().revision(),
        )
        .unwrap();
    let child_id = id("fixed-child", SessionId::new);
    let child = SqliteRuntimeJournal::fork_from_checkpoint(
        &database,
        checkpoint.checkpoint_id().clone(),
        child_id.clone(),
    )
    .unwrap();
    assert_eq!(child.ledger(), std::slice::from_ref(&accepted));
    drop(child);
    let request_child_id = id("fixed-request-child", SessionId::new);
    let request = journal.fork_requests().remove(0);
    journal
        .fork_before_request(request_child_id.clone(), &request)
        .unwrap();
    assert!(
        journal
            .startup_recovery_report(&cas_root)
            .unwrap()
            .orphan_blobs
            .is_empty()
    );
    codepursuit_storage::backup_database(&database, &backup).unwrap();
    assert_eq!(
        codepursuit_storage::validate_database_backup(&backup, &cas_root)
            .unwrap()
            .blobs,
        2
    );
    drop(journal);
    for path in [&database, &backup] {
        for owner in [&session_id, &child_id] {
            let reopened = SqliteRuntimeJournal::open(path, owner.clone()).unwrap();
            assert_eq!(reopened.ledger(), std::slice::from_ref(&accepted));
            assert_eq!(reopened.replay().unwrap().ledger, vec![accepted.clone()]);
            assert_eq!(
                reopened.read_cas_blob(&cas_root, &original).unwrap(),
                b"\x89PNG\0\xfforiginal"
            );
            assert_eq!(
                reopened.read_cas_blob(&cas_root, &result).unwrap(),
                b"\x89PNG\0\xffresult"
            );
        }
        let request_child = SqliteRuntimeJournal::open(path, request_child_id.clone()).unwrap();
        assert!(request_child.ledger().is_empty());
        assert_eq!(
            request_child.input_draft().unwrap().unwrap().attachments,
            vec![selection.clone()]
        );
    }
}

#[test]
fn input_attachment_inherited_by_fork_prevents_false_cas_orphan() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("runtime.db");
    let cas_root = directory.path().join("cas");
    let parent_id = id("attachment-parent", SessionId::new);
    let child_id = id("attachment-child", SessionId::new);
    let turn_id = id("attachment-turn", TurnId::new);
    let attempt_id = id("attachment-attempt", ModelAttemptId::new);
    let assistant_id = id("attachment-assistant", AssistantItemId::new);
    let workspace = WorkspaceRootBindingV1::new(
        id("attachment-workspace", WorkspaceId::new),
        PlatformFileIdentityV1::new(vec![1, 2, 3, 4]).unwrap(),
    );
    let mut parent = SqliteRuntimeJournal::create(&database, parent_id).unwrap();
    parent.bind_session_descriptor(&descriptor()).unwrap();
    parent.bind_workspace_root(&workspace).unwrap();
    parent.bind_cas_root(&cas_root).unwrap();

    let (inherited_attachment, inherited_blob) = attachment("src/input.txt", b"inherited");
    let inherited_reference = parent
        .publish_input_attachment(&cas_root, &inherited_blob)
        .unwrap();
    assert_eq!(&inherited_reference, inherited_attachment.blob());

    commit_action(
        &mut parent,
        "attachment-start",
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "use the attachment".to_owned(),
            attachments: vec![inherited_attachment],
        }],
    );
    commit_action(
        &mut parent,
        "attachment-attempt",
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
        Vec::new(),
    );
    let assistant = CommittedAssistantItem::new(assistant_id.clone(), "done").unwrap();
    commit_action(
        &mut parent,
        "attachment-assistant",
        ReducerAction::CommitAssistantItem {
            attempt_id: attempt_id.clone(),
            item: assistant.clone(),
        },
        vec![SemanticLedgerEntry::FinalAssistantItemCommitted {
            turn_id,
            attempt_id: attempt_id.clone(),
            assistant_item_id: assistant_id,
            text: assistant.text().to_owned(),
            continuation: assistant.continuation().cloned(),
        }],
    );
    commit_action(
        &mut parent,
        "attachment-transport",
        ReducerAction::RecordProviderTransportEnded {
            attempt_id: attempt_id.clone(),
        },
        Vec::new(),
    );
    commit_action(
        &mut parent,
        "attachment-terminal",
        ReducerAction::RecordModelAttemptTerminal {
            attempt_id,
            outcome: codepursuit_core::ModelAttemptOutcome::Completed,
        },
        Vec::new(),
    );
    commit_action(
        &mut parent,
        "attachment-commit-start",
        ReducerAction::BeginTurnCommit,
        Vec::new(),
    );
    commit_action(
        &mut parent,
        "attachment-commit",
        ReducerAction::CommitTurn,
        Vec::new(),
    );
    let checkpoint = parent
        .create_checkpoint(
            id("attachment-checkpoint", CheckpointId::new),
            parent.projection().revision(),
        )
        .unwrap();

    let (_orphan_attachment, orphan_blob) = attachment("src/orphan.txt", b"orphan");
    let orphan_reference = parent
        .publish_input_attachment(&cas_root, &orphan_blob)
        .unwrap();
    drop(parent);

    let child = SqliteRuntimeJournal::fork_from_checkpoint(
        &database,
        checkpoint.checkpoint_id().clone(),
        child_id,
    )
    .unwrap();
    assert!(child.ledger().iter().any(|entry| {
        matches!(
            entry,
            SemanticLedgerEntry::UserInputAccepted { attachments, .. }
                if attachments.iter().any(|attachment| attachment.blob() == &inherited_reference)
        )
    }));
    let report = child.startup_recovery_report(&cas_root).unwrap();
    assert!(
        !report
            .orphan_blobs
            .iter()
            .any(|entry| entry.digest_sha256 == inherited_reference.digest().to_lower_hex())
    );
    assert!(
        report
            .orphan_blobs
            .iter()
            .any(|entry| entry.digest_sha256 == orphan_reference.digest().to_lower_hex())
    );
}

fn web_source_metadata(label: &str) -> WebSourceMetadata {
    WebSourceMetadata {
        url: format!("https://fixture.test/{label}"),
        http_status: 200,
        mime: "text/plain".to_owned(),
        retrieved_at_unix_ms: 123,
        representation: WebSourceRepresentation::Utf8Text,
    }
}

fn web_source_result(reference: WebSourceReference) -> ToolResult {
    ToolResult::text(
        "web source captured",
        ToolResultSensitivity::Public,
        ToolResultInjectionBoundary::UntrustedExternal,
    )
    .unwrap()
    .with_web_source(Some(reference))
    .unwrap()
}

fn commit_web_source(
    journal: &mut SqliteRuntimeJournal,
    store: &ToolOutputStore,
    label: &str,
    text: &str,
) -> (ModelAttemptId, EffectId, WebSourceReference) {
    let (turn_id, attempt_id, intent) = prepare_user_ask_effect(journal, label);
    let reference = store
        .publish_web_source(text, web_source_metadata(label))
        .unwrap();
    let effect_id = intent.effects()[0].effect_id().clone();
    commit_tool_output_result(
        journal,
        turn_id,
        attempt_id.clone(),
        &intent,
        web_source_result(reference.clone()),
    );
    commit_action(
        journal,
        &format!("web-source-{label}-finish"),
        ReducerAction::FailTurn { reason: None },
        Vec::new(),
    );
    (attempt_id, effect_id, reference)
}

#[test]
fn web_source_reads_utf8_pages_after_reopen_and_shares_verified_cache() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("web-source-pages.db");
    let cas_root = directory.path().join("cas");
    let session_id = id("web-source-pages", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let store = journal.tool_output_store(&cas_root).unwrap();

    let text = format!("{}雪🙂end", "x".repeat(600 * 1024));
    let (attempt, effect, reference) = commit_web_source(&mut journal, &store, "long", &text);
    let (empty_attempt, empty_effect, empty_reference) =
        commit_web_source(&mut journal, &store, "empty", "");
    assert_eq!(reference.size_bytes, text.len() as u64);
    assert!(reference.size_bytes > 512 * 1024);
    assert_eq!(empty_reference.size_bytes, 0);
    assert_eq!(
        effect, empty_effect,
        "effects may be reused across attempts"
    );
    drop(journal);

    let reopened = SqliteRuntimeJournal::open(&database, session_id).unwrap();
    let store = reopened.tool_output_store(&cas_root).unwrap();
    let head = store.read_web_source(&attempt, &effect, 0, 49152).unwrap();
    assert_eq!(head.text.len(), 49152);
    assert_eq!(head.next_offset, Some(49152));
    let start = 600 * 1024;
    let page = store.read_web_source(&attempt, &effect, start, 4).unwrap();
    assert_eq!(page.reference, reference);
    assert_eq!(page.text, "雪");
    assert_eq!(page.offset, start);
    assert_eq!(page.next_offset, Some(start + 3));
    let next = store
        .read_web_source(&attempt, &effect, page.next_offset.unwrap(), 4)
        .unwrap();
    assert_eq!(next.text, "🙂");
    assert_eq!(next.next_offset, Some(start + 7));
    assert!(matches!(
        store.read_web_source(&attempt, &effect, start + 1, 4),
        Err(SqliteJournalError::WebSourceInvalidByteOffset { .. })
    ));
    assert!(matches!(
        store.read_web_source(&attempt, &effect, reference.size_bytes + 1, 4),
        Err(SqliteJournalError::WebSourceRangeOutOfBounds { .. })
    ));
    assert!(matches!(
        store.read_web_source(&attempt, &effect, 0, 3),
        Err(SqliteJournalError::WebSourcePageSizeInvalid { .. })
    ));
    assert!(matches!(
        store.read_web_source(&attempt, &effect, 0, 49153),
        Err(SqliteJournalError::WebSourcePageSizeInvalid { .. })
    ));
    let eof = store
        .read_web_source(&attempt, &effect, reference.size_bytes, 4)
        .unwrap();
    assert!(eof.text.is_empty());
    assert_eq!(eof.next_offset, None);
    let empty = store
        .read_web_source(&empty_attempt, &empty_effect, 0, 4)
        .unwrap();
    assert_eq!(empty.reference, empty_reference);
    assert!(empty.text.is_empty());
    assert_eq!(empty.next_offset, None);

    let sibling = SqliteRuntimeJournal::create_in_database(
        &database,
        id("web-source-unrelated", SessionId::new),
    )
    .unwrap();
    assert!(matches!(
        sibling
            .tool_output_store(&cas_root)
            .unwrap()
            .read_web_source(&attempt, &effect, 0, 4),
        Err(SqliteJournalError::WebSourceNotFound { .. })
    ));

    store.read_web_source(&attempt, &effect, start, 4).unwrap();
    let shared_store = store.clone();
    std::fs::remove_file(cas_root.join("objects").join(&reference.digest)).unwrap();
    assert_eq!(
        shared_store
            .read_web_source(&attempt, &effect, start, 4)
            .unwrap()
            .text,
        "雪",
        "a cloned handle shares the verified text cache"
    );
    let cold = reopened.tool_output_store(&cas_root).unwrap();
    assert!(matches!(
        cold.read_web_source(&attempt, &effect, start, 4),
        Err(SqliteJournalError::Cas { .. })
    ));
}

#[test]
fn web_source_request_fork_respects_a_shortened_ancestor_prefix() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("web-source-fork.db");
    let cas_root = directory.path().join("cas");
    let mut parent =
        SqliteRuntimeJournal::create(&database, id("web-source-parent", SessionId::new)).unwrap();
    parent.bind_cas_root(&cas_root).unwrap();
    parent.bind_session_descriptor(&descriptor()).unwrap();
    parent
        .bind_workspace_root(&WorkspaceRootBindingV1::new(
            id("tool-output-workspace", WorkspaceId::new),
            PlatformFileIdentityV1::new(vec![9, 4, 1]).unwrap(),
        ))
        .unwrap();
    let store = parent.tool_output_store(&cas_root).unwrap();
    let first = commit_web_source(&mut parent, &store, "fork-one", "first source");
    let second = commit_web_source(&mut parent, &store, "fork-two", "second source");
    let third = commit_web_source(&mut parent, &store, "fork-three", "third source");

    let child_id = id("web-source-full-child", SessionId::new);
    let prefix_id = id("web-source-prefix-child", SessionId::new);
    parent
        .fork_current(child_id.clone(), parent.projection().revision())
        .unwrap();
    let mut child = SqliteRuntimeJournal::open(&database, child_id).unwrap();
    let inherited_all = child.tool_output_store(&cas_root).unwrap();
    for (source, expected) in [
        (&first, "first source"),
        (&second, "second source"),
        (&third, "third source"),
        (&first, "first source"),
    ] {
        assert_eq!(
            inherited_all
                .read_web_source(&source.0, &source.1, 0, 32)
                .unwrap()
                .text,
            expected
        );
    }
    let later = commit_web_source(&mut parent, &store, "after-fork", "later source");
    assert!(matches!(
        inherited_all.read_web_source(&later.0, &later.1, 0, 32),
        Err(SqliteJournalError::WebSourceNotFound { .. })
    ));
    let request = child.fork_requests()[1].clone();
    child
        .fork_before_request(prefix_id.clone(), &request)
        .unwrap();
    drop(child);
    let prefix = SqliteRuntimeJournal::open(&database, prefix_id).unwrap();
    let inherited = prefix.tool_output_store(&cas_root).unwrap();
    assert_eq!(
        inherited
            .read_web_source(&first.0, &first.1, 0, 32)
            .unwrap()
            .text,
        "first source"
    );
    for (attempt, effect, _) in [&second, &third] {
        assert!(matches!(
            inherited.read_web_source(attempt, effect, 0, 32),
            Err(SqliteJournalError::WebSourceNotFound { .. })
        ));
    }
}

#[test]
fn web_source_deleted_fork_handles_cannot_read_surviving_parent_source() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("web-source-deleted-fork.db");
    let cas_root = directory.path().join("cas");
    let mut parent =
        SqliteRuntimeJournal::create(&database, id("web-source-surviving-parent", SessionId::new))
            .unwrap();
    parent.bind_cas_root(&cas_root).unwrap();
    parent.bind_session_descriptor(&descriptor()).unwrap();
    parent
        .bind_workspace_root(&WorkspaceRootBindingV1::new(
            id("tool-output-workspace", WorkspaceId::new),
            PlatformFileIdentityV1::new(vec![9, 4, 1]).unwrap(),
        ))
        .unwrap();
    let parent_store = parent.tool_output_store(&cas_root).unwrap();
    let (attempt, effect, reference) =
        commit_web_source(&mut parent, &parent_store, "surviving", "parent source");
    let child_id = id("web-source-deleted-child", SessionId::new);
    parent
        .fork_current(child_id.clone(), parent.projection().revision())
        .unwrap();
    drop(parent);

    let child = SqliteRuntimeJournal::open(&database, child_id.clone()).unwrap();
    let warm = child.tool_output_store(&cas_root).unwrap();
    let cold = child.tool_output_store(&cas_root).unwrap();
    assert_eq!(
        warm.read_web_source(&attempt, &effect, 0, 32).unwrap().text,
        "parent source"
    );
    drop(child);

    let scope = SqliteRuntimeJournal::delete_scope(&database, &child_id).unwrap();
    assert!(scope.reclaimable_blobs.is_empty());
    let preview = SqliteRuntimeJournal::preview_session_delete(scope, &[]).unwrap();
    let pending = SqliteRuntimeJournal::apply_session_delete(
        &database,
        &child_id,
        &preview.children,
        &preview.scope_token,
        false,
    )
    .unwrap();
    for handle in [&warm, &cold] {
        assert!(matches!(
            handle.read_web_source(&attempt, &effect, 0, 32),
            Err(SqliteJournalError::WebSourceNotFound { .. })
        ));
    }
    assert_eq!(
        parent_store
            .read_web_source(&attempt, &effect, 0, 32)
            .unwrap()
            .text,
        "parent source"
    );
    assert!(cas_root.join("objects").join(&reference.digest).is_file());
    SqliteRuntimeJournal::retry_session_delete_cas(&database, &cas_root, &pending.operation_id)
        .unwrap();
    SqliteRuntimeJournal::finish_pending_session_delete(&database, &pending.operation_id).unwrap();
}

#[test]
fn web_source_commit_failure_is_orphaned_and_backup_checks_event_and_blob() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("web-source-backup.db");
    let cas_root = directory.path().join("cas");
    let session_id = id("web-source-backup", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let store = journal.tool_output_store(&cas_root).unwrap();
    let (attempt, effect, retained) =
        commit_web_source(&mut journal, &store, "retained", "retained text");

    let (turn_id, orphan_attempt, intent) = prepare_user_ask_effect(&mut journal, "orphan-web");
    let orphan = store
        .publish_web_source("orphan text", web_source_metadata("orphan"))
        .unwrap();
    let (command, revision, reduction) = tool_output_commit_parts(
        &mut journal,
        turn_id,
        orphan_attempt.clone(),
        &intent,
        web_source_result(orphan.clone()),
    );
    journal.set_commit_observer(|stage| {
        if stage == SqliteCommitStage::BeforeCommit {
            panic!("test web source commit failpoint");
        }
    });
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            let _ = journal.commit(command, revision, reduction, Vec::new());
        }))
        .is_err()
    );
    drop(journal);

    let reopened = SqliteRuntimeJournal::open(&database, session_id).unwrap();
    let report = reopened.startup_recovery_report(&cas_root).unwrap();
    assert!(
        report
            .orphan_blobs
            .iter()
            .any(|entry| entry.digest_sha256 == orphan.digest)
    );
    assert!(
        !report
            .orphan_blobs
            .iter()
            .any(|entry| entry.digest_sha256 == retained.digest)
    );
    assert!(matches!(
        reopened
            .tool_output_store(&cas_root)
            .unwrap()
            .read_web_source(&orphan_attempt, intent.effects()[0].effect_id(), 0, 32,),
        Err(SqliteJournalError::WebSourceNotFound { .. })
    ));
    assert_eq!(
        codepursuit_storage::validate_database_backup(&database, &cas_root)
            .unwrap()
            .blobs,
        1
    );
    let backup = directory.path().join("web-source-snapshot.db");
    codepursuit_storage::backup_database(&database, &backup).unwrap();
    assert_eq!(
        codepursuit_storage::validate_database_backup(&backup, &cas_root)
            .unwrap()
            .blobs,
        1
    );
    let restored =
        SqliteRuntimeJournal::open(&backup, id("web-source-backup", SessionId::new)).unwrap();
    assert_eq!(
        restored
            .tool_output_store(&cas_root)
            .unwrap()
            .read_web_source(&attempt, &effect, 0, 32)
            .unwrap()
            .text,
        "retained text"
    );
    drop(restored);

    let raw = Connection::open(&database).unwrap();
    let different = serde_json::to_string(&web_source_metadata("different")).unwrap();
    raw.execute(
        "UPDATE web_source_artifacts SET source_json = ?1 WHERE attempt_id = ?2 AND effect_id = ?3",
        rusqlite::params![different, attempt.as_str(), effect.as_str()],
    )
    .unwrap();
    assert!(codepursuit_storage::validate_database_backup(&database, &cas_root).is_err());
    raw.execute(
        "UPDATE web_source_artifacts SET source_json = ?1 WHERE attempt_id = ?2 AND effect_id = ?3",
        rusqlite::params![
            serde_json::to_string(&retained.source).unwrap(),
            attempt.as_str(),
            effect.as_str()
        ],
    )
    .unwrap();
    drop(raw);
    std::fs::remove_file(cas_root.join("objects").join(&retained.digest)).unwrap();
    assert!(codepursuit_storage::validate_database_backup(&database, &cas_root).is_err());
}

#[test]
fn web_source_delete_keeps_shared_blob_until_its_last_session_is_deleted() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("web-source-delete.db");
    let cas_root = directory.path().join("cas");
    let target_id = id("web-source-delete-target", SessionId::new);
    let survivor_id = id("web-source-delete-survivor", SessionId::new);
    let mut target = SqliteRuntimeJournal::create(&database, target_id.clone()).unwrap();
    target.bind_cas_root(&cas_root).unwrap();
    let target_store = target.tool_output_store(&cas_root).unwrap();
    let target_source = commit_web_source(&mut target, &target_store, "target", "shared text");
    target_store
        .read_web_source(&target_source.0, &target_source.1, 0, 32)
        .unwrap();
    drop(target);

    let mut survivor =
        SqliteRuntimeJournal::create_in_database(&database, survivor_id.clone()).unwrap();
    let survivor_store = survivor.tool_output_store(&cas_root).unwrap();
    let (survivor_turn, survivor_attempt, survivor_intent) =
        prepare_user_ask_effect(&mut survivor, "survivor");
    let survivor_reference = survivor_store
        .publish_web_source("shared text", web_source_metadata("survivor"))
        .unwrap();
    commit_tool_output_result(
        &mut survivor,
        survivor_turn.clone(),
        survivor_attempt.clone(),
        &survivor_intent,
        web_source_result(survivor_reference.clone()),
    );
    commit_canonical_tool_outcome(
        &mut survivor,
        survivor_turn,
        survivor_attempt.clone(),
        &survivor_intent,
        "web-source-survivor-outcome",
    );
    commit_action(
        &mut survivor,
        "web-source-survivor-finish",
        ReducerAction::FailTurn { reason: None },
        Vec::new(),
    );
    let survivor_source = (
        survivor_attempt,
        survivor_intent.effects()[0].effect_id().clone(),
        survivor_reference,
    );
    assert_eq!(target_source.2.digest, survivor_source.2.digest);
    drop(survivor);

    let scope = SqliteRuntimeJournal::delete_scope(&database, &target_id).unwrap();
    assert_eq!(scope.record_counts.get("web_source_artifacts"), Some(&1));
    assert!(scope.reclaimable_blobs.is_empty());
    let preview = SqliteRuntimeJournal::preview_session_delete(scope, &[]).unwrap();
    let pending = SqliteRuntimeJournal::apply_session_delete(
        &database,
        &target_id,
        &preview.children,
        &preview.scope_token,
        true,
    )
    .unwrap();
    assert!(matches!(
        target_store.read_web_source(&target_source.0, &target_source.1, 0, 32),
        Err(SqliteJournalError::WebSourceNotFound { .. })
    ));
    let progress =
        SqliteRuntimeJournal::retry_session_delete_cas(&database, &cas_root, &pending.operation_id)
            .unwrap();
    assert!(!progress.pending);
    SqliteRuntimeJournal::finish_pending_session_delete(&database, &pending.operation_id).unwrap();
    let survivor = SqliteRuntimeJournal::open(&database, survivor_id.clone()).unwrap();
    assert_eq!(
        survivor
            .tool_output_store(&cas_root)
            .unwrap()
            .read_web_source(&survivor_source.0, &survivor_source.1, 0, 32)
            .unwrap()
            .text,
        "shared text"
    );
    drop(survivor);
    codepursuit_storage::validate_database_backup(&database, &cas_root).unwrap();

    let scope = SqliteRuntimeJournal::delete_scope(&database, &survivor_id).unwrap();
    assert_eq!(scope.reclaimable_blobs.len(), 1);
    let preview = SqliteRuntimeJournal::preview_session_delete(scope, &[]).unwrap();
    let pending = SqliteRuntimeJournal::apply_session_delete(
        &database,
        &survivor_id,
        &preview.children,
        &preview.scope_token,
        true,
    )
    .unwrap();
    let progress =
        SqliteRuntimeJournal::retry_session_delete_cas(&database, &cas_root, &pending.operation_id)
            .unwrap();
    assert!(!progress.pending);
    assert!(
        !cas_root
            .join("objects")
            .join(&survivor_source.2.digest)
            .exists()
    );
    SqliteRuntimeJournal::finish_pending_session_delete(&database, &pending.operation_id).unwrap();
}

fn mcp_result_metadata(label: &str) -> McpResultMetadata {
    McpResultMetadata {
        server_id: "fixture".to_owned(),
        tool_name: label.to_owned(),
        resources: vec!["https://fixture.test/mcp".to_owned()],
        egress_destinations: vec!["fixture.test".to_owned()],
        representation: if label == "structured" {
            McpResultRepresentation::StructuredJson
        } else {
            McpResultRepresentation::Utf8Text
        },
    }
}

fn mcp_result(reference: McpResultReference, sensitivity: ToolResultSensitivity) -> ToolResult {
    ToolResult::text(
        "MCP observation preview",
        sensitivity,
        ToolResultInjectionBoundary::UntrustedExternal,
    )
    .unwrap()
    .with_mcp_result(Some(reference))
    .unwrap()
}

fn prepare_mcp_effect(
    journal: &mut SqliteRuntimeJournal,
    label: &str,
) -> (TurnId, ModelAttemptId, ToolIntent) {
    let turn_id = id(&format!("mcp-{label}-turn"), TurnId::new);
    let attempt_id = id(&format!("mcp-{label}-attempt"), ModelAttemptId::new);
    let tool_call_id = id(&format!("mcp-{label}-call"), ToolCallId::new);
    let effect_id = id(&format!("mcp-{label}-effect"), EffectId::new);
    let approval_id = id(&format!("mcp-{label}-approval"), ApprovalId::new);
    let operation = format!("mcp.fixture.{label}");
    let arguments = "{}";
    commit_action(
        journal,
        &format!("mcp-{label}-turn"),
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "read MCP observation".to_owned(),
            attachments: Vec::new(),
        }],
    );
    commit_action(
        journal,
        &format!("mcp-{label}-attempt"),
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
        Vec::new(),
    );
    let proposal = ToolProposal::new(tool_call_id.clone(), operation.as_str(), arguments).unwrap();
    commit_action(
        journal,
        &format!("mcp-{label}-proposal"),
        ReducerAction::RecordToolProposal {
            attempt_id: attempt_id.clone(),
            proposal: proposal.clone(),
        },
        Vec::new(),
    );
    let intent = ToolIntent::new(
        tool_call_id.clone(),
        ToolPrincipal::new(
            ToolPrincipalKind::Mcp,
            "fixture",
            id("tool-output-workspace", WorkspaceId::new),
        )
        .unwrap(),
        operation.as_str(),
        arguments,
        vec!["https://fixture.test/mcp".to_owned()],
        vec!["fixture.test".to_owned()],
        vec![PlannedEffect::new(
            effect_id.clone(),
            EffectRecovery::ManualRecovery,
        )],
    )
    .unwrap();
    commit_action(
        journal,
        &format!("mcp-{label}-intent"),
        ReducerAction::RecordToolIntent {
            attempt_id: attempt_id.clone(),
            intent: intent.clone(),
        },
        vec![SemanticLedgerEntry::CanonicalToolIntentRecorded {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            proposal,
            intent: intent.clone(),
        }],
    );
    commit_action(
        journal,
        &format!("mcp-{label}-authorize"),
        ReducerAction::ResolveToolAuthorization {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            decision: AuthorizationDecision::Allowed,
        },
        Vec::new(),
    );
    commit_action(
        journal,
        &format!("mcp-{label}-approval-request"),
        ReducerAction::RequestToolApproval {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            approval_id: approval_id.clone(),
        },
        Vec::new(),
    );
    commit_action(
        journal,
        &format!("mcp-{label}-approval-resolve"),
        ReducerAction::ResolveToolApproval {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            approval_id: approval_id.clone(),
            decision: ApprovalDecision::AllowOnce,
            rejection_note: None,
        },
        vec![SemanticLedgerEntry::ApprovalResolved {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            approval_id,
            decision: ApprovalDecision::AllowOnce,
            rejection_note: None,
        }],
    );
    commit_action(
        journal,
        &format!("mcp-{label}-prepare"),
        ReducerAction::PrepareToolEffect {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            effect_id: effect_id.clone(),
        },
        Vec::new(),
    );
    commit_action(
        journal,
        &format!("mcp-{label}-start"),
        ReducerAction::StartToolEffect {
            attempt_id: attempt_id.clone(),
            tool_call_id,
            intent_digest: intent.digest().clone(),
            effect_id,
        },
        Vec::new(),
    );
    (turn_id, attempt_id, intent)
}

fn commit_mcp_result(
    journal: &mut SqliteRuntimeJournal,
    store: &ToolOutputStore,
    label: &str,
    text: &str,
    outcome: EffectOutcome,
    sensitivity: ToolResultSensitivity,
) -> (ModelAttemptId, EffectId, McpResultReference) {
    let (turn_id, attempt_id, intent) = prepare_mcp_effect(journal, label);
    let reference = store
        .publish_mcp_result(text, mcp_result_metadata(label), sensitivity)
        .unwrap();
    let effect_id = intent.effects()[0].effect_id().clone();
    commit_action(
        journal,
        &format!("mcp-{label}-result"),
        ReducerAction::RecordToolEffectOutcome {
            attempt_id: attempt_id.clone(),
            tool_call_id: intent.tool_call_id().clone(),
            intent_digest: intent.digest().clone(),
            effect_id: effect_id.clone(),
            outcome,
            result: Some(mcp_result(reference.clone(), sensitivity)),
        },
        Vec::new(),
    );
    commit_canonical_tool_outcome(
        journal,
        turn_id,
        attempt_id.clone(),
        &intent,
        &format!("mcp-{label}-outcome"),
    );
    commit_action(
        journal,
        &format!("mcp-{label}-finish"),
        ReducerAction::FailTurn { reason: None },
        Vec::new(),
    );
    (attempt_id, effect_id, reference)
}

#[test]
fn mcp_result_reopens_failed_sensitive_and_shared_content_with_utf8_pages() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("mcp-results.db");
    let cas_root = directory.path().join("cas");
    let session_id = id("mcp-results", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let store = journal.tool_output_store(&cas_root).unwrap();
    let text = format!("{}雪🙂tail", "x".repeat(70_000));
    let applied = commit_mcp_result(
        &mut journal,
        &store,
        "applied",
        &text,
        EffectOutcome::Applied,
        ToolResultSensitivity::Public,
    );
    let failed = commit_mcp_result(
        &mut journal,
        &store,
        "failed",
        &text,
        EffectOutcome::Failed,
        ToolResultSensitivity::Sensitive,
    );
    let structured_text = format!(r#"{{"value":"{}","tail":"雪"}}"#, "j".repeat(70_000));
    let structured = commit_mcp_result(
        &mut journal,
        &store,
        "structured",
        &structured_text,
        EffectOutcome::Applied,
        ToolResultSensitivity::Workspace,
    );
    assert_ne!(applied.0, failed.0);
    assert_ne!(applied.1, failed.1);
    assert_eq!(applied.2.digest, failed.2.digest);
    assert_ne!(applied.2.source, failed.2.source);
    let report = journal.startup_recovery_report(&cas_root).unwrap();
    assert!(
        !report
            .orphan_blobs
            .iter()
            .any(|entry| entry.digest_sha256 == applied.2.digest)
    );
    drop(journal);

    let reopened = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
    let store = reopened.tool_output_store(&cas_root).unwrap();
    let first = store
        .read_mcp_result(&applied.0, &applied.1, 0, 49_152)
        .unwrap();
    assert_eq!(first.text.len(), 49_152);
    assert_eq!(first.next_offset, Some(49_152));
    assert_eq!(first.sensitivity, ToolResultSensitivity::Public);
    let failed_page = store
        .read_mcp_result(&failed.0, &failed.1, 70_000, 4)
        .unwrap();
    assert_eq!(failed_page.reference, failed.2);
    assert_eq!(failed_page.sensitivity, ToolResultSensitivity::Sensitive);
    assert_eq!(failed_page.text, "雪");
    assert_eq!(failed_page.offset, 70_000);
    assert_eq!(failed_page.next_offset, Some(70_003));
    assert_eq!(
        store
            .read_mcp_result(&failed.0, &failed.1, 70_003, 4)
            .unwrap()
            .text,
        "🙂"
    );
    assert!(matches!(
        store.read_mcp_result(&failed.0, &failed.1, 70_001, 4),
        Err(SqliteJournalError::McpResultInvalidByteOffset { .. })
    ));
    assert!(matches!(
        store.read_mcp_result(&failed.0, &failed.1, failed.2.size_bytes + 1, 4),
        Err(SqliteJournalError::McpResultRangeOutOfBounds { .. })
    ));
    for invalid in [3, 49_153] {
        assert!(matches!(
            store.read_mcp_result(&failed.0, &failed.1, 0, invalid),
            Err(SqliteJournalError::McpResultPageSizeInvalid { .. })
        ));
    }
    let end = store
        .read_mcp_result(&failed.0, &failed.1, failed.2.size_bytes, 4)
        .unwrap();
    assert!(end.text.is_empty());
    assert_eq!(end.next_offset, None);
    let structured_offset = structured_text.find('雪').unwrap() as u64;
    let structured_page = store
        .read_mcp_result(&structured.0, &structured.1, structured_offset, 4)
        .unwrap();
    assert_eq!(structured_page.reference, structured.2);
    assert_eq!(
        structured_page.reference.source.representation,
        McpResultRepresentation::StructuredJson
    );
    assert_eq!(structured_page.text, "雪\"");
    let sibling =
        SqliteRuntimeJournal::create_in_database(&database, id("mcp-unrelated", SessionId::new))
            .unwrap();
    assert!(matches!(
        sibling
            .tool_output_store(&cas_root)
            .unwrap()
            .read_mcp_result(&failed.0, &failed.1, 0, 4),
        Err(SqliteJournalError::McpResultNotFound { .. })
    ));
    drop(sibling);
    drop(reopened);

    let backup = directory.path().join("mcp-backup.db");
    codepursuit_storage::backup_database(&database, &backup).unwrap();
    assert_eq!(
        codepursuit_storage::validate_database_backup(&backup, &cas_root)
            .unwrap()
            .blobs,
        2
    );
    let restored = SqliteRuntimeJournal::open(&backup, session_id).unwrap();
    let restored_page = restored
        .tool_output_store(&cas_root)
        .unwrap()
        .read_mcp_result(&failed.0, &failed.1, 70_000, 4)
        .unwrap();
    assert_eq!(restored_page.sensitivity, ToolResultSensitivity::Sensitive);
    assert_eq!(restored_page.text, "雪");
    drop(restored);

    let raw = Connection::open(&database).unwrap();
    raw.execute(
        "UPDATE mcp_result_artifacts SET sensitivity = 'public' WHERE attempt_id = ?1",
        [failed.0.as_str()],
    )
    .unwrap();
    assert!(codepursuit_storage::validate_database_backup(&database, &cas_root).is_err());
    raw.execute(
        "UPDATE mcp_result_artifacts SET sensitivity = 'sensitive' WHERE attempt_id = ?1",
        [failed.0.as_str()],
    )
    .unwrap();
    drop(raw);
    std::fs::remove_file(cas_root.join("objects").join(&failed.2.digest)).unwrap();
    assert!(codepursuit_storage::validate_database_backup(&database, &cas_root).is_err());
    let cold = SqliteRuntimeJournal::open(&database, id("mcp-results", SessionId::new))
        .unwrap()
        .tool_output_store(&cas_root)
        .unwrap();
    assert!(matches!(
        cold.read_mcp_result(&failed.0, &failed.1, 0, 4),
        Err(SqliteJournalError::Cas { .. })
    ));
}

#[test]
fn mcp_result_branch_reads_only_checkpoint_prefix() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("mcp-fork.db");
    let cas_root = directory.path().join("cas");
    let mut parent =
        SqliteRuntimeJournal::create(&database, id("mcp-parent", SessionId::new)).unwrap();
    parent.bind_cas_root(&cas_root).unwrap();
    parent.bind_session_descriptor(&descriptor()).unwrap();
    parent
        .bind_workspace_root(&WorkspaceRootBindingV1::new(
            id("tool-output-workspace", WorkspaceId::new),
            PlatformFileIdentityV1::new(vec![9, 4, 1]).unwrap(),
        ))
        .unwrap();
    let store = parent.tool_output_store(&cas_root).unwrap();
    let text = format!("{}tail", "x".repeat(70_000));
    let first = commit_mcp_result(
        &mut parent,
        &store,
        "fork-first",
        &text,
        EffectOutcome::Applied,
        ToolResultSensitivity::Workspace,
    );
    let second = commit_mcp_result(
        &mut parent,
        &store,
        "fork-second",
        &text,
        EffectOutcome::Failed,
        ToolResultSensitivity::Sensitive,
    );
    let child_id = id("mcp-child", SessionId::new);
    parent
        .fork_current(child_id.clone(), parent.projection().revision())
        .unwrap();
    let mut child = SqliteRuntimeJournal::open(&database, child_id.clone()).unwrap();
    let inherited = child.tool_output_store(&cas_root).unwrap();
    assert_eq!(
        inherited
            .read_mcp_result(&second.0, &second.1, 70_000, 4)
            .unwrap()
            .sensitivity,
        ToolResultSensitivity::Sensitive
    );
    let later = commit_mcp_result(
        &mut parent,
        &store,
        "fork-later",
        &text,
        EffectOutcome::Applied,
        ToolResultSensitivity::Workspace,
    );
    assert!(matches!(
        inherited.read_mcp_result(&later.0, &later.1, 0, 4),
        Err(SqliteJournalError::McpResultNotFound { .. })
    ));
    let prefix_id = id("mcp-prefix", SessionId::new);
    let request = child.fork_requests()[1].clone();
    child
        .fork_before_request(prefix_id.clone(), &request)
        .unwrap();
    drop(child);
    let prefix = SqliteRuntimeJournal::open(&database, prefix_id).unwrap();
    let prefix_store = prefix.tool_output_store(&cas_root).unwrap();
    assert_eq!(
        prefix_store
            .read_mcp_result(&first.0, &first.1, 70_000, 4)
            .unwrap()
            .text,
        "tail"
    );
    assert!(matches!(
        prefix_store.read_mcp_result(&second.0, &second.1, 0, 4),
        Err(SqliteJournalError::McpResultNotFound { .. })
    ));
    drop(prefix);
    drop(parent);
    codepursuit_storage::validate_database_backup(&database, &cas_root).unwrap();

    let scope = SqliteRuntimeJournal::delete_scope(&database, &child_id).unwrap();
    let preview = SqliteRuntimeJournal::preview_session_delete(scope, &[]).unwrap();
    let pending = SqliteRuntimeJournal::apply_session_delete(
        &database,
        &child_id,
        &preview.children,
        &preview.scope_token,
        false,
    )
    .unwrap();
    assert!(matches!(
        inherited.read_mcp_result(&second.0, &second.1, 0, 4),
        Err(SqliteJournalError::McpResultNotFound { .. })
    ));
    SqliteRuntimeJournal::retry_session_delete_cas(&database, &cas_root, &pending.operation_id)
        .unwrap();
    SqliteRuntimeJournal::finish_pending_session_delete(&database, &pending.operation_id).unwrap();
}

#[test]
fn mcp_result_delete_retains_blob_for_other_effect_owner() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("mcp-delete.db");
    let cas_root = directory.path().join("cas");
    let target_id = id("mcp-delete-target", SessionId::new);
    let survivor_id = id("mcp-delete-survivor", SessionId::new);
    let text = format!("{}tail", "x".repeat(70_000));
    let mut target = SqliteRuntimeJournal::create(&database, target_id.clone()).unwrap();
    target.bind_cas_root(&cas_root).unwrap();
    let stale = target.tool_output_store(&cas_root).unwrap();
    let target_result = commit_mcp_result(
        &mut target,
        &stale,
        "delete-target",
        &text,
        EffectOutcome::Applied,
        ToolResultSensitivity::Workspace,
    );
    stale
        .read_mcp_result(&target_result.0, &target_result.1, 0, 4)
        .unwrap();
    drop(target);

    let mut survivor =
        SqliteRuntimeJournal::create_in_database(&database, survivor_id.clone()).unwrap();
    let survivor_store = survivor.tool_output_store(&cas_root).unwrap();
    let survivor_result = commit_mcp_result(
        &mut survivor,
        &survivor_store,
        "delete-survivor",
        &text,
        EffectOutcome::Failed,
        ToolResultSensitivity::Sensitive,
    );
    assert_eq!(target_result.2.digest, survivor_result.2.digest);
    drop(survivor);

    let scope = SqliteRuntimeJournal::delete_scope(&database, &target_id).unwrap();
    assert_eq!(scope.record_counts.get("mcp_result_artifacts"), Some(&1));
    assert!(scope.reclaimable_blobs.is_empty());
    let preview = SqliteRuntimeJournal::preview_session_delete(scope, &[]).unwrap();
    let pending = SqliteRuntimeJournal::apply_session_delete(
        &database,
        &target_id,
        &preview.children,
        &preview.scope_token,
        true,
    )
    .unwrap();
    assert!(matches!(
        stale.read_mcp_result(&target_result.0, &target_result.1, 0, 4),
        Err(SqliteJournalError::McpResultNotFound { .. })
    ));
    SqliteRuntimeJournal::retry_session_delete_cas(&database, &cas_root, &pending.operation_id)
        .unwrap();
    SqliteRuntimeJournal::finish_pending_session_delete(&database, &pending.operation_id).unwrap();
    let page = survivor_store
        .read_mcp_result(&survivor_result.0, &survivor_result.1, 70_000, 4)
        .unwrap();
    assert_eq!(page.text, "tail");
    assert_eq!(page.sensitivity, ToolResultSensitivity::Sensitive);
    codepursuit_storage::validate_database_backup(&database, &cas_root).unwrap();

    let scope = SqliteRuntimeJournal::delete_scope(&database, &survivor_id).unwrap();
    assert_eq!(scope.reclaimable_blobs.len(), 1);
    let preview = SqliteRuntimeJournal::preview_session_delete(scope, &[]).unwrap();
    let pending = SqliteRuntimeJournal::apply_session_delete(
        &database,
        &survivor_id,
        &preview.children,
        &preview.scope_token,
        true,
    )
    .unwrap();
    SqliteRuntimeJournal::retry_session_delete_cas(&database, &cas_root, &pending.operation_id)
        .unwrap();
    assert!(
        !cas_root
            .join("objects")
            .join(&survivor_result.2.digest)
            .exists()
    );
    SqliteRuntimeJournal::finish_pending_session_delete(&database, &pending.operation_id).unwrap();
}

#[test]
fn mcp_result_commit_failure_leaves_no_owner_and_unknown_cannot_claim_it() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("mcp-orphan.db");
    let cas_root = directory.path().join("cas");
    let session_id = id("mcp-orphan", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let store = journal.tool_output_store(&cas_root).unwrap();
    let (_, attempt_id, intent) = prepare_mcp_effect(&mut journal, "orphan");
    let reference = store
        .publish_mcp_result(
            &"orphan".repeat(12_000),
            mcp_result_metadata("orphan"),
            ToolResultSensitivity::Workspace,
        )
        .unwrap();
    let action = |outcome| ReducerAction::RecordToolEffectOutcome {
        attempt_id: attempt_id.clone(),
        tool_call_id: intent.tool_call_id().clone(),
        intent_digest: intent.digest().clone(),
        effect_id: intent.effects()[0].effect_id().clone(),
        outcome,
        result: Some(mcp_result(
            reference.clone(),
            ToolResultSensitivity::Workspace,
        )),
    };
    let revision = journal.projection().revision();
    let unknown = reduce(
        journal.projection(),
        ReducerCommand {
            expected_revision: revision,
            action: action(EffectOutcome::OutcomeUnknown),
        },
    )
    .unwrap();
    assert!(matches!(
        journal.commit(
            id("mcp-unknown-result", CommandId::new),
            revision,
            unknown,
            Vec::new()
        ),
        Err(SqliteJournalError::McpResultReferenceInvalid { .. })
    ));
    assert_eq!(journal.projection().revision(), revision);
    let reduction = reduce(
        journal.projection(),
        ReducerCommand {
            expected_revision: revision,
            action: action(EffectOutcome::Applied),
        },
    )
    .unwrap();
    journal.set_commit_observer(|stage| {
        if stage == SqliteCommitStage::BeforeCommit {
            panic!("test MCP result commit failpoint");
        }
    });
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            let _ = journal.commit(
                id("mcp-orphan-result", CommandId::new),
                revision,
                reduction,
                Vec::new(),
            );
        }))
        .is_err()
    );
    drop(journal);
    let reopened = SqliteRuntimeJournal::open(&database, session_id).unwrap();
    assert!(
        reopened
            .startup_recovery_report(&cas_root)
            .unwrap()
            .orphan_blobs
            .iter()
            .any(|entry| entry.digest_sha256 == reference.digest)
    );
    assert!(matches!(
        reopened
            .tool_output_store(&cas_root)
            .unwrap()
            .read_mcp_result(&attempt_id, intent.effects()[0].effect_id(), 0, 4),
        Err(SqliteJournalError::McpResultNotFound { .. })
    ));
}

fn record_research_effect(
    journal: &mut SqliteRuntimeJournal,
    label: &str,
    attempt_id: &ModelAttemptId,
    intent: &ToolIntent,
    outcome: EffectOutcome,
    result: ToolResult,
) {
    let effect_id = intent.effects()[0].effect_id().clone();
    commit_action(
        journal,
        &format!("research-{label}-start-effect"),
        ReducerAction::StartToolEffect {
            attempt_id: attempt_id.clone(),
            tool_call_id: intent.tool_call_id().clone(),
            intent_digest: intent.digest().clone(),
            effect_id: effect_id.clone(),
        },
        Vec::new(),
    );
    commit_action(
        journal,
        &format!("research-{label}-effect-result"),
        ReducerAction::RecordToolEffectOutcome {
            attempt_id: attempt_id.clone(),
            tool_call_id: intent.tool_call_id().clone(),
            intent_digest: intent.digest().clone(),
            effect_id,
            outcome,
            result: Some(result),
        },
        Vec::new(),
    );
}

fn finish_research_effect(
    journal: &mut SqliteRuntimeJournal,
    label: &str,
    turn_id: TurnId,
    attempt_id: &ModelAttemptId,
    intent: &ToolIntent,
) {
    commit_canonical_tool_outcome(
        journal,
        turn_id,
        attempt_id.clone(),
        intent,
        &format!("research-{label}-commit-outcome"),
    );
    commit_action(
        journal,
        &format!("research-{label}-end-turn"),
        ReducerAction::FailTurn { reason: None },
        Vec::new(),
    );
}

fn research_test_result(value: &str) -> ToolResult {
    ToolResult::json(
        value,
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::UntrustedExternal,
    )
    .unwrap()
}

#[test]
fn research_invocation_reader_binds_attempt_outcome_session_and_background_task() {
    use codepursuit_storage::{BackgroundResearchTaskSpec, BackgroundResearchTaskState};

    let directory = TempDir::new().unwrap();
    let database = directory.path().join("research-parent.db");
    let cas_root = directory.path().join("cas");
    let session = id("research-parent", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session.clone()).unwrap();
    journal.bind_session_descriptor(&descriptor()).unwrap();
    journal
        .bind_workspace_root(&WorkspaceRootBindingV1::new(
            id("tool-output-workspace", WorkspaceId::new),
            PlatformFileIdentityV1::new(vec![5, 6, 7]).unwrap(),
        ))
        .unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let store = journal.tool_output_store(&cas_root).unwrap();
    let (turn_a, attempt_a, intent_a) = prepare_named_test_effect(
        &mut journal,
        "research-a",
        "agent.research",
        r#"{"task":"A"}"#,
    );
    let effect = intent_a.effects()[0].effect_id().clone();
    let result_a = research_test_result(r#"{"session_id":"research-A","summary":"A"}"#);
    record_research_effect(
        &mut journal,
        "a",
        &attempt_a,
        &intent_a,
        EffectOutcome::Applied,
        result_a.clone(),
    );
    assert!(
        matches!(store.read_research_invocation(&attempt_a, &effect),
        Err(SqliteJournalError::ResearchInvocationUnavailable { detail }) if detail.contains("committed outcome"))
    );
    finish_research_effect(&mut journal, "a", turn_a.clone(), &attempt_a, &intent_a);

    let (turn_b, attempt_b, intent_b) = prepare_named_test_effect(
        &mut journal,
        "research-b",
        "agent.research",
        r#"{"task":"B"}"#,
    );
    assert_eq!(intent_b.effects()[0].effect_id(), &effect);
    let result_b = research_test_result(r#"{"session_id":"research-B","summary":"B"}"#);
    record_research_effect(
        &mut journal,
        "b",
        &attempt_b,
        &intent_b,
        EffectOutcome::Applied,
        result_b.clone(),
    );
    finish_research_effect(&mut journal, "b", turn_b.clone(), &attempt_b, &intent_b);
    let a = store.read_research_invocation(&attempt_a, &effect).unwrap();
    let b = store.read_research_invocation(&attempt_b, &effect).unwrap();
    assert_eq!(
        (a.parent_session_id, a.parent_turn_id, a.intent, a.result),
        (session.clone(), turn_a, intent_a, result_a)
    );
    assert_eq!(
        (b.parent_turn_id, b.intent, b.result),
        (turn_b, intent_b, result_b)
    );
    assert!(matches!(
        store.read_research_invocation(&id("missing-attempt", ModelAttemptId::new), &effect),
        Err(SqliteJournalError::ResearchInvocationUnavailable { .. })
    ));
    assert!(matches!(
        store.read_research_invocation(&attempt_a, &id("missing-effect", EffectId::new)),
        Err(SqliteJournalError::ResearchInvocationUnavailable { .. })
    ));

    let checkpoint = journal
        .create_checkpoint(
            id("research-reader-fork", CheckpointId::new),
            journal.projection().revision(),
        )
        .unwrap();
    let fork = SqliteRuntimeJournal::fork_from_checkpoint(
        &database,
        checkpoint.checkpoint_id().clone(),
        id("research-fork", SessionId::new),
    )
    .unwrap();
    assert!(matches!(
        fork.tool_output_store(&cas_root)
            .unwrap()
            .read_research_invocation(&attempt_a, &effect),
        Err(SqliteJournalError::ResearchInvocationUnavailable { .. })
    ));
    let foreign =
        SqliteRuntimeJournal::create_in_database(&database, id("research-foreign", SessionId::new))
            .unwrap();
    assert!(matches!(
        foreign
            .tool_output_store(&cas_root)
            .unwrap()
            .read_research_invocation(&attempt_a, &effect),
        Err(SqliteJournalError::ResearchInvocationUnavailable { .. })
    ));

    let (turn_c, attempt_c, intent_c) = prepare_named_test_effect(
        &mut journal,
        "research-c",
        "agent.research",
        r#"{"task":"C","background":true}"#,
    );
    let task = BackgroundResearchTaskSpec {
        task_id: "task-c".to_owned(),
        child_session_id: "research-C".to_owned(),
        turn_id: turn_c.as_str().to_owned(),
        attempt_id: attempt_c.as_str().to_owned(),
        tool_call_id: intent_c.tool_call_id().as_str().to_owned(),
        effect_id: effect.as_str().to_owned(),
        intent_digest: intent_c.digest().as_str().to_owned(),
        objective: "C".to_owned(),
        model: "fixture".to_owned(),
        effort: None,
    };
    journal.prepare_background_research_task(&task).unwrap();
    let accepted = research_test_result(
        r#"{"state":"accepted","task_id":"task-c","session_id":"research-C"}"#,
    );
    record_research_effect(
        &mut journal,
        "c",
        &attempt_c,
        &intent_c,
        EffectOutcome::Applied,
        accepted,
    );
    finish_research_effect(&mut journal, "c", turn_c, &attempt_c, &intent_c);
    assert!(
        matches!(store.read_research_invocation(&attempt_c, &effect),
        Err(SqliteJournalError::ResearchInvocationUnavailable { detail }) if detail.contains("Running"))
    );
    journal
        .record_background_research_task_terminal(
            "task-c",
            BackgroundResearchTaskState::Completed,
            r#"{"summary":"done"}"#,
        )
        .unwrap();
    assert_eq!(
        store
            .read_research_invocation(&attempt_c, &effect)
            .unwrap()
            .background_task
            .unwrap()
            .task_id,
        "task-c"
    );

    let (turn_d, attempt_d, intent_d) = prepare_named_test_effect(
        &mut journal,
        "research-d",
        "another.tool",
        r#"{"task":"D"}"#,
    );
    record_research_effect(
        &mut journal,
        "d",
        &attempt_d,
        &intent_d,
        EffectOutcome::Applied,
        research_test_result(r#"{"session_id":"research-D"}"#),
    );
    finish_research_effect(&mut journal, "d", turn_d, &attempt_d, &intent_d);
    assert!(
        matches!(store.read_research_invocation(&attempt_d, &effect),
        Err(SqliteJournalError::ResearchInvocationUnavailable { detail }) if detail.contains("different tool"))
    );

    let (turn_e, attempt_e, intent_e) = prepare_named_test_effect(
        &mut journal,
        "research-e",
        "agent.research",
        r#"{"task":"E"}"#,
    );
    record_research_effect(
        &mut journal,
        "e",
        &attempt_e,
        &intent_e,
        EffectOutcome::Failed,
        research_test_result(r#"{"error":"failed"}"#),
    );
    finish_research_effect(&mut journal, "e", turn_e, &attempt_e, &intent_e);
    assert!(
        matches!(store.read_research_invocation(&attempt_e, &effect),
        Err(SqliteJournalError::ResearchInvocationUnavailable { detail }) if detail.contains("Failed"))
    );
}

#[test]
fn coding_invocation_reader_requires_original_committed_coding_outcome() {
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("coding-parent.db");
    let cas_root = directory.path().join("cas");
    let session = id("coding-parent", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session.clone()).unwrap();
    journal.bind_session_descriptor(&descriptor()).unwrap();
    journal
        .bind_workspace_root(&WorkspaceRootBindingV1::new(
            id("tool-output-workspace", WorkspaceId::new),
            PlatformFileIdentityV1::new(vec![5, 6, 7]).unwrap(),
        ))
        .unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let store = journal.tool_output_store(&cas_root).unwrap();
    let mut first_attempt = None;
    for (label, outcome) in [
        ("coding-applied", EffectOutcome::Applied),
        ("coding-failed", EffectOutcome::Failed),
        ("coding-cancelled", EffectOutcome::Cancelled),
    ] {
        let (turn, attempt, intent) =
            prepare_named_test_effect(&mut journal, label, "agent.coding", r#"{"task":"x"}"#);
        let effect = intent.effects()[0].effect_id().clone();
        let result = research_test_result(&format!(r#"{{"session_id":"{label}"}}"#));
        record_research_effect(
            &mut journal,
            label,
            &attempt,
            &intent,
            outcome,
            result.clone(),
        );
        assert!(matches!(
            store.read_coding_invocation(&attempt, &effect),
            Err(SqliteJournalError::CodingInvocationUnavailable { detail }) if detail.contains("committed")
        ));
        finish_research_effect(&mut journal, label, turn.clone(), &attempt, &intent);
        let actual = store.read_coding_invocation(&attempt, &effect).unwrap();
        assert_eq!(actual.parent_session_id, session);
        assert_eq!(actual.parent_turn_id, turn);
        assert_eq!(actual.intent, intent);
        assert_eq!(actual.result, result);
        assert_eq!(actual.outcome, outcome);
        if first_attempt.is_none() {
            first_attempt = Some(attempt);
        }
    }
    let first_attempt = first_attempt.unwrap();
    let effect = id("tool-output-effect", EffectId::new);
    let fork = SqliteRuntimeJournal::create_in_database(
        &database,
        id("coding-other-session", SessionId::new),
    )
    .unwrap();
    assert!(matches!(
        fork.tool_output_store(&cas_root)
            .unwrap()
            .read_coding_invocation(&first_attempt, &effect),
        Err(SqliteJournalError::CodingInvocationUnavailable { .. })
    ));
    let (turn, attempt, intent) = prepare_named_test_effect(
        &mut journal,
        "coding-wrong-operation",
        "agent.research",
        "{}",
    );
    record_research_effect(
        &mut journal,
        "coding-wrong-operation",
        &attempt,
        &intent,
        EffectOutcome::Applied,
        research_test_result("{}"),
    );
    finish_research_effect(
        &mut journal,
        "coding-wrong-operation",
        turn,
        &attempt,
        &intent,
    );
    assert!(matches!(
        store.read_coding_invocation(&attempt, &effect),
        Err(SqliteJournalError::CodingInvocationUnavailable { detail }) if detail.contains("different tool")
    ));
}

fn coding_check_request<'a>(
    session: &'a SessionId,
    start: &'a CommandId,
    turn: &'a TurnId,
    attempt: &'a ModelAttemptId,
    effect: &'a EffectId,
    observed_end_sequence: EventSequence,
) -> codepursuit_storage::CodingCheckOutputRequest<'a> {
    codepursuit_storage::CodingCheckOutputRequest {
        child_session: session,
        start_command: start,
        expected_turn: turn,
        attempt_id: attempt,
        effect_id: effect,
        stream: ToolOutputStream::Stderr,
        offset: 0,
        max_bytes: 4,
        observed_end_sequence,
    }
}

#[test]
fn coding_check_output_reads_original_turn_pages_and_checks_boundaries() {
    use codepursuit_storage::{backup_database, read_coding_check_output};

    let directory = TempDir::new().unwrap();
    let database = directory.path().join("coding-child.db");
    let cas_root = directory.path().join("cas");
    let session = id("coding-child", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session.clone()).unwrap();
    let child_descriptor = descriptor();
    journal.bind_session_descriptor(&child_descriptor).unwrap();
    journal
        .bind_workspace_root(&WorkspaceRootBindingV1::new(
            id("tool-output-workspace", WorkspaceId::new),
            PlatformFileIdentityV1::new(vec![5, 6, 7]).unwrap(),
        ))
        .unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let store = journal.tool_output_store(&cas_root).unwrap();
    let (turn_a, attempt_a, intent_a) =
        prepare_named_test_effect(&mut journal, "check-a", "verification.run", "{}");
    let start_a = id("tool-output-check-a-start-turn", CommandId::new);
    let effect = intent_a.effects()[0].effect_id().clone();
    let reference = store
        .publish(ToolOutputStream::Stderr, b"alpha-output", 5, 2)
        .unwrap();
    let stdout_reference = store
        .publish(ToolOutputStream::Stdout, b"okay", 4, 0)
        .unwrap();
    let result = ToolResult::json(
        r#"{"stdout_capture_end":"eof","stderr_capture_end":"drain_deadline"}"#,
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::UntrustedExternal,
    )
    .unwrap()
    .with_output_references(vec![reference, stdout_reference])
    .unwrap();
    record_research_effect(
        &mut journal,
        "check-a",
        &attempt_a,
        &intent_a,
        EffectOutcome::Failed,
        result,
    );
    let observed_a = journal.last_event_sequence();
    let request_a =
        || coding_check_request(&session, &start_a, &turn_a, &attempt_a, &effect, observed_a);
    let first = read_coding_check_output(&database, &cas_root, request_a()).unwrap();
    let mut before_check = request_a();
    before_check.observed_end_sequence = EventSequence(observed_a.0 - 1);
    assert!(matches!(
        read_coding_check_output(&database, &cas_root, before_check),
        Err(SqliteJournalError::CodingCheckOutputUnavailable { detail }) if detail.contains("observed range")
    ));
    finish_research_effect(
        &mut journal,
        "check-a",
        turn_a.clone(),
        &attempt_a,
        &intent_a,
    );
    assert_eq!(
        read_coding_check_output(&database, &cas_root, request_a()).unwrap(),
        first
    );
    assert_eq!(first.descriptor, child_descriptor);
    assert_eq!(first.intent, intent_a);
    assert_eq!(first.outcome, EffectOutcome::Failed);
    assert_eq!(first.capture_end.as_deref(), Some("drain_deadline"));
    assert_eq!(first.page.bytes, b"alph");
    assert_eq!(
        (
            first.page.stored_bytes,
            first.page.head_bytes,
            first.page.unavailable_bytes
        ),
        (12, 5, 2)
    );
    assert_eq!(first.page.next_offset, Some(4));
    let mut middle_request = request_a();
    middle_request.offset = 4;
    let middle = read_coding_check_output(&database, &cas_root, middle_request).unwrap();
    assert_eq!(middle.page.bytes, b"a-ou");
    assert_eq!(middle.page.next_offset, Some(8));
    let mut stdout_request = request_a();
    stdout_request.stream = ToolOutputStream::Stdout;
    let stdout = read_coding_check_output(&database, &cas_root, stdout_request).unwrap();
    assert_eq!(stdout.capture_end.as_deref(), Some("eof"));
    assert_eq!(stdout.page.bytes, b"okay");
    let (turn_b, attempt_b, intent_b) =
        prepare_named_test_effect(&mut journal, "check-b", "verification.run", "{}");
    let start_b = id("tool-output-check-b-start-turn", CommandId::new);
    assert_eq!(intent_b.effects()[0].effect_id(), &effect);
    let reference_b = store
        .publish(ToolOutputStream::Stderr, b"beta", 4, 0)
        .unwrap();
    let result_b = research_test_result("{}")
        .with_output_references(vec![reference_b])
        .unwrap();
    record_research_effect(
        &mut journal,
        "check-b",
        &attempt_b,
        &intent_b,
        EffectOutcome::Cancelled,
        result_b,
    );
    finish_research_effect(
        &mut journal,
        "check-b",
        turn_b.clone(),
        &attempt_b,
        &intent_b,
    );
    let observed_b = journal.last_event_sequence();
    let request_b =
        || coding_check_request(&session, &start_b, &turn_b, &attempt_b, &effect, observed_b);
    let second = read_coding_check_output(&database, &cas_root, request_b()).unwrap();
    assert_eq!(second.outcome, EffectOutcome::Cancelled);
    assert_eq!(second.capture_end, None);
    assert_eq!(second.page.bytes, b"beta");
    assert_eq!(second.page.next_offset, None);
    assert_eq!(
        read_coding_check_output(&database, &cas_root, request_a()).unwrap(),
        first
    );
    assert!(matches!(
        read_coding_check_output(
            &database,
            &cas_root,
            coding_check_request(&session, &start_a, &turn_a, &attempt_b, &effect, observed_a)
        ),
        Err(SqliteJournalError::CodingCheckOutputUnavailable { detail }) if detail.contains("observed range")
    ));
    assert!(
        read_coding_check_output(
            &database,
            &cas_root,
            coding_check_request(&session, &start_a, &turn_a, &attempt_b, &effect, observed_b)
        )
        .is_err()
    );
    assert!(
        read_coding_check_output(
            &database,
            &cas_root,
            coding_check_request(&session, &start_b, &turn_a, &attempt_a, &effect, observed_b)
        )
        .is_err()
    );

    let backup = directory.path().join("backup.db");
    backup_database(&database, &backup).unwrap();
    assert_eq!(
        read_coding_check_output(&backup, &cas_root, request_a()).unwrap(),
        first
    );
    let connection = Connection::open(&backup).unwrap();
    // Keep B's genuine start/terminal, but put its attempt's events under A's
    // turn ID: the A terminal must still exclude the later check.
    connection.execute(
        "UPDATE execution_events SET turn_id = ?1 WHERE session_id = ?2 AND json_extract(payload_json, '$.payload.attempt_id') = ?3",
        rusqlite::params![turn_a.as_str(), session.as_str(), attempt_b.as_str()],
    ).unwrap();
    assert!(matches!(read_coding_check_output(&backup, &cas_root,
        coding_check_request(&session, &start_a, &turn_a, &attempt_b, &effect, observed_b)),
        Err(SqliteJournalError::CodingCheckOutputUnavailable { detail }) if detail.contains("Turn's end")));
    // With A's terminal absent, B's actual start still limits A's Turn.
    connection
        .execute(
            "DELETE FROM execution_events WHERE session_id = ?1 AND command_id = ?2",
            rusqlite::params![session.as_str(), "research-check-a-end-turn"],
        )
        .unwrap();
    assert!(matches!(read_coding_check_output(&backup, &cas_root,
        coding_check_request(&session, &start_a, &turn_a, &attempt_b, &effect, observed_b)),
        Err(SqliteJournalError::CodingCheckOutputUnavailable { detail }) if detail.contains("Turn's end")));
    connection.execute(
        "UPDATE execution_events SET turn_id = ?1 WHERE session_id = ?2 AND json_extract(payload_json, '$.payload.attempt_id') = ?3",
        rusqlite::params![turn_b.as_str(), session.as_str(), attempt_a.as_str()],
    ).unwrap();
    assert!(matches!(read_coding_check_output(&backup, &cas_root,
        coding_check_request(&session, &start_b, &turn_b, &attempt_a, &effect, observed_b)),
        Err(SqliteJournalError::CodingCheckOutputUnavailable { detail }) if detail.contains("Turn's start")));
    drop(connection);

    let ownership = directory.path().join("ownership.db");
    backup_database(&database, &ownership).unwrap();
    let ownership_connection = Connection::open(&ownership).unwrap();
    ownership_connection.execute(
        "UPDATE tool_output_artifacts SET recorded_event_sequence = recorded_event_sequence - 1 WHERE session_id = ?1 AND attempt_id = ?2",
        rusqlite::params![session.as_str(), attempt_a.as_str()],
    ).unwrap();
    assert!(matches!(
        read_coding_check_output(&ownership, &cas_root, request_a()),
        Err(SqliteJournalError::ToolOutputReferenceInvalid { detail }) if detail.contains("owning effect row")
    ));
    ownership_connection.execute(
        "UPDATE tool_output_artifacts SET recorded_event_sequence = ?1 WHERE session_id = ?2 AND attempt_id = ?3",
        rusqlite::params![i64::try_from(observed_b.0).unwrap(), session.as_str(), attempt_a.as_str()],
    ).unwrap();
    assert!(matches!(
        read_coding_check_output(&ownership, &cas_root, request_a()),
        Err(SqliteJournalError::ToolOutputNotFound { .. })
    ));
    drop(ownership_connection);
    let missing_cas = directory.path().join("missing-cas");
    assert!(read_coding_check_output(&database, &missing_cas, request_a()).is_err());
    assert!(!missing_cas.exists());
    drop(store);
    drop(journal);
    std::fs::remove_file(&database).unwrap();
    assert!(matches!(
        read_coding_check_output(&database, &cas_root, request_a()),
        Err(SqliteJournalError::DatabaseNotFound { .. })
    ));
    assert!(!database.exists());
}

#[test]
fn coding_check_output_rejects_missing_sensitive_wrong_operation_and_unknown() {
    use codepursuit_storage::read_coding_check_output;

    let directory = TempDir::new().unwrap();
    let database = directory.path().join("coding-checks.db");
    let cas_root = directory.path().join("cas");
    let session = id("coding-checks", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session.clone()).unwrap();
    journal.bind_session_descriptor(&descriptor()).unwrap();
    journal
        .bind_workspace_root(&WorkspaceRootBindingV1::new(
            id("tool-output-workspace", WorkspaceId::new),
            PlatformFileIdentityV1::new(vec![5, 6, 7]).unwrap(),
        ))
        .unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    let store = journal.tool_output_store(&cas_root).unwrap();
    for (label, operation, sensitivity, retained) in [
        (
            "missing",
            "verification.run",
            ToolResultSensitivity::Workspace,
            false,
        ),
        (
            "sensitive",
            "verification.run",
            ToolResultSensitivity::Sensitive,
            true,
        ),
        (
            "wrong",
            "process.run",
            ToolResultSensitivity::Workspace,
            true,
        ),
    ] {
        let (turn, attempt, intent) =
            prepare_named_test_effect(&mut journal, label, operation, "{}");
        let start = id(&format!("tool-output-{label}-start-turn"), CommandId::new);
        let effect = intent.effects()[0].effect_id().clone();
        let references = if retained {
            vec![
                store
                    .publish(ToolOutputStream::Stderr, b"data", 4, 0)
                    .unwrap(),
            ]
        } else {
            Vec::new()
        };
        let result = ToolResult::json(
            "{}",
            sensitivity,
            ToolResultInjectionBoundary::UntrustedExternal,
        )
        .unwrap()
        .with_output_references(references)
        .unwrap();
        record_research_effect(
            &mut journal,
            label,
            &attempt,
            &intent,
            EffectOutcome::Failed,
            result,
        );
        finish_research_effect(&mut journal, label, turn.clone(), &attempt, &intent);
        let error = read_coding_check_output(
            &database,
            &cas_root,
            coding_check_request(
                &session,
                &start,
                &turn,
                &attempt,
                &effect,
                journal.last_event_sequence(),
            ),
        )
        .unwrap_err();
        match label {
            "missing" => assert!(matches!(
                error,
                SqliteJournalError::ToolOutputNotFound { .. }
            )),
            "sensitive" => assert!(matches!(error, SqliteJournalError::ToolOutputSensitive)),
            _ => assert!(
                matches!(error, SqliteJournalError::CodingCheckOutputUnavailable { detail } if detail.contains("verification.run"))
            ),
        }
    }
    let (turn, attempt, intent) =
        prepare_named_test_effect(&mut journal, "unknown", "verification.run", "{}");
    let start = id("tool-output-unknown-start-turn", CommandId::new);
    let effect = intent.effects()[0].effect_id().clone();
    let reference = store
        .publish(ToolOutputStream::Stderr, b"unknown", 7, 0)
        .unwrap();
    let result = research_test_result("{}")
        .with_output_references(vec![reference])
        .unwrap();
    record_research_effect(
        &mut journal,
        "unknown",
        &attempt,
        &intent,
        EffectOutcome::OutcomeUnknown,
        result,
    );
    commit_action(
        &mut journal,
        "unknown-recovery",
        ReducerAction::RequireRecovery,
        Vec::new(),
    );
    assert!(matches!(read_coding_check_output(&database, &cas_root,
        coding_check_request(&session, &start, &turn, &attempt, &effect, journal.last_event_sequence())),
        Err(SqliteJournalError::CodingCheckOutputUnavailable { detail }) if detail.contains("unknown")));
}

fn research_answer_attempt(
    journal: &mut SqliteRuntimeJournal,
    label: &str,
    turn: &TurnId,
    texts: &[&str],
) -> ModelAttemptId {
    let attempt = id(&format!("answer-{label}-attempt"), ModelAttemptId::new);
    commit_action(
        journal,
        &format!("answer-{label}-attempt"),
        ReducerAction::StartModelAttempt {
            attempt_id: attempt.clone(),
        },
        Vec::new(),
    );
    let items: Vec<_> = texts
        .iter()
        .enumerate()
        .map(|(index, text)| {
            CommittedAssistantItem::new(
                id(&format!("answer-{label}-{index}"), AssistantItemId::new),
                *text,
            )
            .unwrap()
        })
        .collect();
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
        &format!("answer-{label}-batch"),
        ReducerAction::RecordProviderBatch {
            attempt_id: attempt.clone(),
            observation: None,
            continuation_offer: None,
            assistant_items: items,
            proposals: Vec::new(),
            usage: Vec::new(),
            diagnostics: Vec::new(),
            terminal: codepursuit_core::ProviderTerminal::completed(),
        },
        ledger,
    );
    attempt
}

fn start_research_answer_turn(
    journal: &mut SqliteRuntimeJournal,
    label: &str,
) -> (TurnId, CommandId) {
    let turn = id(&format!("answer-{label}-turn"), TurnId::new);
    let command = id(&format!("answer-{label}-start"), CommandId::new);
    commit_action(
        journal,
        command.as_str(),
        ReducerAction::StartTurn {
            turn_id: turn.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "research".to_owned(),
            attachments: Vec::new(),
        }],
    );
    (turn, command)
}

fn commit_research_answer_turn(journal: &mut SqliteRuntimeJournal, label: &str) {
    commit_action(
        journal,
        &format!("answer-{label}-begin"),
        ReducerAction::BeginTurnCommit,
        Vec::new(),
    );
    commit_action(
        journal,
        &format!("answer-{label}-commit"),
        ReducerAction::CommitTurn,
        Vec::new(),
    );
}

#[test]
fn research_answer_reads_original_committed_turn_final_attempt_in_order() {
    use codepursuit_storage::read_committed_turn_answer;
    let directory = TempDir::new().unwrap();
    let database = directory.path().join("research-child.db");
    let session = id("research-child", SessionId::new);
    let mut journal = SqliteRuntimeJournal::create(&database, session.clone()).unwrap();
    let descriptor = descriptor();
    journal.bind_session_descriptor(&descriptor).unwrap();
    let (turn_a, start_a) = start_research_answer_turn(&mut journal, "a");
    research_answer_attempt(&mut journal, "a-intermediate", &turn_a, &["intermediate"]);
    let final_a = research_answer_attempt(
        &mut journal,
        "a-final",
        &turn_a,
        &["前半", "   ", "后半 🦀"],
    );
    assert!(matches!(
        read_committed_turn_answer(&database, &session, &start_a, &turn_a),
        Err(SqliteJournalError::CommittedTurnAnswerUnavailable { .. })
    ));
    commit_research_answer_turn(&mut journal, "a");
    let first = read_committed_turn_answer(&database, &session, &start_a, &turn_a).unwrap();
    assert_eq!(first.descriptor, descriptor);
    assert_eq!(first.final_attempt_id, final_a);
    assert_eq!(
        first
            .items
            .iter()
            .map(|item| (item.item_id.as_str(), item.text.as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("answer-a-final-0", "前半"),
            ("answer-a-final-2", "后半 🦀")
        ]
    );
    let (turn_b, start_b, final_b) = std::thread::scope(|scope| {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let database = &database;
        let session = &session;
        let start_a = &start_a;
        let turn_a = &turn_a;
        let first = &first;
        let reader = scope.spawn(move || {
            let mut ready = false;
            loop {
                assert_eq!(
                    &read_committed_turn_answer(database, session, start_a, turn_a).unwrap(),
                    first
                );
                if !ready {
                    ready_tx.send(()).unwrap();
                    ready = true;
                }
                match done_rx.try_recv() {
                    Ok(()) | Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                }
            }
        });
        ready_rx.recv().unwrap();
        let (turn_b, start_b) = start_research_answer_turn(&mut journal, "b");
        let final_b = research_answer_attempt(&mut journal, "b-final", &turn_b, &["later B"]);
        commit_research_answer_turn(&mut journal, "b");
        done_tx.send(()).unwrap();
        reader.join().unwrap();
        (turn_b, start_b, final_b)
    });
    assert_eq!(
        read_committed_turn_answer(&database, &session, &start_a, &turn_a).unwrap(),
        first
    );
    let backup = directory.path().join("research-child-backup.db");
    codepursuit_storage::backup_database(&database, &backup).unwrap();
    assert_eq!(
        read_committed_turn_answer(&backup, &session, &start_a, &turn_a).unwrap(),
        first
    );
    Connection::open(&backup)
        .unwrap()
        .execute(
            "DELETE FROM execution_events WHERE session_id = ?1 AND command_id = ?2",
            rusqlite::params![session.as_str(), "answer-a-commit"],
        )
        .unwrap();
    assert!(matches!(
        read_committed_turn_answer(&backup, &session, &start_a, &turn_a),
        Err(SqliteJournalError::CommittedTurnAnswerUnavailable { detail }) if detail.contains("another Turn")
    ));
    assert_eq!(
        read_committed_turn_answer(&database, &session, &start_b, &turn_b)
            .unwrap()
            .final_attempt_id,
        final_b
    );
    let (turn_c, start_c) = start_research_answer_turn(&mut journal, "c");
    commit_action(
        &mut journal,
        "answer-c-fail",
        ReducerAction::FailTurn { reason: None },
        Vec::new(),
    );
    assert!(matches!(
        read_committed_turn_answer(&database, &session, &start_c, &turn_c),
        Err(SqliteJournalError::CommittedTurnAnswerUnavailable { detail }) if detail.contains("did not commit")
    ));
    assert!(read_committed_turn_answer(&database, &session, &start_b, &turn_a).is_err());
    assert!(
        read_committed_turn_answer(&database, &session, &id("missing", CommandId::new), &turn_a)
            .is_err()
    );
    assert!(
        read_committed_turn_answer(&database, &id("foreign", SessionId::new), &start_a, &turn_a)
            .is_err()
    );
    let missing_db = directory.path().join("missing.db");
    assert!(matches!(
        read_committed_turn_answer(&missing_db, &session, &start_a, &turn_a),
        Err(SqliteJournalError::DatabaseNotFound { .. })
    ));
    assert!(!missing_db.exists());
}
