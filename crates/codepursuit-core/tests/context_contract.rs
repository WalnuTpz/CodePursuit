use codepursuit_core::{
    ContextBudget, ContextCompiler, ContextError, ContextFragmentContent, ContextFragmentKind,
    ContextFragmentSource, ContextInstruction, ContextSensitivity, ContextSummary, EffectRecovery,
    InputAttachmentPath, LOCAL_REWIND_PRINCIPAL_ID, MANAGED_MUTATION_OPERATION_NAME_V1,
    MAX_CONTEXT_FRAGMENT_BYTES, PlannedEffect, SemanticLedgerEntry, ToolIntent, ToolPrincipal,
    ToolPrincipalKind, ToolProposal, TurnInputSource, WorkspaceInstructionScope,
    WorkspaceRelativePathV1,
};
use codepursuit_protocol::{
    CanonicalToolOutcome, ContextEpoch, EffectId, EffectOutcome, EffectToolOutcome,
    LocalShellOutcomeCommittedPayload, LocalShellScope, LocalShellStartedPayload, ModelAttemptId,
    NotExecutedToolOutcome, ReviewOutcomeCommittedPayload, ReviewStartedPayload, SessionId,
    ToolCallId, ToolNotExecutedReason, ToolResult, ToolResultInjectionBoundary,
    ToolResultSensitivity, TurnId, WorkspaceId,
};

fn path(value: &str) -> WorkspaceRelativePathV1 {
    WorkspaceRelativePathV1::new(value).unwrap()
}

fn principal() -> ToolPrincipal {
    ToolPrincipal::new(
        ToolPrincipalKind::Builtin,
        "fixture",
        WorkspaceId::new("workspace-1").unwrap(),
    )
    .unwrap()
}

fn local_rewind_intent(turn: &str, attempt: &str, call: &str, effect: &str) -> SemanticLedgerEntry {
    let tool_call_id = ToolCallId::new(call).unwrap();
    let intent = ToolIntent::new(
        tool_call_id.clone(),
        ToolPrincipal::new(
            ToolPrincipalKind::Builtin,
            LOCAL_REWIND_PRINCIPAL_ID,
            WorkspaceId::new("workspace-1").unwrap(),
        )
        .unwrap(),
        MANAGED_MUTATION_OPERATION_NAME_V1,
        "opaque-local-rewind-canonical-arguments",
        vec!["workspace:src/lib.rs:rewind".to_owned()],
        Vec::new(),
        vec![PlannedEffect::new(
            EffectId::new(effect).unwrap(),
            EffectRecovery::ManualRecovery,
        )],
    )
    .unwrap();
    SemanticLedgerEntry::CanonicalToolIntentRecorded {
        turn_id: TurnId::new(turn).unwrap(),
        attempt_id: ModelAttemptId::new(attempt).unwrap(),
        tool_call_id: tool_call_id.clone(),
        proposal: ToolProposal::new(
            tool_call_id,
            "workspace.write",
            r#"{"path":"src/lib.rs","content":"rewound"}"#,
        )
        .unwrap(),
        intent,
    }
}

fn after_edit_hook_intent(
    turn: &str,
    attempt: &str,
    call: &str,
    effect: &str,
    check_id: &str,
) -> SemanticLedgerEntry {
    let tool_call_id = ToolCallId::new(call).unwrap();
    let operation = "hook.after_edit.v1";
    let arguments = r#"{"schema_version":1,"event":"after_edit","changed_paths":["src/lib.rs"]}"#;
    let intent = ToolIntent::new(
        tool_call_id.clone(),
        ToolPrincipal::new(
            ToolPrincipalKind::Hook,
            check_id,
            WorkspaceId::new("workspace-1").unwrap(),
        )
        .unwrap(),
        operation,
        arguments,
        vec!["workspace:read-only".to_owned()],
        Vec::new(),
        vec![PlannedEffect::new(
            EffectId::new(effect).unwrap(),
            EffectRecovery::ManualRecovery,
        )],
    )
    .unwrap();
    SemanticLedgerEntry::CanonicalToolIntentRecorded {
        turn_id: TurnId::new(turn).unwrap(),
        attempt_id: ModelAttemptId::new(attempt).unwrap(),
        tool_call_id: tool_call_id.clone(),
        proposal: ToolProposal::new(tool_call_id, operation, arguments).unwrap(),
        intent,
    }
}

fn user(turn: &str, input: &str) -> SemanticLedgerEntry {
    SemanticLedgerEntry::UserInputAccepted {
        turn_id: TurnId::new(turn).unwrap(),
        source: TurnInputSource::User,
        input: input.to_owned(),
        attachments: Vec::new(),
    }
}

#[test]
fn attached_user_input_survives_summary_with_separate_image_bytes() {
    use codepursuit_core::{
        CasBlobReferenceV1, CasSensitivity, ContextAttachmentReader, InputAttachment, Sha256Digest,
    };
    use std::sync::Arc;
    const TEXT: &[u8] = b"file contents are user data";
    const IMAGE: &[u8] = b"image bytes";
    #[derive(Debug)]
    struct Reader;
    impl ContextAttachmentReader for Reader {
        fn read(&self, reference: &CasBlobReferenceV1) -> Result<Vec<u8>, String> {
            Ok(if reference.media_type() == "text/plain" {
                TEXT
            } else {
                IMAGE
            }
            .to_vec())
        }
    }
    let attachments = [
        ("notes.txt", "text/plain", TEXT),
        ("/tmp/codepursuit/design.png", "image/png", IMAGE),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (name, media_type, bytes))| {
        InputAttachment::new(
            InputAttachmentPath::new(name).unwrap(),
            CasBlobReferenceV1::new(
                Sha256Digest::from_bytes([index as u8; 32]),
                bytes.len() as u64,
                media_type,
                CasSensitivity::Workspace,
            )
            .unwrap(),
        )
        .unwrap()
    })
    .collect();
    let ledger = vec![
        SemanticLedgerEntry::UserInputAccepted {
            turn_id: TurnId::new("attached").unwrap(),
            source: TurnInputSource::User,
            input: "implement this".to_owned(),
            attachments,
        },
        SemanticLedgerEntry::ContextSummaryCommitted {
            summary: ContextSummary::new(ContextEpoch(1), 1, "read complete").unwrap(),
        },
    ];
    let compiler = ContextCompiler::default().with_attachment_reader(Arc::new(Reader));
    let context = compiler.compile(ContextEpoch(1), &ledger).unwrap();
    let input = context
        .fragments()
        .iter()
        .find(|fragment| fragment.kind() == ContextFragmentKind::UserInput)
        .unwrap();
    assert_eq!(input.source(), &ContextFragmentSource::LedgerEntry(0));
    let ContextFragmentContent::UserInput { text, attachments } = input.content() else {
        panic!("retain resolved user attachments")
    };
    assert_eq!(text, "implement this");
    assert_eq!(attachments[0].bytes(), TEXT);
    assert_eq!(attachments[1].bytes(), IMAGE);
    assert_eq!(context.image_bytes(), IMAGE.len());
    let anchor = &context.fragments()[0];
    assert_eq!(anchor.kind(), ContextFragmentKind::AgentInstruction);
    let ContextFragmentContent::Text(anchor_text) = anchor.content() else {
        panic!("summary source metadata is text")
    };
    assert_eq!(
        context.total_bytes(),
        anchor_text.len()
            + "read complete".len()
            + text.len()
            + TEXT.len()
            + "notes.txttext/plaindesign.pngimage/png".len()
    );
    assert!(!format!("{context:?}").contains("file contents are user data"));
}

#[test]
fn ranged_user_attachment_compiles_only_its_cas_bytes_and_labels_the_range() {
    use codepursuit_core::{
        CasBlobReferenceV1, CasSensitivity, ContextAttachmentReader, InputAttachment,
        InputAttachmentLineRange, InputAttachmentPath, Sha256Digest,
    };
    use sha2::{Digest, Sha256};
    use std::sync::Arc;

    const EXCERPT: &[u8] = b"selected line\r\n";
    #[derive(Debug)]
    struct Reader;
    impl ContextAttachmentReader for Reader {
        fn read(&self, reference: &CasBlobReferenceV1) -> Result<Vec<u8>, String> {
            assert_eq!(reference.size_bytes(), EXCERPT.len() as u64);
            Ok(EXCERPT.to_vec())
        }
    }

    let attachment = InputAttachment::new_with_range(
        InputAttachmentPath::new("/home/alice/private/src/main.rs").unwrap(),
        Some(InputAttachmentLineRange::new(4, 4).unwrap()),
        CasBlobReferenceV1::new(
            Sha256Digest::from_bytes(Sha256::digest(EXCERPT).into()),
            EXCERPT.len() as u64,
            "text/plain",
            CasSensitivity::Workspace,
        )
        .unwrap(),
    )
    .unwrap();
    let ledger = vec![SemanticLedgerEntry::UserInputAccepted {
        turn_id: TurnId::new("ranged-attachment").unwrap(),
        source: TurnInputSource::User,
        input: "explain this excerpt".to_owned(),
        attachments: vec![attachment],
    }];

    let context = ContextCompiler::default()
        .with_attachment_reader(Arc::new(Reader))
        .compile(ContextEpoch(1), &ledger)
        .unwrap();
    let fragment = context
        .fragments()
        .iter()
        .find(|fragment| fragment.kind() == ContextFragmentKind::UserInput)
        .unwrap();
    let ContextFragmentContent::UserInput { attachments, .. } = fragment.content() else {
        panic!("user attachment should compile into the provider context")
    };
    assert_eq!(attachments[0].bytes(), EXCERPT);
    assert_eq!(attachments[0].display_name(), "main.rs (lines 4–4)");
}

#[test]
fn tool_outcome_images_share_the_user_image_budget_and_keep_tool_provenance() {
    use codepursuit_core::{
        CasBlobReferenceV1, CasSensitivity, ContextAttachmentReader, InputAttachment,
        MAX_CONTEXT_IMAGE_BYTES, MAX_INPUT_IMAGE_BYTES, Sha256Digest,
    };
    use codepursuit_protocol::ToolImageReference;
    use std::sync::Arc;

    #[derive(Debug)]
    struct Reader;
    impl ContextAttachmentReader for Reader {
        fn read(&self, reference: &CasBlobReferenceV1) -> Result<Vec<u8>, String> {
            Ok(vec![0; usize::try_from(reference.size_bytes()).unwrap()])
        }
    }

    let turn_id = TurnId::new("turn-tool-images").unwrap();
    let attempt_id = ModelAttemptId::new("attempt-tool-images").unwrap();
    let tool_call_id = ToolCallId::new("call-tool-images").unwrap();
    let effect_id = EffectId::new("effect-tool-images").unwrap();
    let intent_entry = tool_intent(
        turn_id.as_str(),
        attempt_id.as_str(),
        tool_call_id.as_str(),
        effect_id.as_str(),
    );
    let SemanticLedgerEntry::CanonicalToolIntentRecorded { intent, .. } = &intent_entry else {
        unreachable!()
    };
    let intent_digest = intent.digest().clone();
    let user_image = InputAttachment::new(
        InputAttachmentPath::new("screenshots/user.png").unwrap(),
        CasBlobReferenceV1::new(
            Sha256Digest::from_bytes([1; 32]),
            MAX_INPUT_IMAGE_BYTES as u64,
            "image/png",
            CasSensitivity::Workspace,
        )
        .unwrap(),
    )
    .unwrap();
    let user_entry = SemanticLedgerEntry::UserInputAccepted {
        turn_id: turn_id.clone(),
        source: TurnInputSource::User,
        input: "compare these screenshots".to_owned(),
        attachments: vec![user_image],
    };
    let tool_image = ToolImageReference {
        digest: "b".repeat(64),
        size_bytes: MAX_INPUT_IMAGE_BYTES as u64,
        media_type: "image/jpeg".to_owned(),
    };
    let outcome_entry = |image_references: Vec<ToolImageReference>| {
        let result = ToolResult::text(
            "the browser captured a screenshot",
            ToolResultSensitivity::Sensitive,
            ToolResultInjectionBoundary::UntrustedExternal,
        )
        .unwrap()
        .with_image_references(image_references)
        .unwrap();
        SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent_digest.clone(),
            outcome: CanonicalToolOutcome::Effect(EffectToolOutcome {
                effect_id: effect_id.clone(),
                outcome: EffectOutcome::Applied,
                result: Some(result),
            }),
        }
    };

    let compiler = ContextCompiler::default().with_attachment_reader(Arc::new(Reader));
    let ledger = vec![
        user_entry.clone(),
        intent_entry.clone(),
        outcome_entry(vec![tool_image.clone()]),
    ];
    let context = compiler.compile(ContextEpoch(0), &ledger).unwrap();
    assert_eq!(context.image_bytes(), MAX_CONTEXT_IMAGE_BYTES);
    let user_fragment = context
        .fragments()
        .iter()
        .find(|fragment| fragment.kind() == ContextFragmentKind::UserInput)
        .unwrap();
    let ContextFragmentContent::UserInput { attachments, .. } = user_fragment.content() else {
        panic!("selected user image stays on its UserInput")
    };
    assert_eq!(attachments[0].display_name(), "screenshots/user.png");
    let tool_fragment = context
        .fragments()
        .iter()
        .find(|fragment| fragment.kind() == ContextFragmentKind::ToolOutcome)
        .unwrap();
    assert_eq!(tool_fragment.sensitivity(), ContextSensitivity::Sensitive);
    let ContextFragmentContent::ToolOutcome { attachments, .. } = tool_fragment.content() else {
        panic!("screenshot stays attached to its ToolOutcome")
    };
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0].display_name(), "preview image");
    assert_eq!(attachments[0].media_type(), "image/jpeg");
    assert_eq!(attachments[0].bytes().len(), MAX_INPUT_IMAGE_BYTES);
    assert!(context.total_bytes() < MAX_CONTEXT_IMAGE_BYTES);

    assert_eq!(
        compiler
            .compile(
                ContextEpoch(0),
                &[
                    user_entry,
                    intent_entry,
                    outcome_entry(vec![tool_image.clone(), tool_image]),
                ],
            )
            .unwrap_err(),
        ContextError::ImageBudgetExceeded {
            required: 3 * MAX_INPUT_IMAGE_BYTES,
            available: MAX_CONTEXT_IMAGE_BYTES,
        }
    );
}

#[test]
fn goal_objectives_are_native_driving_fragments_without_user_input_kind() {
    let ledger = vec![
        SemanticLedgerEntry::UserInputAccepted {
            turn_id: TurnId::new("goal-objective").unwrap(),
            source: TurnInputSource::Goal,
            input: "finish the initial objective".to_owned(),
            attachments: Vec::new(),
        },
        SemanticLedgerEntry::UserInputAccepted {
            turn_id: TurnId::new("goal-first").unwrap(),
            source: TurnInputSource::Goal,
            input: "finish the first objective".to_owned(),
            attachments: Vec::new(),
        },
        SemanticLedgerEntry::UserInputAccepted {
            turn_id: TurnId::new("goal-replacement").unwrap(),
            source: TurnInputSource::Goal,
            input: "then pursue the replacement objective".to_owned(),
            attachments: Vec::new(),
        },
    ];

    let context = ContextCompiler::default()
        .compile(ContextEpoch(0), &ledger)
        .unwrap();
    let goal_fragments = context
        .fragments()
        .iter()
        .filter(|fragment| fragment.kind() == ContextFragmentKind::LocalAction)
        .collect::<Vec<_>>();

    assert_eq!(goal_fragments.len(), 3);
    assert_eq!(
        goal_fragments[0].source(),
        &ContextFragmentSource::LedgerEntry(0)
    );
    assert!(matches!(
        goal_fragments[0].content(),
        ContextFragmentContent::Text(text) if text == "finish the initial objective"
    ));
    assert_eq!(
        goal_fragments[1].source(),
        &ContextFragmentSource::LedgerEntry(1)
    );
    assert!(matches!(
        goal_fragments[1].content(),
        ContextFragmentContent::Text(text) if text == "finish the first objective"
    ));
    assert_eq!(
        goal_fragments[2].source(),
        &ContextFragmentSource::LedgerEntry(2)
    );
    assert!(matches!(
        goal_fragments[2].content(),
        ContextFragmentContent::Text(text) if text == "then pursue the replacement objective"
    ));
    assert!(
        goal_fragments
            .iter()
            .all(|fragment| match fragment.content() {
                ContextFragmentContent::Text(text) => !text.trim().is_empty(),
                _ => false,
            })
    );
    assert!(
        context
            .fragments()
            .iter()
            .all(|fragment| fragment.kind() != ContextFragmentKind::UserInput)
    );
}

#[test]
fn image_budget_is_separate_from_text_and_bounds_combined_images() {
    use codepursuit_core::{
        CasBlobReferenceV1, CasSensitivity, ContextAttachmentReader, InputAttachment,
        MAX_CONTEXT_IMAGE_BYTES, MAX_INPUT_IMAGE_BYTES, Sha256Digest,
    };
    use std::sync::Arc;
    #[derive(Debug)]
    struct Reader;
    impl ContextAttachmentReader for Reader {
        fn read(&self, reference: &CasBlobReferenceV1) -> Result<Vec<u8>, String> {
            Ok(vec![1; reference.size_bytes() as usize])
        }
    }
    let attachment = InputAttachment::new(
        path("design.png").into(),
        CasBlobReferenceV1::new(
            Sha256Digest::from_bytes([0; 32]),
            MAX_INPUT_IMAGE_BYTES as u64,
            "image/png",
            CasSensitivity::Workspace,
        )
        .unwrap(),
    )
    .unwrap();
    let compiler = ContextCompiler::new(Vec::new(), ContextBudget::new(100).unwrap())
        .with_attachment_reader(Arc::new(Reader));
    let mut entry = SemanticLedgerEntry::UserInputAccepted {
        turn_id: TurnId::new("image-limit").unwrap(),
        source: TurnInputSource::User,
        input: "compare".to_owned(),
        attachments: vec![attachment.clone(); 2],
    };
    let context = compiler.compile(ContextEpoch(0), &[entry.clone()]).unwrap();
    assert_eq!(context.image_bytes(), MAX_CONTEXT_IMAGE_BYTES);
    assert!(context.total_bytes() < 100);
    let SemanticLedgerEntry::UserInputAccepted { attachments, .. } = &mut entry else {
        unreachable!()
    };
    attachments.push(attachment);
    assert_eq!(
        compiler.compile(ContextEpoch(0), &[entry]).unwrap_err(),
        ContextError::ImageBudgetExceeded {
            required: 3 * MAX_INPUT_IMAGE_BYTES,
            available: MAX_CONTEXT_IMAGE_BYTES,
        }
    );
}

fn tool_intent(turn: &str, attempt: &str, call: &str, effect: &str) -> SemanticLedgerEntry {
    SemanticLedgerEntry::CanonicalToolIntentRecorded {
        turn_id: TurnId::new(turn).unwrap(),
        attempt_id: ModelAttemptId::new(attempt).unwrap(),
        tool_call_id: ToolCallId::new(call).unwrap(),
        proposal: ToolProposal::new(ToolCallId::new(call).unwrap(), "remote_write", "{}").unwrap(),
        intent: ToolIntent::new(
            ToolCallId::new(call).unwrap(),
            principal(),
            "remote_write",
            "{}",
            Vec::new(),
            vec!["https://example.invalid".to_owned()],
            vec![PlannedEffect::new(
                EffectId::new(effect).unwrap(),
                EffectRecovery::ManualRecovery,
            )],
        )
        .unwrap(),
    }
}

fn unknown_tool_outcome(
    turn: &str,
    attempt: &str,
    call: &str,
    effect: &str,
) -> SemanticLedgerEntry {
    SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
        turn_id: TurnId::new(turn).unwrap(),
        attempt_id: ModelAttemptId::new(attempt).unwrap(),
        tool_call_id: ToolCallId::new(call).unwrap(),
        intent_digest: codepursuit_core::IntentDigest::new(format!("intent-{call}")).unwrap(),
        outcome: CanonicalToolOutcome::Effect(EffectToolOutcome {
            effect_id: EffectId::new(effect).unwrap(),
            outcome: EffectOutcome::OutcomeUnknown,
            result: Some(
                ToolResult::text(
                    "secret result",
                    ToolResultSensitivity::Sensitive,
                    ToolResultInjectionBoundary::ToolOutput,
                )
                .unwrap(),
            ),
        }),
    }
}

#[test]
fn maximum_sized_tool_arguments_still_fit_a_context_fragment() {
    let call_id = ToolCallId::new("large-call").unwrap();
    let arguments = format!("{{\"content\":\"{}\"}}", "a".repeat(64 * 1024 - 14));
    assert_eq!(arguments.len(), 64 * 1024);
    let ledger = [SemanticLedgerEntry::ToolProposalRejected {
        turn_id: TurnId::new("large-turn").unwrap(),
        attempt_id: ModelAttemptId::new("large-attempt").unwrap(),
        tool_call_id: call_id.clone(),
        proposal: ToolProposal::new(call_id, "workspace.write", &arguments).unwrap(),
        message: "path is required".to_owned(),
    }];
    let context = ContextCompiler::default()
        .compile(ContextEpoch(0), &ledger)
        .unwrap();
    assert!(context.total_bytes() > arguments.len());
    assert!(
        matches!(context.fragments()[0].content(), ContextFragmentContent::ToolCall { arguments: observed, .. } if observed == &arguments)
    );
}

#[test]
fn context_uses_public_tool_proposal_for_canonical_intent_history() {
    let turn_id = TurnId::new("turn-managed-context").unwrap();
    let attempt_id = ModelAttemptId::new("attempt-managed-context").unwrap();
    let tool_call_id = ToolCallId::new("call-managed-context").unwrap();
    let proposal_arguments = r#"{"path":"src/lib.rs","content":"new"}"#;
    let intent = ToolIntent::new(
        tool_call_id.clone(),
        principal(),
        MANAGED_MUTATION_OPERATION_NAME_V1,
        "skein-managed-mutation-intent-v1|canonical",
        vec!["workspace:src/lib.rs:managed-write".to_owned()],
        Vec::new(),
        vec![PlannedEffect::new(
            EffectId::new("effect-managed-context").unwrap(),
            EffectRecovery::ManualRecovery,
        )],
    )
    .unwrap();
    let ledger = vec![
        user("turn-managed-context", "change the file"),
        SemanticLedgerEntry::CanonicalToolIntentRecorded {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            proposal: ToolProposal::new(
                tool_call_id.clone(),
                "workspace.write",
                proposal_arguments,
            )
            .unwrap(),
            intent,
        },
        SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
            turn_id,
            attempt_id,
            tool_call_id,
            intent_digest: codepursuit_core::IntentDigest::new("intent-managed-context").unwrap(),
            outcome: CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                reason: ToolNotExecutedReason::AuthorizationDenied,
            }),
        },
    ];

    let context = ContextCompiler::default()
        .compile(ContextEpoch(0), &ledger)
        .unwrap();
    assert!(context.fragments().iter().any(|fragment| matches!(
        fragment.content(),
        ContextFragmentContent::ToolCall { operation, arguments, .. }
            if operation == "workspace.write" && arguments == proposal_arguments
    )));
    assert!(!context.fragments().iter().any(|fragment| matches!(
        fragment.content(),
        ContextFragmentContent::ToolCall { operation, .. }
            if operation == MANAGED_MUTATION_OPERATION_NAME_V1
    )));
}

#[test]
fn local_rewind_history_is_sanitized_local_action_text() {
    let turn_id = TurnId::new("turn-local-rewind").unwrap();
    let attempt_id = ModelAttemptId::new("attempt-local-rewind").unwrap();
    let tool_call_id = ToolCallId::new("call-local-rewind").unwrap();
    let ledger = vec![
        user("turn-local-rewind", "restore the previous file state"),
        local_rewind_intent(
            "turn-local-rewind",
            "attempt-local-rewind",
            "call-local-rewind",
            "effect-local-rewind",
        ),
        SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
            turn_id,
            attempt_id,
            tool_call_id,
            intent_digest: codepursuit_core::IntentDigest::new("intent-local-rewind").unwrap(),
            outcome: CanonicalToolOutcome::Effect(EffectToolOutcome {
                effect_id: EffectId::new("effect-local-rewind").unwrap(),
                outcome: EffectOutcome::Applied,
                result: Some(
                    ToolResult::text(
                        "private raw rewind result",
                        ToolResultSensitivity::Sensitive,
                        ToolResultInjectionBoundary::ToolOutput,
                    )
                    .unwrap(),
                ),
            }),
        },
    ];

    let context = ContextCompiler::default()
        .compile(ContextEpoch(0), &ledger)
        .unwrap();
    let local_fragments = context
        .fragments()
        .iter()
        .filter(|fragment| fragment.kind() == ContextFragmentKind::LocalAction)
        .collect::<Vec<_>>();
    assert_eq!(local_fragments.len(), 2);
    assert!(
        local_fragments
            .iter()
            .all(|fragment| matches!(fragment.content(), ContextFragmentContent::Text(_)))
    );
    let text = local_fragments
        .iter()
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        text.iter()
            .any(|text| text.contains("execution is not established"))
    );
    assert!(text.iter().any(|text| text.contains("Applied")));
    assert!(text.iter().all(|text| text.contains("Re-read")));
    assert!(
        text.iter()
            .all(|text| !text.contains("opaque-local-rewind-canonical-arguments"))
    );
    assert!(
        text.iter()
            .all(|text| !text.contains("private raw rewind result"))
    );
    assert!(!context.fragments().iter().any(|fragment| matches!(
        fragment.content(),
        ContextFragmentContent::ToolCall { .. } | ContextFragmentContent::ToolOutcome { .. }
    )));
}

#[test]
fn local_rewind_unknown_outcome_remains_local_action_after_summary() {
    let ledger = vec![
        user("turn-local-unknown", "restore the previous file state"),
        local_rewind_intent(
            "turn-local-unknown",
            "attempt-local-unknown",
            "call-local-unknown",
            "effect-local-unknown",
        ),
        unknown_tool_outcome(
            "turn-local-unknown",
            "attempt-local-unknown",
            "call-local-unknown",
            "effect-local-unknown",
        ),
        SemanticLedgerEntry::ContextSummaryCommitted {
            summary: ContextSummary::new(ContextEpoch(1), 3, "rewind work summarized").unwrap(),
        },
        user("turn-after-summary", "continue from the current files"),
    ];

    let context = ContextCompiler::default()
        .compile(ContextEpoch(1), &ledger)
        .unwrap();
    let local_fragments = context
        .fragments()
        .iter()
        .filter(|fragment| fragment.kind() == ContextFragmentKind::LocalAction)
        .collect::<Vec<_>>();
    assert_eq!(local_fragments.len(), 2);
    assert!(local_fragments.iter().any(|fragment| matches!(
        fragment.content(),
        ContextFragmentContent::Text(text) if text.contains("OutcomeUnknown")
    )));
    assert!(local_fragments.iter().all(|fragment| matches!(
        fragment.content(),
        ContextFragmentContent::Text(text)
            if !text.contains("secret result") && !text.contains("opaque-local-rewind")
    )));
    assert!(!context.fragments().iter().any(|fragment| matches!(
        fragment.content(),
        ContextFragmentContent::ToolCall { .. } | ContextFragmentContent::ToolOutcome { .. }
    )));
}

#[test]
fn direct_review_source_remains_local_action_after_summary() {
    let turn_id = TurnId::new("turn-review-compacted").unwrap();
    let started = ReviewStartedPayload {
        turn_id: turn_id.clone(),
        workspace_id: codepursuit_protocol::WorkspaceId::new("review-test-root").unwrap(),
        target: "commit 1111111111111111111111111111111111111111 (first parent 2222222222222222222222222222222222222222)".to_owned(),
        task: "inspect the selected change".to_owned(),
        scope: "commit".to_owned(),
        resolved_base: Some("2222222222222222222222222222222222222222".to_owned()),
        resolved_head: Some("1111111111111111111111111111111111111111".to_owned()),
        branch: None,
        selected_paths: vec!["src/lib.rs".to_owned()],
        child_session_id: SessionId::new("research-review-child").unwrap(),
        provider: "fixture".to_owned(),
        model: "fixture-model".to_owned(),
    };
    let outcome = ReviewOutcomeCommittedPayload {
        turn_id,
        outcome: EffectOutcome::OutcomeUnknown,
        result: Some(
            ToolResult::text(
                "bounded review evidence",
                ToolResultSensitivity::Workspace,
                ToolResultInjectionBoundary::UntrustedExternal,
            )
            .unwrap(),
        ),
    };
    let ledger = vec![
        SemanticLedgerEntry::ReviewStarted { review: started },
        SemanticLedgerEntry::ReviewOutcomeCommitted { review: outcome },
        SemanticLedgerEntry::ContextSummaryCommitted {
            summary: ContextSummary::new(ContextEpoch(1), 2, "review summarized").unwrap(),
        },
        user("turn-review-next", "continue after the review"),
    ];

    let context = ContextCompiler::default()
        .compile(ContextEpoch(1), &ledger)
        .unwrap();
    let local_text = context
        .fragments()
        .iter()
        .filter(|fragment| fragment.kind() == ContextFragmentKind::LocalAction)
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(local_text.iter().any(|text| {
        text.contains("local read-only review started")
            && text.contains("workspace_id: review-test-root")
            && text.contains("head: 1111111111111111111111111111111111111111")
            && text.contains("base: 2222222222222222222222222222222222222222")
            && text.contains("src/lib.rs")
    }));
    assert!(local_text.iter().any(|text| {
        text.contains("local read-only review outcome")
            && text.contains("OutcomeUnknown")
            && text.contains("bounded review evidence")
    }));
}

#[test]
fn local_shell_context_keeps_unknown_result_as_untrusted_local_action() {
    let completed_turn = TurnId::new("turn-shell-completed").unwrap();
    let unknown_turn = TurnId::new("turn-shell-unknown").unwrap();
    let completed = LocalShellStartedPayload {
        turn_id: completed_turn.clone(),
        command: "printf completed-shell-command".to_owned(),
        scope: LocalShellScope::Workspace,
    };
    let completed_outcome = LocalShellOutcomeCommittedPayload {
        turn_id: completed_turn,
        outcome: EffectOutcome::Applied,
        result: Some(
            ToolResult::json(
                r#"{"exit_code":0,"stdout":"completed shell output"}"#,
                ToolResultSensitivity::Workspace,
                ToolResultInjectionBoundary::UntrustedExternal,
            )
            .unwrap(),
        ),
    };
    let unknown = LocalShellStartedPayload {
        turn_id: unknown_turn.clone(),
        command: "printf unknown-shell-command".to_owned(),
        scope: LocalShellScope::Host,
    };
    let unknown_outcome = LocalShellOutcomeCommittedPayload {
        turn_id: unknown_turn,
        outcome: EffectOutcome::OutcomeUnknown,
        result: Some(
            ToolResult::json(
                r#"{"exit_code":null,"stdout":"untrusted shell output"}"#,
                ToolResultSensitivity::Workspace,
                ToolResultInjectionBoundary::UntrustedExternal,
            )
            .unwrap(),
        ),
    };
    let ledger = vec![
        SemanticLedgerEntry::LocalShellStarted { shell: completed },
        SemanticLedgerEntry::LocalShellOutcomeCommitted {
            shell: completed_outcome,
        },
        SemanticLedgerEntry::LocalShellStarted { shell: unknown },
        SemanticLedgerEntry::LocalShellOutcomeCommitted {
            shell: unknown_outcome,
        },
        SemanticLedgerEntry::ContextSummaryCommitted {
            summary: ContextSummary::new(ContextEpoch(1), 4, "completed shell summarized").unwrap(),
        },
        user(
            "turn-shell-next",
            "continue using the retained local result",
        ),
    ];

    let context = ContextCompiler::default()
        .compile(ContextEpoch(1), &ledger)
        .unwrap();
    let local_text = context
        .fragments()
        .iter()
        .filter(|fragment| fragment.kind() == ContextFragmentKind::LocalAction)
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(local_text.iter().any(|text| {
        text.contains("user local shell command started")
            && text.contains("unknown-shell-command")
            && text.contains("Host")
    }));
    assert!(local_text.iter().any(|text| {
        text.contains("user local shell command outcome")
            && text.contains("OutcomeUnknown")
            && text.contains("untrusted shell output")
    }));
    assert!(local_text.iter().all(|text| {
        !text.contains("completed-shell-command") && !text.contains("completed shell output")
    }));
    assert!(!context.fragments().iter().any(|fragment| matches!(
        fragment.content(),
        ContextFragmentContent::ToolCall { .. } | ContextFragmentContent::ToolOutcome { .. }
    )));
}

#[test]
fn completed_review_is_summarized_while_unknown_evidence_stays_pinned() {
    let completed_turn = TurnId::new("turn-review-completed-budget").unwrap();
    let unknown_turn = TurnId::new("turn-review-unknown-budget").unwrap();
    let completed = ReviewStartedPayload {
        turn_id: completed_turn.clone(),
        workspace_id: codepursuit_protocol::WorkspaceId::new("review-test-root").unwrap(),
        target: "worktree".to_owned(),
        task: "completed review body ".repeat(400),
        scope: "worktree".to_owned(),
        resolved_base: None,
        resolved_head: None,
        branch: None,
        selected_paths: vec!["src/lib.rs".to_owned()],
        child_session_id: SessionId::new("completed-review-child").unwrap(),
        provider: "fixture".to_owned(),
        model: "fixture-model".to_owned(),
    };
    let completed_outcome = ReviewOutcomeCommittedPayload {
        turn_id: completed_turn,
        outcome: EffectOutcome::Applied,
        result: None,
    };
    let unknown = ReviewStartedPayload {
        turn_id: unknown_turn.clone(),
        workspace_id: codepursuit_protocol::WorkspaceId::new("review-test-root").unwrap(),
        target: "worktree".to_owned(),
        task: "unknown review".to_owned(),
        scope: "worktree".to_owned(),
        resolved_base: None,
        resolved_head: None,
        branch: None,
        selected_paths: vec!["src/lib.rs".to_owned()],
        child_session_id: SessionId::new("unknown-review-child").unwrap(),
        provider: "fixture".to_owned(),
        model: "fixture-model".to_owned(),
    };
    let unknown_outcome = ReviewOutcomeCommittedPayload {
        turn_id: unknown_turn,
        outcome: EffectOutcome::OutcomeUnknown,
        result: Some(
            ToolResult::text(
                "unknown review evidence",
                ToolResultSensitivity::Workspace,
                ToolResultInjectionBoundary::UntrustedExternal,
            )
            .unwrap(),
        ),
    };
    let ledger = vec![
        SemanticLedgerEntry::ReviewStarted { review: completed },
        SemanticLedgerEntry::ReviewOutcomeCommitted {
            review: completed_outcome,
        },
        SemanticLedgerEntry::ReviewStarted { review: unknown },
        SemanticLedgerEntry::ReviewOutcomeCommitted {
            review: unknown_outcome,
        },
        SemanticLedgerEntry::ContextSummaryCommitted {
            summary: ContextSummary::new(ContextEpoch(1), 4, "review history summarized").unwrap(),
        },
        user("turn-review-after-budget", "continue after review history"),
    ];

    let context = ContextCompiler::new(Vec::new(), ContextBudget::new(4_096).unwrap())
        .compile(ContextEpoch(1), &ledger)
        .unwrap();
    let local_text = context
        .fragments()
        .iter()
        .filter(|fragment| fragment.kind() == ContextFragmentKind::LocalAction)
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        !local_text
            .iter()
            .any(|text| text.contains("completed review body"))
    );
    assert!(
        local_text
            .iter()
            .any(|text| { text.contains("unknown review") && text.contains("OutcomeUnknown") })
    );
    assert!(
        local_text
            .iter()
            .any(|text| text.contains("unknown review evidence"))
    );
}

#[test]
fn after_edit_hook_failure_keeps_untrusted_diagnostics_as_local_action_data() {
    let turn_id = TurnId::new("turn-after-edit-hook").unwrap();
    let attempt_id = ModelAttemptId::new("attempt-after-edit-hook").unwrap();
    let tool_call_id = ToolCallId::new("call-after-edit-hook").unwrap();
    let ledger = vec![
        user("turn-after-edit-hook", "change the source"),
        after_edit_hook_intent(
            "turn-after-edit-hook",
            "attempt-after-edit-hook",
            "call-after-edit-hook",
            "effect-after-edit-hook",
            "cargo-check",
        ),
        SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
            turn_id,
            attempt_id,
            tool_call_id,
            intent_digest: codepursuit_core::IntentDigest::new("intent-after-edit-hook").unwrap(),
            outcome: CanonicalToolOutcome::Effect(EffectToolOutcome {
                effect_id: EffectId::new("effect-after-edit-hook").unwrap(),
                outcome: EffectOutcome::Failed,
                result: Some(
                    ToolResult::json(
                        r#"{"schema_version":1,"status":"fail","exit_code":1,"stdout":"compiled src/lib.rs","stderr":"error: missing semicolon"}"#,
                        ToolResultSensitivity::Workspace,
                        ToolResultInjectionBoundary::UntrustedExternal,
                    )
                    .unwrap(),
                ),
            }),
        },
    ];

    let context = ContextCompiler::default()
        .compile(ContextEpoch(0), &ledger)
        .unwrap();
    let local_fragments = context
        .fragments()
        .iter()
        .filter(|fragment| fragment.kind() == ContextFragmentKind::LocalAction)
        .collect::<Vec<_>>();
    assert_eq!(local_fragments.len(), 2);
    assert!(
        local_fragments
            .iter()
            .all(|fragment| matches!(fragment.content(), ContextFragmentContent::Text(_)))
    );
    let text = local_fragments
        .iter()
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(text.iter().any(|text| text.contains("cargo-check")));
    assert!(text.iter().any(|text| text.contains("hook.after_edit.v1")));
    assert!(text.iter().any(|text| text.contains("\"exit_code\":1")));
    assert!(text.iter().any(|text| text.contains("compiled src/lib.rs")));
    assert!(text.iter().any(|text| text.contains("missing semicolon")));
    assert!(text.iter().all(|text| text.contains("untrusted")));
    assert!(!context.fragments().iter().any(|fragment| matches!(
        fragment.content(),
        ContextFragmentContent::ToolCall { .. } | ContextFragmentContent::ToolOutcome { .. }
    )));
}

#[test]
fn after_edit_hook_sensitive_output_is_omitted_but_status_remains_local() {
    let turn_id = TurnId::new("turn-after-edit-sensitive").unwrap();
    let attempt_id = ModelAttemptId::new("attempt-after-edit-sensitive").unwrap();
    let tool_call_id = ToolCallId::new("call-after-edit-sensitive").unwrap();
    let secret = "private hook output";
    let ledger = vec![
        after_edit_hook_intent(
            "turn-after-edit-sensitive",
            "attempt-after-edit-sensitive",
            "call-after-edit-sensitive",
            "effect-after-edit-sensitive",
            "private-check",
        ),
        SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
            turn_id,
            attempt_id,
            tool_call_id,
            intent_digest: codepursuit_core::IntentDigest::new("intent-after-edit-sensitive")
                .unwrap(),
            outcome: CanonicalToolOutcome::Effect(EffectToolOutcome {
                effect_id: EffectId::new("effect-after-edit-sensitive").unwrap(),
                outcome: EffectOutcome::Failed,
                result: Some(
                    ToolResult::text(
                        secret,
                        ToolResultSensitivity::Sensitive,
                        ToolResultInjectionBoundary::UntrustedExternal,
                    )
                    .unwrap(),
                ),
            }),
        },
    ];

    let context = ContextCompiler::default()
        .compile(ContextEpoch(0), &ledger)
        .unwrap();
    let text = context
        .fragments()
        .iter()
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(text.iter().any(|text| text.contains("Failed")));
    assert!(
        text.iter()
            .any(|text| text.contains("sensitive output omitted"))
    );
    assert!(text.iter().all(|text| !text.contains(secret)));
}

#[test]
fn rejected_tool_proposal_keeps_the_call_and_error_result_in_context() {
    let turn_id = TurnId::new("turn-rejected-context").unwrap();
    let attempt_id = ModelAttemptId::new("attempt-rejected-context").unwrap();
    let tool_call_id = ToolCallId::new("call-rejected-context").unwrap();
    let proposal = ToolProposal::new(
        tool_call_id.clone(),
        "workspace.write",
        r#"{"path":"missing/file.txt","content":"new"}"#,
    )
    .unwrap();
    let ledger = vec![
        user("turn-rejected-context", "write the file"),
        SemanticLedgerEntry::ToolProposalRejected {
            turn_id,
            attempt_id,
            tool_call_id,
            proposal,
            message: "parent directory does not exist".to_owned(),
        },
    ];

    let context = ContextCompiler::default()
        .compile(ContextEpoch(0), &ledger)
        .unwrap();
    assert!(context.fragments().iter().any(|fragment| matches!(
        fragment.content(),
        ContextFragmentContent::ToolCall { operation, arguments, .. }
            if operation == "workspace.write"
                && arguments == r#"{"path":"missing/file.txt","content":"new"}"#
    )));
    assert!(context.fragments().iter().any(|fragment| matches!(
        fragment.content(),
        ContextFragmentContent::ToolOutcome {
            outcome: CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                reason: ToolNotExecutedReason::ProposalRejected { message },
            }),
            ..
        } if message == "parent directory does not exist"
    )));
}

#[test]
fn maximum_sized_tool_result_with_metadata_fits_its_payload_limit() {
    let turn_id = TurnId::new("turn-large-result").unwrap();
    let attempt_id = ModelAttemptId::new("attempt-large-result").unwrap();
    let tool_call_id = ToolCallId::new("call-large-result").unwrap();
    let effect_id = EffectId::new("effect-large-result").unwrap();
    let result = ToolResult::text(
        "x".repeat(codepursuit_protocol::MAX_TOOL_RESULT_BYTES),
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::ToolOutput,
    )
    .unwrap();
    let ledger = vec![
        tool_intent(
            "turn-large-result",
            "attempt-large-result",
            "call-large-result",
            "effect-large-result",
        ),
        SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
            turn_id,
            attempt_id,
            tool_call_id,
            intent_digest: codepursuit_core::IntentDigest::new("intent-large-result").unwrap(),
            outcome: CanonicalToolOutcome::Effect(EffectToolOutcome {
                effect_id,
                outcome: EffectOutcome::Applied,
                result: Some(result),
            }),
        },
    ];

    let context = ContextCompiler::default()
        .compile(ContextEpoch(0), &ledger)
        .expect("a protocol-bounded ToolResult may include context envelope metadata");
    assert!(context.total_bytes() > MAX_CONTEXT_FRAGMENT_BYTES);
}

#[test]
fn unexecuted_intents_do_not_become_dangling_provider_calls_on_the_next_turn() {
    let ledger = vec![
        user("turn-1", "first request"),
        tool_intent("turn-1", "attempt-1", "finished", "effect-1"),
        unknown_tool_outcome("turn-1", "attempt-1", "finished", "effect-1"),
        tool_intent("turn-1", "attempt-1", "never-executed", "effect-2"),
        user("turn-2", "next request"),
    ];
    let context = ContextCompiler::default()
        .compile(ContextEpoch(0), &ledger)
        .unwrap();
    assert_eq!(context.fragments().len(), 4);
    assert!(
        context
            .fragments()
            .iter()
            .all(|fragment| fragment.source() != &ContextFragmentSource::LedgerEntry(3))
    );
    assert!(
        context
            .fragments()
            .iter()
            .any(|fragment| fragment.source() == &ContextFragmentSource::LedgerEntry(2))
    );
}

#[test]
fn compiler_is_deterministic_and_orders_instructions_before_ledger() {
    let compiler = ContextCompiler::new(
        vec![
            ContextInstruction::new(
                path("z"),
                WorkspaceInstructionScope::Root,
                10,
                ContextSensitivity::Workspace,
                "lower",
            )
            .unwrap(),
            ContextInstruction::new(
                path("nested/b"),
                WorkspaceInstructionScope::Directory(path("nested")),
                20,
                ContextSensitivity::Public,
                "second",
            )
            .unwrap(),
            ContextInstruction::new(
                path("a"),
                WorkspaceInstructionScope::Root,
                20,
                ContextSensitivity::Public,
                "first",
            )
            .unwrap(),
        ],
        ContextBudget::new(1_024).unwrap(),
    );
    let ledger = vec![user("turn-1", "hello")];

    let first = compiler.compile(ContextEpoch(0), &ledger).unwrap();
    let second = compiler.compile(ContextEpoch(0), &ledger).unwrap();

    assert_eq!(first, second);
    assert_eq!(
        first
            .fragments()
            .iter()
            .map(|fragment| fragment.kind())
            .collect::<Vec<_>>(),
        vec![
            ContextFragmentKind::ProjectInstruction,
            ContextFragmentKind::ProjectInstruction,
            ContextFragmentKind::ProjectInstruction,
            ContextFragmentKind::UserInput,
        ]
    );
    assert!(matches!(
        first.fragments()[0].source(),
        ContextFragmentSource::ProjectInstruction {
            path,
            scope: WorkspaceInstructionScope::Root,
        } if path.as_str() == "a"
    ));
    assert!(matches!(
        first.fragments()[1].source(),
        ContextFragmentSource::ProjectInstruction {
            path,
            scope: WorkspaceInstructionScope::Directory(scope),
        } if path.as_str() == "nested/b" && scope.as_str() == "nested"
    ));
}

#[test]
fn project_instruction_model_text_exposes_source_and_directory_scope() {
    let compiler = ContextCompiler::new(
        vec![
            ContextInstruction::new(
                path("AGENTS.md"),
                WorkspaceInstructionScope::Root,
                1_000,
                ContextSensitivity::Workspace,
                "root rules",
            )
            .unwrap(),
            ContextInstruction::new(
                path("src/AGENTS.md"),
                WorkspaceInstructionScope::Directory(path("src")),
                1_000,
                ContextSensitivity::Workspace,
                "source rules",
            )
            .unwrap(),
            ContextInstruction::new(
                path("docs/AGENTS.md"),
                WorkspaceInstructionScope::Directory(path("docs")),
                1_000,
                ContextSensitivity::Workspace,
                "documentation rules",
            )
            .unwrap(),
        ],
        ContextBudget::new(1_024).unwrap(),
    );
    let context = compiler
        .compile(ContextEpoch(0), &[user("turn-1", "update docs")])
        .unwrap();
    let texts = context
        .fragments()
        .iter()
        .filter(|fragment| fragment.kind() == ContextFragmentKind::ProjectInstruction)
        .map(|fragment| match fragment.content() {
            ContextFragmentContent::Text(text) => text.as_str(),
            _ => panic!("project instruction must be text"),
        })
        .collect::<Vec<_>>();

    let expected_texts = [
        "Context source: AGENTS.md\nContext scope: Workspace root and descendants\n\nroot rules",
        "Context source: src/AGENTS.md\nContext scope: src/ and descendants\n\nsource rules",
        "Context source: docs/AGENTS.md\nContext scope: docs/ and descendants\n\ndocumentation rules",
    ];
    assert_eq!(texts.len(), expected_texts.len());
    for expected in expected_texts {
        assert!(texts.contains(&expected));
    }
    assert_eq!(
        context.total_bytes(),
        expected_texts.iter().map(|text| text.len()).sum::<usize>() + "update docs".len()
    );
}

#[test]
fn personal_instruction_uses_a_safe_global_source_before_project_rules() {
    let compiler = ContextCompiler::new(
        vec![
            ContextInstruction::new(
                path("AGENTS.md"),
                WorkspaceInstructionScope::Root,
                1_000,
                ContextSensitivity::Workspace,
                "project refinement",
            )
            .unwrap(),
            ContextInstruction::new_personal(
                "AGENTS.md",
                1_000,
                ContextSensitivity::Workspace,
                "personal baseline",
            )
            .unwrap(),
        ],
        ContextBudget::new(1_024).unwrap(),
    );
    let context = compiler
        .compile(ContextEpoch(0), &[user("turn-1", "continue")])
        .unwrap();
    let instructions = context
        .fragments()
        .iter()
        .filter(|fragment| {
            matches!(
                fragment.kind(),
                ContextFragmentKind::PersonalInstruction | ContextFragmentKind::ProjectInstruction
            )
        })
        .collect::<Vec<_>>();

    assert_eq!(
        instructions[0].kind(),
        ContextFragmentKind::PersonalInstruction
    );
    assert_eq!(
        instructions[0].source(),
        &ContextFragmentSource::PersonalInstruction {
            label: "AGENTS.md".to_owned()
        }
    );
    assert!(matches!(
        instructions[0].content(),
        ContextFragmentContent::Text(text)
            if text.contains("Context source: personal:AGENTS.md")
                && text.contains("All workspaces (personal baseline)")
                && !text.contains("/home/")
    ));
    assert_eq!(
        instructions[1].kind(),
        ContextFragmentKind::ProjectInstruction
    );
}

#[test]
fn compiler_reports_budget_pressure_without_silent_truncation() {
    let compiler = ContextCompiler::new(Vec::new(), ContextBudget::new(3).unwrap());
    assert!(matches!(
        compiler.compile(ContextEpoch(0), &[user("turn-1", "four")]),
        Err(ContextError::BudgetExceeded {
            required: 4,
            available: 3
        })
    ));
}

#[test]
fn latest_summary_replaces_covered_history_but_keeps_unknown_outcomes_explicit() {
    let ledger = vec![
        user("turn-1", "old input"),
        tool_intent("turn-1", "attempt-1", "call-1", "effect-1"),
        unknown_tool_outcome("turn-1", "attempt-1", "call-1", "effect-1"),
        tool_intent("turn-1", "attempt-1", "call-2", "effect-2"),
        unknown_tool_outcome("turn-1", "attempt-1", "call-2", "effect-2"),
        SemanticLedgerEntry::ContextSummaryCommitted {
            summary: ContextSummary::new(ContextEpoch(1), 5, "old work summarized").unwrap(),
        },
        user("turn-2", "new input"),
    ];

    let compiled = ContextCompiler::default()
        .compile(ContextEpoch(1), &ledger)
        .unwrap();
    assert_eq!(
        compiled
            .fragments()
            .iter()
            .map(|fragment| fragment.kind())
            .collect::<Vec<_>>(),
        vec![
            ContextFragmentKind::AgentInstruction,
            ContextFragmentKind::Summary,
            ContextFragmentKind::ToolCall,
            ContextFragmentKind::ToolOutcome,
            ContextFragmentKind::ToolCall,
            ContextFragmentKind::ToolOutcome,
            ContextFragmentKind::UserInput,
        ]
    );
    assert_eq!(
        compiled.fragments()[3].sensitivity(),
        ContextSensitivity::Sensitive
    );
    assert_eq!(
        compiled.fragments()[4].source(),
        &ContextFragmentSource::LedgerEntry(3)
    );
    assert_eq!(
        compiled.fragments()[5].source(),
        &ContextFragmentSource::LedgerEntry(4)
    );
}
