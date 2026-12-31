use codepursuit::{
    SESSION_EXPORT_SCHEMA_VERSION, SessionExportContent, export_session, write_session_markdown,
};
use codepursuit_core::{
    AccountProfileIdentity, AuthorizationDecision, EffectDispatch, EffectExecutor, EffectRecovery,
    PlannedEffect, ProviderApiSurfaceV1, ProviderEndpointV1, ProviderKind, ProviderModelIdentity,
    ProviderTargetV1, ProviderTransportOptionsFingerprint, RuntimeDriver, RuntimePortError,
    ToolHandlerReturn,
};
use codepursuit_protocol::{
    ApprovalDecision, AssistantItemId, EffectId, EffectOutcome, ModelAttemptId, SessionId,
    ToolCallId, ToolResult, ToolResultInjectionBoundary, ToolResultSensitivity, TurnId,
};
use codepursuit_storage::{SessionDescriptor, SqliteRuntimeJournal};
use codepursuit_testkit::{
    DeterministicIds, FakeToolPlanner, FixtureProvider, FixtureProviderEvent,
    FixtureProviderExchange, FixtureProviderRequest, RecordingAuthorizer, ScriptedApproval,
};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[path = "m6_export_contract/diagnostic.rs"]
mod diagnostic;

const SENSITIVE_RESULT: &str = "SENSITIVE_TOOL_RESULT_MUST_NOT_EXPORT";
const WORKSPACE_RESULT: &str = "workspace result with ``` inside";
const DESCRIPTOR_SECRET: &str = "RAW_DESCRIPTOR_MUST_NOT_EXPORT";
const ACCOUNT_PROFILE: &str = "ACCOUNT_PROFILE_MUST_NOT_EXPORT";

#[test]
fn markdown_export_reports_the_previous_failed_retry_as_history() {
    use codepursuit::{
        AttemptView, ModelAttemptOutcomeView, ProviderFailureClassView, ProviderTerminalCauseView,
        RuntimeSnapshot, SessionExport, SessionExportDisclosure,
    };
    use codepursuit_protocol::{ContextEpoch, EventSequence, Revision};

    let exported = SessionExport {
        schema_version: SESSION_EXPORT_SCHEMA_VERSION,
        session_id: SessionId::new("retry-export").unwrap(),
        cursor: EventSequence(3),
        runtime: RuntimeSnapshot {
            revision: Revision(3),
            context_epoch: ContextEpoch(0),
            turn: None,
            current_turn_failure_reason: None,
            current_attempt_observation: None,
            current_provider_observation: None,
            current_provider_observation_omitted: false,
            current_provider_retry: None,
            background_tasks: Vec::new(),
            background_task_history: None,
        },
        current_attempt: None,
        previous_provider_retries: vec![AttemptView {
            actual_service_tier: None,
            actual_speed: None,
            attempt_id: ModelAttemptId::new("failed-attempt").unwrap(),
            outcome: Some(ModelAttemptOutcomeView::Failed),
            terminal_cause: Some(ProviderTerminalCauseView::Failure {
                class: ProviderFailureClassView::Overload,
                code: "service_unavailable".to_owned(),
                message: "HTTP 503".to_owned(),
            }),
            retry_at_unix_ms: Some(1_700_000_000_000),
            retry_not_before_unix_ms: Some(1_700_000_000_000),
            response_rejection: None,
            dispatch_not_started: None,
            usage: Vec::new(),
            diagnostics: Vec::new(),
        }],
        background_tasks: Vec::new(),
        ledger_entries: 0,
        items: Vec::new(),
        plan: None,
        disclosure: SessionExportDisclosure {
            redacted: true,
            included: &[],
            omitted: &[],
        },
    };
    let mut output = Vec::new();
    write_session_markdown(&mut output, &exported).unwrap();
    let text = String::from_utf8(output).unwrap();
    assert!(text.contains("failed-attempt"), "{text}");
    assert!(text.contains("HTTP 503"), "{text}");
    assert!(
        text.contains("Retry 1/1 was planned no earlier than 2023-11-14"),
        "{text}"
    );
    assert!(text.contains("Usage was not reported"), "{text}");
}

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-m6-export-{}-{}",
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

#[test]
fn fixed_image_metadata_survives_projection_export_and_markdown() {
    use codepursuit_core::{
        CasSensitivity, InputAttachment, InputAttachmentPath, InputImageCropV1, InputImageFitV1,
        InputImageOrigin, InputImageTransformV1, JournalCommit, ReducerAction, ReducerCommand,
        SemanticLedgerEntry, TurnInputSource, reduce,
    };
    use codepursuit_protocol::CommandId;
    use codepursuit_storage::MutationBlobInput;

    let directory = TestDirectory::new();
    let database = directory.path().join("image-export.db");
    let cas = directory.path().join("cas");
    let session_id = SessionId::new("image-export-session").unwrap();
    let turn_id = TurnId::new("image-export-turn").unwrap();
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    journal.bind_cas_root(&cas).unwrap();
    let publish = |bytes: &[u8]| {
        journal
            .publish_input_attachment(
                &cas,
                &MutationBlobInput::new(bytes.to_vec(), "image/png", CasSensitivity::Workspace)
                    .unwrap(),
            )
            .unwrap()
    };
    let original = publish(b"\x89PNG\r\n\x1a\nORIGINAL_IMAGE_BYTES");
    let result = publish(b"\x89PNG\r\n\x1a\nRESULT_IMAGE_BYTES");
    let origin = InputImageOrigin {
        original_blob: original.clone(),
        original_width: 512,
        original_height: 256,
        transform: Some(InputImageTransformV1 {
            crop: Some(InputImageCropV1 {
                x: 7,
                y: 8,
                width: 300,
                height: 200,
            }),
            fit: Some(InputImageFitV1 {
                max_width: 150,
                max_height: 100,
            }),
        }),
        result_width: 150,
        result_height: 100,
    };
    let fixed = InputAttachment::new_fixed_image(
        InputAttachmentPath::new("deleted.png").unwrap(),
        result.clone(),
        origin,
    )
    .unwrap();
    let reset = InputAttachment::new_fixed_image(
        InputAttachmentPath::new("reset.png").unwrap(),
        original.clone(),
        InputImageOrigin {
            original_blob: original.clone(),
            original_width: 512,
            original_height: 256,
            transform: None,
            result_width: 512,
            result_height: 256,
        },
    )
    .unwrap();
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
                CommandId::new("image-export-command").unwrap(),
                revision,
                reduction,
                vec![SemanticLedgerEntry::UserInputAccepted {
                    turn_id,
                    source: TurnInputSource::User,
                    input: "inspect this image".to_owned(),
                    attachments: vec![fixed, reset],
                }],
            )
            .unwrap(),
        JournalCommit::Committed
    );
    drop(journal);
    let journal = SqliteRuntimeJournal::open(&database, session_id).unwrap();
    let view = codepursuit::ProductView::from_journal(&journal);
    let view_json = serde_json::to_value(&view).unwrap();
    let exported = export_session(&journal);
    let export_json = serde_json::to_value(&exported).unwrap();
    assert_eq!(view_json["schema_version"], 2);
    assert_eq!(export_json["schema_version"], 2);
    let view_attachments = &view_json["items"][0]["content"]["value"]["attachments"];
    let attachments = &export_json["items"][0]["content"]["value"]["attachments"];
    assert_eq!(attachments, view_attachments);
    assert_eq!(
        attachments[0]["digest_sha256"],
        result.digest().to_lower_hex()
    );
    assert_eq!(
        attachments[0]["image_origin"]["original_digest_sha256"],
        original.digest().to_lower_hex()
    );
    assert_eq!(attachments[0]["image_origin"]["transform"]["version"], "v1");
    assert!(attachments[1]["image_origin"]["transform"].is_null());
    let encoded = export_json.to_string();
    assert!(!encoded.contains("ORIGINAL_IMAGE_BYTES"));
    assert!(!encoded.contains("RESULT_IMAGE_BYTES"));
    assert!(!encoded.contains(cas.to_str().unwrap()));

    let mut output = Vec::new();
    write_session_markdown(&mut output, &exported).unwrap();
    let markdown = String::from_utf8(output).unwrap();
    assert!(markdown.contains("Original: image/png · 512×256"));
    assert!(markdown.contains(&original.digest().to_lower_hex()));
    assert!(markdown.contains("Result dimensions: 150×100"));
    assert!(
        markdown.contains("Transform v1: crop x=7 y=8 width=300 height=200 fit within 150×100")
    );
    assert!(markdown.contains("Transform: reset to original"));
    assert!(!markdown.contains("ORIGINAL_IMAGE_BYTES"));
    assert!(!markdown.contains("RESULT_IMAGE_BYTES"));
}

#[test]
fn journal_only_inspection_keeps_retry_plan_without_claiming_a_live_wait() {
    use codepursuit_core::{
        JournalCommit, ProviderFailureClass, ProviderRetryAdvice, ProviderTerminal, ReducerAction,
        ReducerCommand, SafeProviderError, reduce,
    };
    use codepursuit_protocol::CommandId;

    let directory = TestDirectory::new();
    let session_id = SessionId::new("retry-offline-export").unwrap();
    let attempt_id = ModelAttemptId::new("failed-attempt").unwrap();
    let mut journal =
        SqliteRuntimeJournal::create(directory.path().join("retry.db"), session_id).unwrap();
    let error = SafeProviderError::new(
        ProviderFailureClass::Overload,
        "service_unavailable",
        "HTTP 503",
    )
    .unwrap()
    .with_retry_advice(ProviderRetryAdvice::new(None));
    for (index, action) in [
        ReducerAction::StartTurn {
            turn_id: TurnId::new("retry-turn").unwrap(),
        },
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
        ReducerAction::RecordProviderBatch {
            attempt_id: attempt_id.clone(),
            continuation_offer: None,
            observation: None,
            assistant_items: Vec::new(),
            proposals: Vec::new(),
            usage: Vec::new(),
            diagnostics: Vec::new(),
            terminal: ProviderTerminal::failed(error),
        },
        ReducerAction::ScheduleProviderRetry {
            attempt_id,
            retry_at_unix_ms: 1_700_000_000_000,
        },
    ]
    .into_iter()
    .enumerate()
    {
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
                    CommandId::new(format!("retry-offline-{index}")).unwrap(),
                    revision,
                    reduction,
                    Vec::new()
                )
                .unwrap(),
            JournalCommit::Committed
        );
    }
    assert!(
        codepursuit::runtime_snapshot(journal.projection())
            .current_provider_retry
            .is_some()
    );
    let view = codepursuit::ProductView::from_journal(&journal);
    assert!(view.runtime.current_provider_retry.is_none());
    assert_eq!(
        view.current_attempt.unwrap().retry_at_unix_ms,
        Some(1_700_000_000_000)
    );
    let exported = export_session(&journal);
    assert!(exported.runtime.current_provider_retry.is_none());
    let mut markdown = Vec::new();
    write_session_markdown(&mut markdown, &exported).unwrap();
    assert!(
        String::from_utf8(markdown)
            .unwrap()
            .contains("Retry 1/1 was planned")
    );
}

struct MixedSensitivityExecutor {
    calls: usize,
}

impl EffectExecutor for MixedSensitivityExecutor {
    fn execute(&mut self, dispatch: EffectDispatch) -> Result<ToolHandlerReturn, RuntimePortError> {
        let value = if self.calls == 0 {
            ToolResult::text(
                SENSITIVE_RESULT,
                ToolResultSensitivity::Sensitive,
                ToolResultInjectionBoundary::ToolOutput,
            )
        } else {
            ToolResult::text(
                WORKSPACE_RESULT,
                ToolResultSensitivity::Workspace,
                ToolResultInjectionBoundary::ToolOutput,
            )
        }
        .unwrap();
        self.calls += 1;
        Ok(ToolHandlerReturn::new(
            dispatch.request().effect().effect_id().clone(),
            EffectOutcome::Applied,
            value,
        ))
    }

    fn cancel(
        &mut self,
        _request: codepursuit_core::EffectCancellationRequest,
    ) -> Result<EffectOutcome, RuntimePortError> {
        Ok(EffectOutcome::Cancelled)
    }
}

#[test]
fn versioned_export_declares_scope_and_removes_sensitive_result_payloads() {
    let directory = TestDirectory::new();
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new("export-session").unwrap();
    let turn_id = TurnId::new("export-turn").unwrap();
    let attempt_1 = ModelAttemptId::new("export-attempt-1").unwrap();
    let attempt_2 = ModelAttemptId::new("export-attempt-2").unwrap();
    let tool_call_id = ToolCallId::new("export-tool").unwrap();
    let effect_1 = EffectId::new("export-effect-1").unwrap();
    let effect_2 = EffectId::new("export-effect-2").unwrap();
    let assistant_item_id = AssistantItemId::new("export-assistant").unwrap();
    let arguments = r#"{"path":"README.md"}"#;

    let target = ProviderTargetV1::new(
        ProviderKind::new("fixture").unwrap(),
        ProviderEndpointV1::new("https://fixture.invalid", "/v1", "export-destination").unwrap(),
        AccountProfileIdentity::profile(ACCOUNT_PROFILE).unwrap(),
        ProviderApiSurfaceV1::new("fixture", "current").unwrap(),
        ProviderModelIdentity::new("fixture-model").unwrap(),
        ProviderTransportOptionsFingerprint::new("fixture-options").unwrap(),
    );
    let descriptor = SessionDescriptor::new(target, DESCRIPTOR_SECRET).unwrap();
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    journal.bind_session_descriptor(&descriptor).unwrap();

    let mut provider = FixtureProvider::new(vec![
        FixtureProviderExchange {
            expected_request: FixtureProviderRequest::Start {
                attempt_id: attempt_1.clone(),
            },
            events: vec![
                FixtureProviderEvent::ToolCallStarted {
                    attempt_id: attempt_1.clone(),
                    tool_call_id: tool_call_id.clone(),
                    name: "workspace.read".to_owned(),
                },
                FixtureProviderEvent::ToolCallFinalized {
                    attempt_id: attempt_1.clone(),
                    tool_call_id: tool_call_id.clone(),
                    arguments: arguments.to_owned(),
                },
                FixtureProviderEvent::AssistantProposalAccepted {
                    attempt_id: attempt_1.clone(),
                    assistant_item_ids: Vec::new(),
                    tool_call_ids: vec![tool_call_id.clone()],
                },
                FixtureProviderEvent::TransportEnded {
                    attempt_id: attempt_1.clone(),
                },
                FixtureProviderEvent::Terminal {
                    attempt_id: attempt_1.clone(),
                    terminal: codepursuit_core::ProviderTerminal::completed(),
                },
            ],
        },
        FixtureProviderExchange {
            expected_request: FixtureProviderRequest::Continue {
                attempt_id: attempt_2.clone(),
            },
            events: vec![
                FixtureProviderEvent::AssistantItemStarted {
                    attempt_id: attempt_2.clone(),
                    assistant_item_id: assistant_item_id.clone(),
                },
                FixtureProviderEvent::AssistantTextDelta {
                    attempt_id: attempt_2.clone(),
                    assistant_item_id: assistant_item_id.clone(),
                    fragment: "exported answer".to_owned(),
                },
                FixtureProviderEvent::AssistantItemFinalized {
                    attempt_id: attempt_2.clone(),
                    assistant_item_id: assistant_item_id.clone(),
                },
                FixtureProviderEvent::AssistantProposalAccepted {
                    attempt_id: attempt_2.clone(),
                    assistant_item_ids: vec![assistant_item_id],
                    tool_call_ids: Vec::new(),
                },
                FixtureProviderEvent::TransportEnded {
                    attempt_id: attempt_2.clone(),
                },
                FixtureProviderEvent::Terminal {
                    attempt_id: attempt_2,
                    terminal: codepursuit_core::ProviderTerminal::completed(),
                },
            ],
        },
    ]);
    let mut planner = FakeToolPlanner::ordered(
        "workspace.read",
        arguments,
        vec!["workspace:README.md:read".to_owned()],
        Vec::new(),
        vec![
            PlannedEffect::new(effect_1.clone(), EffectRecovery::SafeRetry),
            PlannedEffect::new(effect_2, EffectRecovery::SafeRetry),
        ],
    );
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut executor = MixedSensitivityExecutor { calls: 0 };
    let mut ids = DeterministicIds::new("export").unwrap();
    let mut runtime = RuntimeDriver::default();
    runtime
        .run_turn(
            &mut journal,
            &mut provider,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut executor,
            &mut ids,
            turn_id,
            "export this conversation",
        )
        .unwrap();

    let exported = export_session(&journal);
    assert_eq!(exported.schema_version, SESSION_EXPORT_SCHEMA_VERSION);
    assert_eq!(exported.session_id, session_id);
    assert!(exported.disclosure.redacted);
    assert!(
        exported
            .disclosure
            .omitted
            .contains(&"sensitive_tool_result_payloads")
    );
    assert!(exported.disclosure.omitted.contains(&"credentials"));
    assert!(
        exported
            .disclosure
            .omitted
            .contains(&"provider_native_state")
    );

    let json = serde_json::to_string(&exported).unwrap();
    assert!(!json.contains(SENSITIVE_RESULT));
    assert!(!json.contains(DESCRIPTOR_SECRET));
    assert!(!json.contains(ACCOUNT_PROFILE));
    assert!(json.contains(WORKSPACE_RESULT));
    assert!(json.contains("exported answer"));

    let value: Value = serde_json::from_str(&json).unwrap();
    let tool = value["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["content"]["kind"] == "tool")
        .map(|item| &item["content"]["value"])
        .unwrap();
    assert_eq!(tool["state"], "succeeded");
    assert_eq!(tool["redacted_results"][0]["effect_id"], effect_1.as_str());
    assert_eq!(
        tool["redacted_results"][0]["byte_length"],
        SENSITIVE_RESULT.len()
    );
    let effects = tool["outcome"]["payload"]["effects"].as_array().unwrap();
    assert!(effects[0]["payload"]["result"].is_null());
    assert_eq!(
        effects[1]["payload"]["result"]["content"]["value"],
        WORKSPACE_RESULT
    );

    let user_position = exported
        .items
        .iter()
        .position(|item| matches!(&item.content, SessionExportContent::User { .. }))
        .unwrap();
    let tool_position = exported
        .items
        .iter()
        .position(|item| matches!(&item.content, SessionExportContent::Tool(_)))
        .unwrap();
    let assistant_position = exported
        .items
        .iter()
        .position(|item| matches!(&item.content, SessionExportContent::Assistant { .. }))
        .unwrap();
    assert!(user_position < tool_position && tool_position < assistant_position);

    let mut markdown = Vec::new();
    write_session_markdown(&mut markdown, &exported).unwrap();
    let markdown = String::from_utf8(markdown).unwrap();
    let user_heading = format!(
        "### User · ledger {}",
        exported.items[user_position].ledger_index
    );
    let tool_heading = "### Tool ·";
    let assistant_heading = format!(
        "### Assistant · ledger {}",
        exported.items[assistant_position].ledger_index
    );
    let user_heading_position = markdown.find(&user_heading).unwrap();
    let tool_heading_position = markdown.find(tool_heading).unwrap();
    let assistant_heading_position = markdown.find(&assistant_heading).unwrap();
    let tool_result_position = markdown.find("**Result content:**").unwrap();
    let tool_arguments_position = markdown.find("**Arguments:**").unwrap();
    assert!(user_heading_position < tool_heading_position);
    assert!(tool_heading_position < assistant_heading_position);
    assert!(tool_result_position < tool_arguments_position);
    assert!(markdown.contains("export this conversation"));
    assert!(markdown.contains("workspace.read"));
    assert!(markdown.contains(r#"{"path":"README.md"}"#));
    assert!(markdown.contains("workspace:README.md:read"));
    assert!(markdown.contains(WORKSPACE_RESULT));
    assert!(markdown.contains("```` text\nworkspace result with ``` inside\n````"));
    assert!(markdown.contains("Sensitive results omitted"));
    assert!(markdown.contains("sensitive tool result bodies"));
    assert!(markdown.contains("\n\n**Current turn:**"));
    assert!(markdown.contains("\n\n**Included:**"));
    assert!(markdown.contains("\n\n**Omitted:**"));
    assert!(
        markdown
            .contains("**Resources:**\n\n- workspace:README.md:read\n\n**Effects:**\n\n- Effect 1")
    );
    assert!(markdown.contains("Approval decision: AllowOnce\n\n**Effect 1:** Applied"));
    assert!(markdown.contains("**Effect 1:** Applied\n\nNo result is included for this effect."));
    assert!(markdown.contains("**Effect 2:** Applied\n\n**Result:**"));
    assert!(markdown.contains("**Result content:**\n\n```` text"));
    assert!(!markdown.contains("Approval decision: Some("));
    assert!(!markdown.contains(SENSITIVE_RESULT));
    assert!(!markdown.contains(DESCRIPTOR_SECRET));
    assert!(!markdown.contains(ACCOUNT_PROFILE));

    let mut pending_export = exported.clone();
    let SessionExportContent::Tool(tool) = &mut pending_export.items[tool_position].content else {
        unreachable!("selected fixture item is a tool")
    };
    tool.approval.as_mut().unwrap().decision = None;
    let mut pending_markdown = Vec::new();
    write_session_markdown(&mut pending_markdown, &pending_export).unwrap();
    let pending_markdown = String::from_utf8(pending_markdown).unwrap();
    assert!(pending_markdown.contains("Approval decision: pending"));
    assert!(!pending_markdown.contains("Approval decision: Some("));

    let mut fenced_export = exported.clone();
    let SessionExportContent::User { text, .. } = &mut fenced_export.items[user_position].content
    else {
        unreachable!("selected fixture item is a user message")
    };
    *text = "第一行\u{1b}A\r\n- [README](README.md)\n```\nlast line".to_owned();
    let mut fenced_markdown = Vec::new();
    write_session_markdown(&mut fenced_markdown, &fenced_export).unwrap();
    let fenced_markdown = String::from_utf8(fenced_markdown).unwrap();
    assert!(
        fenced_markdown
            .contains("> 第一行\\u{001B}A\\r\n> - [README](README.md)\n> ```\n> last line\n")
    );
    assert!(!fenced_markdown.contains('\u{1b}'));
    assert!(!fenced_markdown.contains('\r'));
}
