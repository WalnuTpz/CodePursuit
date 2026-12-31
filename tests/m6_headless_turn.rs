use codepursuit::{
    BuiltinToolError, BuiltinToolExecutor, BuiltinToolPlanner, BuiltinToolPolicy,
    CancellableProviderPort, CliOptions, DispatchCancellation, ExternalApprovalBinding,
    InterfaceEnvelope, ManagedWriteCommandIds, ManagedWriteRuntime, PROCESS_OUTPUT_READ_OPERATION,
    PROCESS_RUN_OPERATION, Product, ProductConfig, RunExit, RuntimeCommand, SessionApproval,
    SessionRuntime, SessionRuntimeError, USER_ASK_OPERATION, VERIFICATION_RUN_OPERATION,
    WORKSPACE_DELETE_OPERATION, WORKSPACE_GLOB_OPERATION, WORKSPACE_PATCH_OPERATION,
    WORKSPACE_READ_OPERATION, WORKSPACE_WRITE_OPERATION, WorkspaceInstructionPolicy, durable_batch,
    encode_command_jsonl, encode_external_approval_command_jsonl, serve_cli, serve_headless,
    serve_headless_with_approval_binding, snapshot_jsonl,
};
use codepursuit_core::{
    AccountProfileIdentity, AuthorizationDecision, BUILTIN_TOOL_PRINCIPAL_ID_V1, CasSensitivity,
    ContextFragmentContent, EffectRecovery, InputAttachmentPath, InputAttachmentSelection,
    IntentDigest, JournalCommit, MANAGED_MUTATION_OPERATION_NAME_V1, ManagedMutationConflictReason,
    ManagedMutationOperation, ManagedMutationPhase, PlannedEffect, ProviderApiSurfaceV1,
    ProviderCancellationOutcome, ProviderEndpointV1, ProviderKind, ProviderModelIdentity,
    ProviderPort, ProviderRequest, ProviderTargetV1, ProviderTerminal,
    ProviderTransportOptionsFingerprint, ReducerAction, ReducerCommand, ReducerEvent,
    RuntimePortError, SemanticLedgerEntry, ToolEffectPhase, ToolIntent, ToolIntentBindingV1,
    ToolPrincipal, ToolPrincipalKind, ToolProposal, TurnTerminalState,
};
use codepursuit_platform::{ManagedWorkspace, ProcessExecutionError};
use codepursuit_protocol::{
    ApprovalDecision, AssistantItemId, CanonicalToolOutcome, CommandId, EffectOutcome,
    EventSequence, ModelAttemptId, Revision, SessionId, ToolCallId, TurnId, WorkspaceId,
    WorkspaceMutationId,
};
use codepursuit_storage::{
    MutationBlobInput, PrepareMutationRequest, SessionDescriptor, SqliteRuntimeJournal,
    WorkspaceRelativePathV1,
};
use codepursuit_testkit::{
    FixtureProvider, FixtureProviderEvent, FixtureProviderExchange, FixtureProviderRequest,
};
use std::io::{BufReader, Cursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-m6-headless-{}-{}",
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

fn cas_artifact_count(root: &Path) -> usize {
    std::fs::read_dir(root.join("objects"))
        .expect("bound CAS has an objects directory")
        .map(|entry| {
            entry
                .expect("CAS object entry is readable")
                .metadata()
                .expect("CAS object metadata is readable")
        })
        .filter(std::fs::Metadata::is_file)
        .count()
}

struct RecordingFixtureProvider {
    fixture: FixtureProvider,
    requests: Vec<ProviderRequest>,
    fail_follow_up_dns: bool,
}

#[derive(Clone, Default)]
struct TestCancellation(Arc<AtomicBool>);

impl DispatchCancellation for TestCancellation {
    fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl RecordingFixtureProvider {
    fn new(exchanges: Vec<FixtureProviderExchange>) -> Self {
        Self {
            fixture: FixtureProvider::new(exchanges),
            requests: Vec::new(),
            fail_follow_up_dns: false,
        }
    }

    fn continuation_contains(&self, expected: &str) -> bool {
        self.requests.iter().any(|request| {
            let ProviderRequest::Continue { context, .. } = request else {
                return false;
            };
            context.fragments().iter().any(|fragment| {
                let ContextFragmentContent::ToolOutcome { outcome, .. } = fragment.content() else {
                    return false;
                };
                let CanonicalToolOutcome::Effect(effect) = outcome else {
                    return false;
                };
                effect.outcome == EffectOutcome::Applied
                    && effect
                        .result
                        .as_ref()
                        .is_some_and(|result| result.content().as_str().contains(expected))
            })
        })
    }

    fn start_contains(&self, expected: &str) -> bool {
        self.requests.iter().any(|request| {
            let ProviderRequest::Start { context, .. } = request else {
                return false;
            };
            context.fragments().iter().any(|fragment| {
                matches!(fragment.content(), ContextFragmentContent::Text(text) if text.contains(expected))
            })
        })
    }

    fn continuation_instruction_contains(&self, expected: &str) -> bool {
        self.requests.iter().any(|request| {
            let ProviderRequest::Continue { context, .. } = request else {
                return false;
            };
            context.fragments().iter().any(|fragment| {
                matches!(fragment.content(), ContextFragmentContent::Text(text) if text.contains(expected))
            })
        })
    }

    fn continuation_applied(&self, expected_call: &ToolCallId) -> bool {
        self.requests.iter().any(|request| {
            let ProviderRequest::Continue { context, .. } = request else {
                return false;
            };
            context.fragments().iter().any(|fragment| {
                matches!(
                    fragment.content(),
                    ContextFragmentContent::ToolOutcome {
                        tool_call_id,
                        outcome: CanonicalToolOutcome::Effect(effect),
                        ..
                    } if tool_call_id == expected_call && effect.outcome == EffectOutcome::Applied
                )
            })
        })
    }
}

impl ProviderPort for RecordingFixtureProvider {
    fn send(
        &mut self,
        request: ProviderRequest,
    ) -> Result<Vec<FixtureProviderEvent>, RuntimePortError> {
        if self.fail_follow_up_dns && matches!(&request, ProviderRequest::Continue { .. }) {
            return Err(RuntimePortError::with_kind(
                codepursuit_core::RuntimePortErrorKind::ProviderDispatchNotStarted,
                "Provider DNS resolution failed.",
            ));
        }
        self.requests.push(request.clone());
        ProviderPort::send(&mut self.fixture, request)
    }

    fn cancel(
        &mut self,
        attempt_id: &ModelAttemptId,
    ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
        ProviderPort::cancel(&mut self.fixture, attempt_id)
    }
}

impl CancellableProviderPort for RecordingFixtureProvider {
    type Cancellation = TestCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        TestCancellation::default()
    }
}

fn target() -> ProviderTargetV1 {
    ProviderTargetV1::new(
        ProviderKind::new("fixture").unwrap(),
        ProviderEndpointV1::new("https://fixture.invalid", "/v1", "fixture-destination-v1")
            .unwrap(),
        AccountProfileIdentity::profile("fixture-profile").unwrap(),
        ProviderApiSurfaceV1::new("fixture", "v1").unwrap(),
        ProviderModelIdentity::new("fixture-model").unwrap(),
        ProviderTransportOptionsFingerprint::new("fixture-transport-v1").unwrap(),
    )
}

fn runtime_attempt(session_id: &SessionId, generation: Revision, index: u64) -> ModelAttemptId {
    ModelAttemptId::new(format!(
        "{}:runtime:{}:attempt:{index}",
        session_id.as_str(),
        generation.0
    ))
    .unwrap()
}

fn tool_exchange(
    attempt_id: &ModelAttemptId,
    tool_call_id: &ToolCallId,
    name: &str,
    arguments: &str,
) -> FixtureProviderExchange {
    FixtureProviderExchange {
        expected_request: FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        events: vec![
            FixtureProviderEvent::ToolCallStarted {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                name: name.to_owned(),
            },
            FixtureProviderEvent::ToolArgumentsDelta {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                fragment: arguments.to_owned(),
            },
            FixtureProviderEvent::ToolCallFinalized {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                arguments: arguments.to_owned(),
            },
            FixtureProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: Vec::new(),
                tool_call_ids: vec![tool_call_id.clone()],
            },
            FixtureProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            FixtureProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::completed(),
            },
        ],
    }
}

fn continued_tool_exchange(
    attempt_id: &ModelAttemptId,
    tool_call_id: &ToolCallId,
    name: &str,
    arguments: &str,
) -> FixtureProviderExchange {
    FixtureProviderExchange {
        expected_request: FixtureProviderRequest::Continue {
            attempt_id: attempt_id.clone(),
        },
        events: vec![
            FixtureProviderEvent::ToolCallStarted {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                name: name.to_owned(),
            },
            FixtureProviderEvent::ToolArgumentsDelta {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                fragment: arguments.to_owned(),
            },
            FixtureProviderEvent::ToolCallFinalized {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                arguments: arguments.to_owned(),
            },
            FixtureProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: Vec::new(),
                tool_call_ids: vec![tool_call_id.clone()],
            },
            FixtureProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            FixtureProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::completed(),
            },
        ],
    }
}

fn tool_batch_exchange(
    attempt_id: &ModelAttemptId,
    first: (&ToolCallId, &str, &str),
    second: (&ToolCallId, &str, &str),
) -> FixtureProviderExchange {
    let mut events = Vec::new();
    for (tool_call_id, name, arguments) in [first, second] {
        events.push(FixtureProviderEvent::ToolCallStarted {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            name: name.to_owned(),
        });
        events.push(FixtureProviderEvent::ToolArgumentsDelta {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            fragment: arguments.to_owned(),
        });
        events.push(FixtureProviderEvent::ToolCallFinalized {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            arguments: arguments.to_owned(),
        });
    }
    events.extend([
        FixtureProviderEvent::AssistantProposalAccepted {
            attempt_id: attempt_id.clone(),
            assistant_item_ids: Vec::new(),
            tool_call_ids: vec![first.0.clone(), second.0.clone()],
        },
        FixtureProviderEvent::TransportEnded {
            attempt_id: attempt_id.clone(),
        },
        FixtureProviderEvent::Terminal {
            attempt_id: attempt_id.clone(),
            terminal: ProviderTerminal::completed(),
        },
    ]);
    FixtureProviderExchange {
        expected_request: FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        events,
    }
}

fn final_exchange(
    request: FixtureProviderRequest,
    attempt_id: &ModelAttemptId,
    assistant_id: &str,
) -> FixtureProviderExchange {
    let assistant_item_id = AssistantItemId::new(assistant_id).unwrap();
    FixtureProviderExchange {
        expected_request: request,
        events: vec![
            FixtureProviderEvent::AssistantItemStarted {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
            },
            FixtureProviderEvent::AssistantTextDelta {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
                fragment: "read complete".to_owned(),
            },
            FixtureProviderEvent::AssistantItemFinalized {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
            },
            FixtureProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: vec![assistant_item_id],
                tool_call_ids: Vec::new(),
            },
            FixtureProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            FixtureProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::completed(),
            },
        ],
    }
}

fn commit_seed_action(
    journal: &mut SqliteRuntimeJournal,
    command_id: &str,
    action: ReducerAction,
    ledger: Vec<SemanticLedgerEntry>,
) {
    let state = journal.projection().clone();
    let reduction = codepursuit_core::reduce(
        &state,
        ReducerCommand {
            expected_revision: state.revision(),
            action,
        },
    )
    .unwrap();
    assert_eq!(
        journal
            .commit(
                CommandId::new(command_id).unwrap(),
                state.revision(),
                reduction,
                ledger,
            )
            .unwrap(),
        JournalCommit::Committed
    );
}

struct ConflictedSessionFixture {
    _directory: TestDirectory,
    runtime: SessionRuntime,
    session_id: SessionId,
    workspace_root: PathBuf,
}

fn conflicted_session_fixture() -> ConflictedSessionFixture {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    let target_path = workspace_root.join("target.txt");
    std::fs::write(&target_path, b"old bytes\n").unwrap();
    let database = directory.path().join("runtime.db");
    let cas_root = database.with_extension("db.cas");
    let session_id = SessionId::new("occupied-target-session").unwrap();
    let workspace_id = WorkspaceId::new("occupied-target-workspace").unwrap();
    let turn_id = TurnId::new("occupied-target-turn").unwrap();
    let attempt_id = ModelAttemptId::new("occupied-target-attempt").unwrap();
    let tool_call_id = ToolCallId::new("occupied-target-call").unwrap();
    let effect_id = codepursuit_protocol::EffectId::new("occupied-target-effect").unwrap();
    let mutation_id = WorkspaceMutationId::new("occupied-target-mutation").unwrap();
    let workspace = ManagedWorkspace::open(&workspace_root, workspace_id.clone()).unwrap();
    let relative_target = WorkspaceRelativePathV1::new("target.txt").unwrap();
    let (expected_base, existing) = workspace.snapshot_mutation_base(&relative_target).unwrap();
    let proposed = MutationBlobInput::new(
        b"new bytes\n".to_vec(),
        "text/plain",
        CasSensitivity::Workspace,
    )
    .unwrap();
    let backup = Some(
        MutationBlobInput::new(
            existing.clone().unwrap(),
            "application/octet-stream",
            CasSensitivity::Workspace,
        )
        .unwrap(),
    );
    let provisional = PrepareMutationRequest::new(
        mutation_id.clone(),
        workspace_id.clone(),
        relative_target.clone(),
        ManagedMutationOperation::Replace,
        expected_base.clone(),
        Some(proposed.clone()),
        backup.clone(),
        ToolIntentBindingV1::new(
            session_id.clone(),
            turn_id.clone(),
            attempt_id.clone(),
            tool_call_id.clone(),
            IntentDigest::new("placeholder").unwrap(),
            effect_id.clone(),
        ),
    )
    .unwrap();
    let intent = ToolIntent::new(
        tool_call_id.clone(),
        ToolPrincipal::new(
            ToolPrincipalKind::Builtin,
            BUILTIN_TOOL_PRINCIPAL_ID_V1,
            workspace_id.clone(),
        )
        .unwrap(),
        MANAGED_MUTATION_OPERATION_NAME_V1,
        provisional.record().canonical_intent_arguments(),
        vec!["workspace:target.txt:managed-write".to_owned()],
        Vec::new(),
        vec![PlannedEffect::new(
            effect_id.clone(),
            EffectRecovery::ManualRecovery,
        )],
    )
    .unwrap();
    let request = PrepareMutationRequest::new(
        mutation_id.clone(),
        workspace_id.clone(),
        relative_target,
        ManagedMutationOperation::Replace,
        expected_base,
        Some(proposed),
        backup,
        ToolIntentBindingV1::new(
            session_id.clone(),
            turn_id.clone(),
            attempt_id.clone(),
            tool_call_id.clone(),
            intent.digest().clone(),
            effect_id.clone(),
        ),
    )
    .unwrap();
    let descriptor = SessionDescriptor::new(target(), r#"{"mode":"coding"}"#).unwrap();
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    journal.bind_session_descriptor(&descriptor).unwrap();
    journal.bind_cas_root(&cas_root).unwrap();
    journal.bind_workspace_root(workspace.binding()).unwrap();
    commit_seed_action(
        &mut journal,
        "occupied-target-turn-start",
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            attachments: Vec::new(),
            turn_id: turn_id.clone(),
            source: codepursuit_core::TurnInputSource::User,
            input: "prepare a write".to_owned(),
        }],
    );
    commit_seed_action(
        &mut journal,
        "occupied-target-attempt-start",
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
        Vec::new(),
    );
    commit_seed_action(
        &mut journal,
        "occupied-target-proposal",
        ReducerAction::RecordToolProposal {
            attempt_id: attempt_id.clone(),
            proposal: ToolProposal::new(
                tool_call_id.clone(),
                WORKSPACE_WRITE_OPERATION,
                r#"{"schema_version":1,"path":"target.txt","content":"new bytes\n"}"#,
            )
            .unwrap(),
        },
        Vec::new(),
    );
    commit_seed_action(
        &mut journal,
        "occupied-target-intent",
        ReducerAction::RecordToolIntent {
            attempt_id: attempt_id.clone(),
            intent: intent.clone(),
        },
        vec![SemanticLedgerEntry::CanonicalToolIntentRecorded {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            proposal: ToolProposal::new(
                tool_call_id.clone(),
                WORKSPACE_WRITE_OPERATION,
                r#"{"schema_version":1,"path":"target.txt","content":"new bytes\n"}"#,
            )
            .unwrap(),
            intent: intent.clone(),
        }],
    );
    commit_seed_action(
        &mut journal,
        "occupied-target-authorization",
        ReducerAction::ResolveToolAuthorization {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            decision: AuthorizationDecision::Allowed,
        },
        Vec::new(),
    );
    commit_seed_action(
        &mut journal,
        "occupied-target-approval-request",
        ReducerAction::RequestToolApproval {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            approval_id: codepursuit_protocol::ApprovalId::new("occupied-target-approval").unwrap(),
        },
        Vec::new(),
    );
    commit_seed_action(
        &mut journal,
        "occupied-target-approval",
        ReducerAction::ResolveToolApproval {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            approval_id: codepursuit_protocol::ApprovalId::new("occupied-target-approval").unwrap(),
            decision: ApprovalDecision::AllowOnce,
            rejection_note: None,
        },
        vec![SemanticLedgerEntry::ApprovalResolved {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            approval_id: codepursuit_protocol::ApprovalId::new("occupied-target-approval").unwrap(),
            decision: ApprovalDecision::AllowOnce,
            rejection_note: None,
        }],
    );
    commit_seed_action(
        &mut journal,
        "occupied-target-effect-prepare",
        ReducerAction::PrepareToolEffect {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            effect_id: effect_id.clone(),
        },
        Vec::new(),
    );
    journal
        .prepare_managed_mutation(
            &cas_root,
            CommandId::new("occupied-target-mutation-prepare").unwrap(),
            journal.projection().revision(),
            &request,
        )
        .unwrap();
    std::fs::write(&target_path, b"external conflict\n").unwrap();
    let commands = ManagedWriteCommandIds::new(
        CommandId::new("occupied-target-effect-start").unwrap(),
        CommandId::new("occupied-target-mutation-applied").unwrap(),
        CommandId::new("occupied-target-mutation-finalized").unwrap(),
        CommandId::new("occupied-target-mutation-settlement").unwrap(),
        CommandId::new("occupied-target-effect-outcome").unwrap(),
        CommandId::new("occupied-target-tool-outcome").unwrap(),
        CommandId::new("occupied-target-turn-terminal").unwrap(),
    );
    let conflict = ManagedWriteRuntime::execute_or_recover(
        &mut journal,
        &cas_root,
        &workspace,
        &mutation_id,
        &commands,
        None,
    )
    .unwrap();
    assert!(matches!(
        conflict,
        codepursuit::ManagedWriteOutcome::Conflict {
            reason: ManagedMutationConflictReason::ExpectedBaseChanged,
            ..
        }
    ));
    commit_seed_action(
        &mut journal,
        "occupied-target-turn-failed",
        ReducerAction::FailTurn { reason: None },
        Vec::new(),
    );
    assert_eq!(
        journal.projection().managed_mutation_status(&mutation_id),
        Some(codepursuit_core::ManagedMutationStatus::Conflict)
    );
    drop(journal);
    drop(workspace);
    let runtime = SessionRuntime::open(
        database,
        &workspace_root,
        session_id.clone(),
        workspace_id,
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    ConflictedSessionFixture {
        _directory: directory,
        runtime,
        session_id,
        workspace_root,
    }
}

fn run_headless_command(
    runtime: &mut SessionRuntime,
    provider: &mut RecordingFixtureProvider,
    command: &RuntimeCommand,
    turn_id: Option<TurnId>,
) -> Vec<InterfaceEnvelope> {
    let input = encode_command_jsonl(
        runtime.projection().session_id().clone(),
        turn_id,
        runtime.cursor(),
        command,
    )
    .unwrap();
    let mut output = Vec::new();
    serve_headless(
        runtime,
        provider,
        Cursor::new(input.into_bytes()),
        &mut output,
    )
    .unwrap();
    output_envelopes(&output)
}

#[test]
fn product_replays_loopback_tool_reasoning_after_reopen_without_exposing_it_as_content() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    std::fs::write(workspace_root.join("seed.txt"), "durable loopback note\n").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        const REASONING_CANARY: &str = "N07_LOOPBACK_PRIVATE_REASONING_CANARY";
        for request_index in 0..3 {
            let deadline = Instant::now() + Duration::from_secs(8);
            let (mut socket, _) = loop {
                match listener.accept() {
                    Ok(connection) => break connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            Instant::now() < deadline,
                            "loopback provider request timed out"
                        );
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("loopback provider accept failed: {error}"),
                }
            };
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            socket
                .set_write_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let (headers, body) = read_loopback_request(&mut socket);
            assert_eq!(
                headers.lines().next().unwrap(),
                "POST /v1/chat/completions HTTP/1.1"
            );
            let lower_headers = headers.to_ascii_lowercase();
            assert!(!lower_headers.contains("authorization:"));
            assert!(!lower_headers.contains("x-api-key:"));
            assert!(!lower_headers.contains("api-key:"));
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(request["model"], "loopback-model");

            if request_index == 0 {
                assert!(
                    request["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|tool| { tool["function"]["name"] == "workspace_read" })
                );
            } else {
                let messages = request["messages"].as_array().unwrap();
                let assistant = messages
                    .iter()
                    .find(|message| {
                        message["role"] == "assistant" && message["reasoning"] == REASONING_CANARY
                    })
                    .expect("saved assistant reasoning is replayed in provider history");
                let tool_result = messages
                    .iter()
                    .find(|message| {
                        message["role"] == "tool" && message["tool_call_id"] == "loopback-read-call"
                    })
                    .expect("successful workspace.read result is replayed in provider history");
                assert!(
                    tool_result["content"]
                        .as_str()
                        .unwrap()
                        .contains("durable loopback note")
                );
                assert_eq!(assistant["content"], "Reading seed.txt now.");
                assert_eq!(
                    assistant["tool_calls"][0]["function"]["name"],
                    "workspace_read"
                );
                assert_eq!(assistant["tool_calls"][0]["id"], "loopback-read-call");
                assert!(
                    !assistant["content"]
                        .as_str()
                        .unwrap()
                        .contains(REASONING_CANARY)
                );
            }

            let response = match request_index {
                0 => {
                    let arguments = serde_json::json!({
                        "schema_version": 1,
                        "path": "seed.txt"
                    })
                    .to_string();
                    let mut body = String::new();
                    body.push_str(&loopback_chat_chunk(
                        serde_json::json!({
                            "role": "assistant",
                            "content": "Reading seed.txt now.",
                            "reasoning": REASONING_CANARY
                        }),
                        serde_json::Value::Null,
                    ));
                    body.push_str(&loopback_chat_chunk(
                        serde_json::json!({
                            "tool_calls": [{
                                "index": 0,
                                "id": "loopback-read-call",
                                "type": "function",
                                "function": {
                                    "name": "workspace_read",
                                    "arguments": arguments
                                }
                            }]
                        }),
                        serde_json::Value::Null,
                    ));
                    body.push_str(&loopback_chat_chunk(
                        serde_json::json!({}),
                        serde_json::json!("tool_calls"),
                    ));
                    body.push_str("data: [DONE]\n\n");
                    body
                }
                1 => loopback_chat_final("loopback headless answer"),
                _ => loopback_chat_final("loopback answer after reopen"),
            };
            write_loopback_response(&mut socket, response.as_bytes());
        }
    });

    let config_text = serde_json::json!({
        "schema_version": 2,
        "database_path": directory.path().join("runtime.db"),
        "workspace_root": workspace_root,
        "session_id": "loopback-headless-session",
        "workspace_id": "loopback-headless-workspace",
        "provider": {
            "kind": "custom",
            "api_surface": "chat_completions",
            "origin": format!("http://{address}"),
            "base_path": "/v1",
            "destination_fingerprint": "loopback-headless-destination-v1",
            "account_profile": null,
            "api_revision": "fixture",
            "model": "loopback-model",
            "transport_options_fingerprint": "loopback-headless-transport-v1"
        },
        "builtin_policy": "read_only",
        "approval_policy": "auto",
        "instruction_policy": "disabled",
        "egress": { "expires_at_unix_ms": u64::MAX }
    })
    .to_string();
    let config = ProductConfig::from_json(&config_text).unwrap();
    assert_eq!(config.credential_env(), None);
    assert!(!config.credential_required());
    let session_id = config.session_id().clone();
    let mut product = Product::open_or_create(config, Default::default(), |_| {}).unwrap();

    let start = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("loopback-headless-start").unwrap(),
        expected_revision: product.parts_mut().0.projection().revision(),
        turn_id: TurnId::new("loopback-headless-turn").unwrap(),
        input: "Reply with a short confirmation".to_owned(),
    };
    let input = encode_command_jsonl(
        session_id.clone(),
        Some(TurnId::new("loopback-headless-turn").unwrap()),
        product.parts_mut().0.cursor(),
        &start,
    )
    .unwrap();
    let mut output = Vec::new();
    {
        let (runtime, provider, _) = product.parts_mut();
        serve_headless(
            runtime,
            provider,
            Cursor::new(input.into_bytes()),
            &mut output,
        )
        .unwrap();
        assert_eq!(
            runtime.projection().current_turn().unwrap().terminal(),
            Some(TurnTerminalState::Committed)
        );
    }
    let envelopes = output_envelopes(&output);
    assert!(envelopes.iter().any(|event| event.kind == "command.ack"));
    let first_output = String::from_utf8_lossy(&output);
    assert!(!first_output.contains("N07_LOOPBACK_PRIVATE_REASONING_CANARY"));
    let first_content = read_last_assistant_content(
        &mut product,
        &session_id,
        &TurnId::new("loopback-headless-turn").unwrap(),
        "loopback-headless-visible-answer",
    );
    assert_eq!(first_content["kind"], "assistant");
    assert_eq!(first_content["value"]["text"], "loopback headless answer");
    assert!(
        !first_content
            .to_string()
            .contains("N07_LOOPBACK_PRIVATE_REASONING_CANARY")
    );
    drop(product);

    let reopened_config = ProductConfig::from_json(&config_text).unwrap();
    let mut reopened =
        Product::open_or_create(reopened_config, Default::default(), |_| {}).unwrap();
    assert_eq!(
        reopened
            .parts_mut()
            .0
            .projection()
            .current_turn()
            .unwrap()
            .terminal(),
        Some(TurnTerminalState::Committed)
    );
    let observe = RuntimeCommand::Observe {
        command_id: CommandId::new("loopback-headless-reopen-observe").unwrap(),
    };
    let input = encode_command_jsonl(
        session_id.clone(),
        None,
        reopened.parts_mut().0.cursor(),
        &observe,
    )
    .unwrap();
    let mut reopened_output = Vec::new();
    {
        let (runtime, provider, _) = reopened.parts_mut();
        serve_headless(
            runtime,
            provider,
            Cursor::new(input.into_bytes()),
            &mut reopened_output,
        )
        .unwrap();
    }
    assert!(!output_envelopes(&reopened_output).is_empty());

    let reopened_turn = TurnId::new("loopback-headless-reopened-turn").unwrap();
    let start = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("loopback-headless-reopened-start").unwrap(),
        expected_revision: reopened.parts_mut().0.projection().revision(),
        turn_id: reopened_turn.clone(),
        input: "What did the note say?".to_owned(),
    };
    let input = encode_command_jsonl(
        session_id.clone(),
        Some(reopened_turn.clone()),
        reopened.parts_mut().0.cursor(),
        &start,
    )
    .unwrap();
    let mut reopened_turn_output = Vec::new();
    {
        let (runtime, provider, _) = reopened.parts_mut();
        serve_headless(
            runtime,
            provider,
            Cursor::new(input.into_bytes()),
            &mut reopened_turn_output,
        )
        .unwrap();
        assert_eq!(
            runtime.projection().current_turn().unwrap().terminal(),
            Some(TurnTerminalState::Committed)
        );
    }
    let reopened_turn_output_text = String::from_utf8_lossy(&reopened_turn_output);
    assert!(!reopened_turn_output_text.contains("N07_LOOPBACK_PRIVATE_REASONING_CANARY"));
    let reopened_content = read_last_assistant_content(
        &mut reopened,
        &session_id,
        &reopened_turn,
        "loopback-headless-reopened-visible-answer",
    );
    assert_eq!(reopened_content["kind"], "assistant");
    assert_eq!(
        reopened_content["value"]["text"],
        "loopback answer after reopen"
    );
    assert!(
        !reopened_content
            .to_string()
            .contains("N07_LOOPBACK_PRIVATE_REASONING_CANARY")
    );
    server.join().unwrap();
}

const TOOL_CALL: &str = "retry-503-write";
const FILE_CONTENT: &str = "written once before the 503\n";
const ANSWER: &str = "The existing write is complete.";
const PARTIAL_REPORT: &str = "The first file was saved. Next I will";
const PARTIAL_PATH: &str = "unfinished.txt";

enum WriteReply {
    Write,
    UnfinishedWrite,
    Http503,
    UnfinishedAnswer,
    Length,
    Answer,
}

type WriteRequest = (String, serde_json::Value, Instant);

struct ManagedWriteLoopback {
    _directory: TestDirectory,
    path: PathBuf,
    listener: TcpListener,
    config_text: String,
}

impl ManagedWriteLoopback {
    fn new() -> Self {
        let directory = TestDirectory::new();
        let workspace_root = directory.path().join("workspace");
        std::fs::create_dir(&workspace_root).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let config_text = serde_json::json!({
            "schema_version": 2,
            "database_path": directory.path().join("runtime.db"),
            "workspace_root": workspace_root,
            "session_id": "retry-503-session",
            "workspace_id": "retry-503-workspace",
            "provider": {
                "kind": "custom",
                "api_surface": "chat_completions",
                "origin": format!("http://{address}"),
                "base_path": "/v1",
                "destination_fingerprint": "retry-503-destination-v1",
                "account_profile": null,
                "api_revision": "fixture",
                "model": "loopback-model",
                "transport_options_fingerprint": "retry-503-transport-v1"
            },
            "builtin_policy": "coding",
            "approval_policy": "allow_once",
            "instruction_policy": "disabled",
            "egress": { "expires_at_unix_ms": u64::MAX }
        })
        .to_string();

        Self {
            _directory: directory,
            path: workspace_root.join("created.txt"),
            listener,
            config_text,
        }
    }

    fn start(&self, replies: &[WriteReply]) -> (Product, TurnId, Vec<WriteRequest>) {
        let config = ProductConfig::from_json(&self.config_text).unwrap();
        let mut product = Product::open_or_create(config, Default::default(), |_| {}).unwrap();
        let turn_id = TurnId::new("retry-503-turn").unwrap();
        let (_, requests) = self.serve(replies, || {
            start_write_turn(
                &mut product,
                &turn_id,
                "retry-503-start",
                "Create the file and report completion.",
            );
        });
        (product, turn_id, requests)
    }

    fn reopen(&self, session_id: SessionId) -> Product {
        let (product, requests) = self.serve(&[], || {
            Product::open_existing(
                ProductConfig::from_json(&self.config_text).unwrap(),
                session_id,
                Default::default(),
                |_| {},
            )
            .unwrap()
        });
        assert!(
            requests.is_empty(),
            "reopening must not send another request"
        );
        product
    }

    fn serve<T>(
        &self,
        replies: &[WriteReply],
        drive: impl FnOnce() -> T,
    ) -> (T, Vec<WriteRequest>) {
        let listener = &self.listener;
        thread::scope(|scope| {
            struct StopServerOnDrop(Arc<AtomicBool>);
            impl Drop for StopServerOnDrop {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Release);
                }
            }

            let stop = Arc::new(AtomicBool::new(false));
            let stop_on_drop = StopServerOnDrop(Arc::clone(&stop));
            let server = scope.spawn(move || {
                let mut requests = Vec::new();
                let deadline = Instant::now() + Duration::from_secs(40);
                loop {
                    let (mut socket, _) = match listener.accept() {
                        Ok(connection) => connection,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if stop.load(Ordering::Acquire) || Instant::now() >= deadline {
                                break;
                            }
                            thread::sleep(Duration::from_millis(10));
                            continue;
                        }
                        Err(error) => panic!("loopback provider accept failed: {error}"),
                    };
                    socket
                        .set_read_timeout(Some(Duration::from_secs(3)))
                        .unwrap();
                    socket
                        .set_write_timeout(Some(Duration::from_secs(3)))
                        .unwrap();
                    let (headers, body) = read_loopback_request(&mut socket);
                    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    requests.push((headers, request, Instant::now()));

                    send_write_reply(&mut socket, replies.get(requests.len() - 1));
                }
                requests
            });
            let result = drive();
            drop(stop_on_drop);
            let requests = server.join().expect("loopback provider must not panic");
            (result, requests)
        })
    }
}

fn send_write_reply(socket: &mut TcpStream, reply: Option<&WriteReply>) {
    match reply {
        Some(WriteReply::Write | WriteReply::UnfinishedWrite | WriteReply::Length) => {
            let (content, id, arguments, finish) = if matches!(reply, Some(WriteReply::Length)) {
                let arguments =
                    format!(r#"{{"schema_version":1,"path":"{PARTIAL_PATH}","content":"half"#);
                (PARTIAL_REPORT, "partial-write", arguments, "length")
            } else {
                let arguments = serde_json::json!({
                    "schema_version": 1,
                    "path": "created.txt",
                    "content": FILE_CONTENT
                })
                .to_string();
                ("Creating the file.", TOOL_CALL, arguments, "tool_calls")
            };
            let mut body = loopback_chat_chunk(
                serde_json::json!({"role": "assistant", "content": content}),
                serde_json::Value::Null,
            );
            body.push_str(&loopback_chat_chunk(
                serde_json::json!({
                    "tool_calls": [{
                        "index": 0,
                        "id": id,
                        "type": "function",
                        "function": {"name": "workspace_write", "arguments": arguments}
                    }]
                }),
                serde_json::Value::Null,
            ));

            if !matches!(reply, Some(WriteReply::UnfinishedWrite)) {
                body.push_str(&loopback_chat_chunk(
                    serde_json::json!({}),
                    serde_json::json!(finish),
                ));
                body.push_str("data: [DONE]\n\n");
            }
            write_loopback_response(socket, body.as_bytes());
        }
        Some(WriteReply::Http503) => {
            socket
                .write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 1\r\n\
                      Content-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            socket.flush().unwrap();
        }
        Some(WriteReply::UnfinishedAnswer) => {
            let body = loopback_chat_chunk(
                serde_json::json!({"role": "assistant", "content": "I wrote the file."}),
                serde_json::Value::Null,
            );
            write_loopback_response(socket, body.as_bytes());
        }
        Some(WriteReply::Answer) => {
            write_loopback_response(socket, loopback_chat_final(ANSWER).as_bytes())
        }
        // Let unexpected requests finish so their count is visible to the test.
        None => write_loopback_response(
            socket,
            loopback_chat_final("Unexpected request.").as_bytes(),
        ),
    }
}

fn start_write_turn(product: &mut Product, turn_id: &TurnId, command_id: &str, prompt: &str) {
    let session_id = product.parts_mut().0.projection().session_id().clone();
    let start = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new(command_id).unwrap(),
        expected_revision: product.parts_mut().0.projection().revision(),
        turn_id: turn_id.clone(),
        input: prompt.to_owned(),
    };
    let input = encode_command_jsonl(
        session_id,
        Some(turn_id.clone()),
        product.parts_mut().0.cursor(),
        &start,
    )
    .unwrap();

    let (runtime, provider, _) = product.parts_mut();
    serve_headless(
        runtime,
        provider,
        Cursor::new(input.into_bytes()),
        &mut Vec::new(),
    )
    .unwrap();
}

fn committed_write_result(runtime: &SessionRuntime) -> String {
    let attempts = runtime.projection().current_turn().unwrap().attempts();
    assert_eq!(
        attempts[0].outcome(),
        Some(codepursuit_core::ModelAttemptOutcome::Completed)
    );
    assert_eq!(attempts[0].tool_calls().len(), 1);
    let call = &attempts[0].tool_calls()[0];
    assert_eq!(call.tool_call_id().as_str(), TOOL_CALL);
    let outcome = call.committed_outcome().unwrap();
    assert!(matches!(
        outcome,
        CanonicalToolOutcome::Effect(effect) if effect.outcome == EffectOutcome::Applied
    ));
    serde_json::to_string(outcome).unwrap()
}

fn assert_single_managed_write(runtime: &SessionRuntime, path: &Path) {
    assert_eq!(std::fs::read_to_string(path).unwrap(), FILE_CONTENT);
    let mutations = runtime.projection().managed_mutations();
    assert_eq!(mutations.len(), 1);
    assert_eq!(
        runtime
            .projection()
            .managed_mutation_phase(mutations[0].mutation_id()),
        Some(ManagedMutationPhase::Finalized)
    );
    assert_eq!(
        runtime
            .records()
            .iter()
            .flat_map(|transaction| transaction.events())
            .filter(|record| matches!(
                record.event(),
                ReducerEvent::WorkspaceMutationApplied { .. }
            ))
            .count(),
        1
    );
}

#[test]
fn product_retries_http_503_after_settled_managed_write_in_same_turn() {
    let fixture = ManagedWriteLoopback::new();
    let (mut product, turn_id, requests) =
        fixture.start(&[WriteReply::Write, WriteReply::Http503, WriteReply::Answer]);

    // Establish the original write, follow-up request, and explicit 503 failure
    // before asserting the new retry behavior.
    assert!(
        requests.len() >= 2,
        "the write and its follow-up must be sent"
    );
    for (headers, request, _) in &requests[..2] {
        assert_eq!(
            headers.lines().next().unwrap(),
            "POST /v1/chat/completions HTTP/1.1"
        );
        assert_eq!(request["model"], "loopback-model");
    }
    assert!(
        requests[0].1["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["function"]["name"] == "workspace_write")
    );

    let (runtime, _, _) = product.parts_mut();
    let turn = runtime.projection().current_turn().unwrap();
    assert_eq!(turn.id(), &turn_id);
    let attempts = turn.attempts();
    assert!(
        attempts.len() >= 2,
        "the 503 belongs to a follow-up attempt"
    );
    let outcome_json = committed_write_result(runtime);
    let second_messages = requests[1].1["messages"].as_array().unwrap();
    let second_tool_result = second_messages
        .iter()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == TOOL_CALL)
        .expect("the rejected follow-up contains the original committed Tool result");
    assert_eq!(
        second_tool_result["content"].as_str(),
        Some(outcome_json.as_str())
    );
    assert_single_managed_write(runtime, &fixture.path);
    assert!(attempts[1].transport_ended());
    assert_eq!(
        attempts[1].outcome(),
        Some(codepursuit_core::ModelAttemptOutcome::Failed)
    );
    assert!(matches!(
        attempts[1].terminal_detail().and_then(ProviderTerminal::cause),
        Some(codepursuit_core::ProviderTerminalCause::Failure(error))
            if error.class() == codepursuit_core::ProviderFailureClass::Overload
                && error.message().contains("HTTP 503")
    ));
    assert!(attempts[1].usage().is_empty());
    if requests.len() == 2 {
        assert_eq!(turn.terminal(), Some(TurnTerminalState::Failed));
    }

    assert_eq!(
        requests.len(),
        3,
        "503 must produce one new physical request"
    );
    assert!(
        requests[2].2.duration_since(requests[1].2) >= Duration::from_secs(1),
        "the retry must respect the HTTP Retry-After delay"
    );
    let third_messages = requests[2].1["messages"].as_array().unwrap();
    let third_tool_result = third_messages
        .iter()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == TOOL_CALL)
        .expect("the retry contains the original committed Tool result");
    assert_eq!(
        third_tool_result["content"].as_str(),
        Some(outcome_json.as_str())
    );
    assert_eq!(attempts.len(), 3);
    assert_ne!(attempts[0].id(), attempts[1].id());
    assert_ne!(attempts[1].id(), attempts[2].id());
    assert_ne!(attempts[0].id(), attempts[2].id());
    assert_eq!(
        attempts[2].outcome(),
        Some(codepursuit_core::ModelAttemptOutcome::Completed)
    );
    assert_eq!(turn.terminal(), Some(TurnTerminalState::Committed));
    assert_eq!(
        attempts
            .iter()
            .map(|attempt| attempt.tool_calls().len())
            .sum::<usize>(),
        1
    );
    assert!(
        runtime
            .records()
            .iter()
            .flat_map(|transaction| transaction.ledger())
            .any(|entry| {
                matches!(entry, SemanticLedgerEntry::FinalAssistantItemCommitted {
            turn_id: recorded_turn,
            attempt_id,
            text,
            ..
        } if recorded_turn == &turn_id && attempt_id == attempts[2].id() && text == ANSWER)
            })
    );
}

#[test]
fn product_does_not_execute_managed_write_without_stream_terminal() {
    let fixture = ManagedWriteLoopback::new();
    let (mut product, turn_id, requests) = fixture.start(&[WriteReply::UnfinishedWrite]);
    assert_eq!(requests.len(), 1);
    let assert_no_write = |runtime: &SessionRuntime| {
        let turn = runtime.projection().current_turn().unwrap();
        assert_eq!(turn.id(), &turn_id);
        assert_eq!(turn.terminal(), Some(TurnTerminalState::Failed));
        assert_eq!(turn.attempts().len(), 1);
        let attempt = &turn.attempts()[0];
        assert_eq!(
            attempt.outcome(),
            Some(codepursuit_core::ModelAttemptOutcome::OutcomeUnknown)
        );
        assert!(attempt.tool_calls().is_empty());
        assert!(runtime.projection().managed_mutations().is_empty());
        assert!(!fixture.path.try_exists().unwrap());
    };
    let (runtime, _, _) = product.parts_mut();
    assert_no_write(runtime);
    let session_id = runtime.projection().session_id().clone();
    drop(product);
    let mut reopened = fixture.reopen(session_id);
    assert_no_write(reopened.parts_mut().0);
}

#[test]
fn cli_preserves_managed_write_after_unsent_follow_up_and_reopen() {
    let fixture = ManagedWriteLoopback::new();
    let config = ProductConfig::from_json(&fixture.config_text).unwrap();
    let session = config.session_id().clone();
    let mut product = Product::open_or_create(config, Default::default(), |_| {}).unwrap();
    let mut provider = RecordingFixtureProvider::new(vec![tool_exchange(
        &runtime_attempt(&session, Revision(0), 1),
        &ToolCallId::new(TOOL_CALL).unwrap(),
        WORKSPACE_WRITE_OPERATION,
        &serde_json::json!({"schema_version":1,"path":"created.txt","content":FILE_CONTENT})
            .to_string(),
    )]);
    provider.fail_follow_up_dns = true;
    fn check(
        runtime: &mut SessionRuntime,
        provider: &mut impl CancellableProviderPort,
        prompt: Option<String>,
        path: &Path,
    ) {
        let mut diagnostics = Vec::new();
        let first = prompt.is_some();
        let exit = serve_cli(
            runtime,
            provider,
            Cursor::new(if first {
                Vec::new()
            } else {
                b"/status\n/exit\n".to_vec()
            }),
            &mut Vec::new(),
            &mut diagnostics,
            CliOptions {
                attachments: Vec::new(),
                prompt,
                interactive: !first,
                input_echoes_to_diagnostics: false,
                json: false,
                interactive_approval: false,
                local_config_display: None,
            },
        )
        .unwrap();
        let text = String::from_utf8(diagnostics).unwrap();
        if first {
            assert_eq!(exit, RunExit::Failed, "{text}");
        }
        assert_single_managed_write(runtime, path);
        assert!(
            text.contains("Not sent") && text.contains("DNS resolution failed"),
            "{text}"
        );
        assert!(
            text.contains("Last confirmed edit was retry-503-workspace:created.txt"),
            "{text}"
        );
        assert!(!text.contains("may still be billed"));
    }
    check(
        product.parts_mut().0,
        &mut provider,
        Some("Create created.txt".to_owned()),
        &fixture.path,
    );
    assert_eq!(provider.requests.len(), 1);
    drop(product);
    let mut reopened = fixture.reopen(session);
    let (runtime, port, _) = reopened.parts_mut();
    let (_, requests) = fixture.serve(&[], || check(runtime, port, None, &fixture.path));
    assert!(requests.is_empty());
}

#[test]
fn product_preserves_managed_write_after_http_503_retries_exhausted_and_reopen() {
    assert_write_survives_failed_follow_up(&[
        WriteReply::Write,
        WriteReply::Http503,
        WriteReply::Http503,
    ]);
}

#[test]
fn product_preserves_managed_write_after_follow_up_stream_loss_and_reopen() {
    assert_write_survives_failed_follow_up(&[WriteReply::Write, WriteReply::UnfinishedAnswer]);
}

#[test]
fn product_preserves_managed_write_after_output_limit_and_reopen() {
    assert_write_survives_failed_follow_up(&[WriteReply::Write, WriteReply::Length]);
}

fn continue_partial_report(
    product: &mut Product,
    attempt: &ModelAttemptId,
    item: &AssistantItemId,
    follow_up: &str,
    diagnostics: &mut Vec<u8>,
) -> TurnId {
    let (runtime, port, _) = product.parts_mut();
    let commands = format!(
        "/status\n/partial show {} {}\n/partial continue {} {follow_up}\n",
        attempt.as_str(),
        item.as_str(),
        attempt.as_str()
    );
    let exit = serve_cli(
        runtime,
        port,
        Cursor::new(commands.into_bytes()),
        &mut Vec::new(),
        diagnostics,
        CliOptions {
            attachments: Vec::new(),
            prompt: None,
            interactive: true,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: false,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(
        exit,
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(diagnostics)
    );
    runtime.projection().current_turn().unwrap().id().clone()
}

fn assert_write_survives_failed_follow_up(replies: &[WriteReply]) {
    use std::os::unix::fs::MetadataExt;

    const FOLLOW_UP: &str = "Report the existing result only.";
    let fixture = ManagedWriteLoopback::new();
    let (mut product, turn_id, requests) = fixture.start(replies);
    assert_eq!(requests.len(), replies.len());
    let (runtime, _, _) = product.parts_mut();
    let turn = runtime.projection().current_turn().unwrap();
    assert_eq!(turn.id(), &turn_id);
    assert_eq!(turn.terminal(), Some(TurnTerminalState::Failed));
    let attempts = turn.attempts();
    assert_eq!(attempts.len(), requests.len());
    let outcome_json = committed_write_result(runtime);
    let assert_saved_result = |request: &serde_json::Value| {
        let pair = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message.get("tool_calls").is_some() || message["role"] == "tool")
            .collect::<Vec<_>>();
        let [assistant, result] = pair.as_slice() else {
            panic!("expected one saved write and its result, got {pair:?}");
        };
        assert_eq!(assistant["role"], "assistant");
        assert_eq!(assistant["content"], "Creating the file.");
        let [call] = assistant["tool_calls"].as_array().unwrap().as_slice() else {
            panic!("only the accepted write belongs in history");
        };
        assert_eq!(call["id"], TOOL_CALL);
        assert_eq!(call["function"]["name"], "workspace_write");
        assert_eq!(result["role"], "tool");
        assert_eq!(result["tool_call_id"], TOOL_CALL);
        assert_eq!(result["content"].as_str(), Some(outcome_json.as_str()));
    };
    let partial_path = fixture.path.with_file_name(PARTIAL_PATH);
    let mut partial = None;
    for (index, reply) in replies.iter().enumerate().skip(1) {
        assert_saved_result(&requests[index].1);
        let attempt = &attempts[index];
        assert!(attempt.tool_calls().is_empty());
        if matches!(reply, WriteReply::Http503) {
            assert_eq!(
                attempt.outcome(),
                Some(codepursuit_core::ModelAttemptOutcome::Failed)
            );
            assert!(matches!(
                attempt.terminal_detail().and_then(ProviderTerminal::cause),
                Some(codepursuit_core::ProviderTerminalCause::Failure(error))
                    if error.class() == codepursuit_core::ProviderFailureClass::Overload
                        && error.message().contains("HTTP 503")
            ));
        } else if matches!(reply, WriteReply::Length) {
            assert_eq!(
                attempt.outcome(),
                Some(codepursuit_core::ModelAttemptOutcome::Incomplete)
            );
            assert!(matches!(
                attempt.terminal_detail().and_then(ProviderTerminal::cause),
                Some(codepursuit_core::ProviderTerminalCause::Incomplete(reason))
                    if reason.as_str().contains("output limit")
            ));
            assert!(attempt.assistant_items().is_empty());
            let [item] = attempt.provider_output_observation().unwrap().items() else {
                panic!("expected the partial report to be retained once");
            };
            partial = Some((attempt.id().clone(), item.assistant_item_id().clone()));
            assert!(!partial_path.try_exists().unwrap());
        } else {
            assert_eq!(
                attempt.outcome(),
                Some(codepursuit_core::ModelAttemptOutcome::OutcomeUnknown)
            );
        }
    }
    assert_single_managed_write(runtime, &fixture.path);
    let before = fixture.path.metadata().unwrap();
    let assert_unchanged = |runtime: &SessionRuntime| {
        assert_single_managed_write(runtime, &fixture.path);
        if partial.is_some() {
            assert!(!partial_path.try_exists().unwrap());
        }
        let after = fixture.path.metadata().unwrap();
        assert_eq!(after.ino(), before.ino());
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
    };
    let session_id = runtime.projection().session_id().clone();
    let revision = runtime.projection().revision();
    drop(product);

    let mut reopened = fixture.reopen(session_id.clone());
    let (runtime, _, _) = reopened.parts_mut();
    assert_eq!(runtime.projection().revision(), revision);
    assert_eq!(committed_write_result(runtime), outcome_json);
    assert_unchanged(runtime);

    let mut diagnostics = Vec::new();
    let ((next_turn, answer), requests) = fixture.serve(&[WriteReply::Answer], || {
        let next_turn = if let Some((attempt, item)) = &partial {
            continue_partial_report(&mut reopened, attempt, item, FOLLOW_UP, &mut diagnostics)
        } else {
            let next_turn = TurnId::new("report-existing-write").unwrap();
            start_write_turn(&mut reopened, &next_turn, "report-write", FOLLOW_UP);
            next_turn
        };
        assert_ne!(next_turn, turn_id);
        let answer = read_last_assistant_content(
            &mut reopened,
            &session_id,
            &next_turn,
            "read-write-report",
        );
        (next_turn, answer)
    });
    assert_eq!(requests.len(), 1);
    let messages = &requests[0].1["messages"];
    let follow_up = messages
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "user")
        .map(|message| message["content"].to_string())
        .find(|content| content.contains(FOLLOW_UP))
        .expect("the new request includes the explicit follow-up");
    assert_saved_result(&requests[0].1);
    assert_eq!(answer["kind"], "assistant");
    assert_eq!(answer["value"]["text"], ANSWER);
    let (runtime, _, _) = reopened.parts_mut();
    let turn = runtime.projection().current_turn().unwrap();
    assert_eq!(turn.id(), &next_turn);
    assert_eq!(turn.terminal(), Some(TurnTerminalState::Committed));
    assert_eq!(turn.attempts().len(), 1);
    assert!(turn.attempts()[0].tool_calls().is_empty());
    assert_unchanged(runtime);
    if let Some((attempt, item)) = partial {
        assert!(follow_up.contains("provider.output.read"));
        assert!(follow_up.contains(attempt.as_str()) && follow_up.contains(item.as_str()));
        let messages = messages.to_string();
        assert!(!messages.contains(PARTIAL_REPORT));
        assert!(!messages.contains(PARTIAL_PATH));
        let text = String::from_utf8(diagnostics).unwrap();
        assert!(
            text.contains("cause=incomplete:") && text.contains("output limit"),
            "{text}"
        );
        assert!(text.contains(PARTIAL_REPORT), "{text}");
        assert!(
            text.lines().any(|line| line.contains("next:")
                && line.contains("created.txt")
                && line.contains("/partial")),
            "{text}"
        );
    }
}

fn loopback_chat_chunk(delta: serde_json::Value, finish_reason: serde_json::Value) -> String {
    let chunk = serde_json::json!({
        "id": "loopback-response",
        "model": "loopback-model",
        "choices": [{ "index": 0, "delta": delta, "finish_reason": finish_reason }]
    });
    format!("data: {chunk}\n\n")
}

fn loopback_chat_final(content: &str) -> String {
    let mut body = loopback_chat_chunk(
        serde_json::json!({ "role": "assistant", "content": content }),
        serde_json::Value::Null,
    );
    body.push_str(&loopback_chat_chunk(
        serde_json::json!({}),
        serde_json::json!("stop"),
    ));
    body.push_str("data: [DONE]\n\n");
    body
}

struct CoordinatedOutput {
    bytes: Vec<u8>,
    flushes: Sender<Vec<u8>>,
    release_interrupt_ack: Receiver<()>,
    interrupt_ack_blocked: bool,
}

impl CoordinatedOutput {
    fn new(flushes: Sender<Vec<u8>>, release_interrupt_ack: Receiver<()>) -> Self {
        Self {
            bytes: Vec::new(),
            flushes,
            release_interrupt_ack,
            interrupt_ack_blocked: false,
        }
    }
}

impl Write for CoordinatedOutput {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.bytes.extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let _ = self.flushes.send(self.bytes.clone());
        if !self.interrupt_ack_blocked
            && self
                .bytes
                .windows(b"headless-process-interrupt".len())
                .any(|window| window == b"headless-process-interrupt")
        {
            self.interrupt_ack_blocked = true;
            self.release_interrupt_ack
                .recv_timeout(Duration::from_secs(3))
                .map_err(|error| {
                    std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("interrupt ACK release was not received: {error}"),
                    )
                })?;
        }
        Ok(())
    }
}

fn output_envelopes(bytes: &[u8]) -> Vec<InterfaceEnvelope> {
    std::str::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn read_last_assistant_content(
    product: &mut Product,
    session_id: &SessionId,
    turn_id: &TurnId,
    command_id: &str,
) -> serde_json::Value {
    let assistant_item_id = product
        .parts_mut()
        .0
        .projection()
        .current_turn()
        .expect("a completed model turn is current")
        .attempts()
        .iter()
        .flat_map(|attempt| attempt.assistant_items())
        .last()
        .expect("the completed turn has an assistant item")
        .clone();
    let query = codepursuit::InterfaceQuery::ReadItem {
        command_id: CommandId::new(command_id).unwrap(),
        item: codepursuit::ItemSelector::Assistant { assistant_item_id },
        offset: 0,
        limit: 16_384,
    };
    let input = codepursuit::encode_query_jsonl(
        session_id.clone(),
        turn_id.clone(),
        product.parts_mut().0.cursor(),
        &query,
    )
    .unwrap();
    let mut output = Vec::new();
    {
        let (runtime, provider, _) = product.parts_mut();
        serve_headless(
            runtime,
            provider,
            Cursor::new(input.into_bytes()),
            &mut output,
        )
        .unwrap();
    }
    let envelopes = output_envelopes(&output);
    assert_eq!(envelopes.len(), 1);
    assert_eq!(envelopes[0].kind, "item.read");
    serde_json::from_str(envelopes[0].payload["content"].as_str().unwrap()).unwrap()
}

#[test]
fn provider_observation_headless_pages_original_record_after_reopen_and_new_turn() {
    const TEXT: &str = "unfinished observed text: café ✓";
    let directory = TestDirectory::new();
    let workspace = directory.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new("partial-headless-session").unwrap();
    let workspace_id = WorkspaceId::new("partial-headless-workspace").unwrap();
    let descriptor = SessionDescriptor::new(target(), r#"{"mode":"read_only"}"#).unwrap();
    let mut runtime = SessionRuntime::create(
        &database,
        &workspace,
        session_id.clone(),
        workspace_id.clone(),
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let source_turn = TurnId::new("partial-source-turn").unwrap();
    let attempt = runtime_attempt(&session_id, Revision(0), 1);
    let item = AssistantItemId::new("partial-original-item").unwrap();
    let mut provider = RecordingFixtureProvider::new(vec![FixtureProviderExchange {
        expected_request: FixtureProviderRequest::Start {
            attempt_id: attempt.clone(),
        },
        events: vec![
            FixtureProviderEvent::AssistantItemStarted {
                attempt_id: attempt.clone(),
                assistant_item_id: item.clone(),
            },
            FixtureProviderEvent::AssistantTextDelta {
                attempt_id: attempt.clone(),
                assistant_item_id: item.clone(),
                fragment: TEXT.to_owned(),
            },
            FixtureProviderEvent::TransportEnded {
                attempt_id: attempt.clone(),
            },
            FixtureProviderEvent::Terminal {
                attempt_id: attempt.clone(),
                terminal: ProviderTerminal::abnormal_eof(),
            },
        ],
    }]);
    run_headless_command(
        &mut runtime,
        &mut provider,
        &RuntimeCommand::StartTurn {
            command_id: CommandId::new("partial-start").unwrap(),
            expected_revision: Revision(0),
            turn_id: source_turn.clone(),
            input: "original task".to_owned(),
            attachments: Vec::new(),
        },
        Some(source_turn.clone()),
    );
    let turn = runtime.projection().current_turn().unwrap();
    assert_eq!(turn.terminal(), Some(TurnTerminalState::Failed));
    assert_eq!(
        turn.attempts()[0].outcome(),
        Some(codepursuit_core::ModelAttemptOutcome::OutcomeUnknown)
    );
    assert!(turn.attempts()[0].usage().is_empty());
    assert!(turn.attempts()[0].assistant_items().is_empty());
    let view = runtime.product_view();
    let json = serde_json::to_value(&view).unwrap();
    let observed = json["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["content"]["kind"] == "provider_observation")
        .unwrap();
    assert_eq!(
        observed["content"]["value"]["turn_id"],
        source_turn.as_str()
    );
    assert_eq!(
        observed["content"]["value"]["items"][0]["assistant_item_id"],
        item.as_str()
    );
    assert!(!serde_json::to_string(&view).unwrap().contains(TEXT));
    let revision = runtime.projection().revision();
    drop(runtime);
    let mut runtime = SessionRuntime::open(
        &database,
        &workspace,
        session_id.clone(),
        workspace_id,
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    assert_eq!(runtime.product_view().items, view.items);
    let observed_envelopes = run_headless_command(
        &mut runtime,
        &mut provider,
        &RuntimeCommand::Observe {
            command_id: CommandId::new("partial-observe-after-reopen").unwrap(),
        },
        None,
    );
    let snapshot = observed_envelopes
        .iter()
        .rev()
        .find(|envelope| envelope.kind == "snapshot")
        .expect("observe must publish the reopened Headless snapshot");
    let observation = &snapshot.payload["current_provider_observation"];
    assert!(observation.is_object(), "{snapshot:?}");
    let discovered_turn: TurnId = serde_json::from_value(observation["turn_id"].clone()).unwrap();
    let discovered_attempt: ModelAttemptId =
        serde_json::from_value(observation["attempt_id"].clone()).unwrap();
    let discovered_item: AssistantItemId =
        serde_json::from_value(observation["items"][0]["assistant_item_id"].clone()).unwrap();
    assert_eq!(snapshot.turn_id.as_ref(), Some(&discovered_turn));
    assert_eq!(discovered_turn, source_turn);
    assert_eq!(discovered_attempt, attempt);
    assert_eq!(discovered_item, item);
    assert_eq!(observation["items"][0]["observed_bytes"], TEXT.len());
    assert_eq!(observation["items"][0]["retained_bytes"], TEXT.len());
    assert_eq!(observation["items"][0]["truncated"], false);
    assert_eq!(observation["omitted_items"], 0);
    assert_eq!(observation["omitted_bytes"], 0);
    assert!(!snapshot.payload.to_string().contains(TEXT));
    let decoded_snapshot: codepursuit::RuntimeSnapshot =
        serde_json::from_value(snapshot.payload.clone()).unwrap();
    assert_eq!(
        decoded_snapshot
            .current_provider_observation
            .unwrap()
            .attempt_id,
        discovered_attempt
    );
    assert_eq!(
        provider.requests.len(),
        1,
        "observe must not dispatch a Provider"
    );
    let next_attempt = runtime_attempt(&session_id, revision, 1);
    let mut next_provider = RecordingFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: next_attempt.clone(),
        },
        &next_attempt,
        "later-item",
    )]);
    let next_turn = TurnId::new("partial-later-turn").unwrap();
    let next_envelopes = run_headless_command(
        &mut runtime,
        &mut next_provider,
        &RuntimeCommand::StartTurn {
            command_id: CommandId::new("partial-later-start").unwrap(),
            expected_revision: revision,
            turn_id: next_turn.clone(),
            input: "another task".to_owned(),
            attachments: Vec::new(),
        },
        Some(next_turn.clone()),
    );
    assert_eq!(next_provider.requests.len(), 1);
    assert!(!next_provider.start_contains(TEXT));
    assert!(
        next_envelopes
            .iter()
            .rev()
            .find(|envelope| envelope.kind == "snapshot")
            .unwrap()
            .payload
            .get("current_provider_observation")
            .is_none()
    );

    fn query(
        runtime: &mut SessionRuntime,
        provider: &mut RecordingFixtureProvider,
        turn: TurnId,
        item: codepursuit::ItemSelector,
        offset: u64,
    ) -> InterfaceEnvelope {
        let input = codepursuit::encode_query_jsonl(
            runtime.projection().session_id().clone(),
            turn,
            runtime.cursor(),
            &codepursuit::InterfaceQuery::ReadItem {
                command_id: CommandId::new("partial-read").unwrap(),
                item,
                offset,
                limit: 19,
            },
        )
        .unwrap();
        let mut output = Vec::new();
        serve_headless(
            runtime,
            provider,
            Cursor::new(input.into_bytes()),
            &mut output,
        )
        .unwrap();
        let mut envelopes = output_envelopes(&output);
        assert_eq!(envelopes.len(), 1);
        envelopes.remove(0)
    }
    let selector = codepursuit::ItemSelector::ProviderObservation {
        attempt_id: discovered_attempt.clone(),
        assistant_item_id: discovered_item.clone(),
    };
    let wrong_turn = query(
        &mut runtime,
        &mut next_provider,
        next_turn.clone(),
        selector.clone(),
        0,
    );
    assert_eq!(wrong_turn.kind, "problem");
    assert_eq!(wrong_turn.payload["code"], "interface.turn_mismatch");
    let old_kind = query(
        &mut runtime,
        &mut next_provider,
        next_turn,
        codepursuit::ItemSelector::Assistant {
            assistant_item_id: discovered_item.clone(),
        },
        0,
    );
    assert_eq!(old_kind.kind, "problem");
    assert_eq!(old_kind.payload["code"], "interface.item_not_found");
    let mut serialized = String::new();
    let mut offset = 0;
    loop {
        let reply = query(
            &mut runtime,
            &mut next_provider,
            discovered_turn.clone(),
            selector.clone(),
            offset,
        );
        assert_eq!(reply.kind, "item.read");
        assert_eq!(reply.turn_id.as_ref(), Some(&discovered_turn));
        assert_eq!(reply.payload["offset"], offset);
        serialized.push_str(reply.payload["content"].as_str().unwrap());
        offset = reply.payload["next_offset"].as_u64().unwrap();
        if reply.payload["done"] == true {
            break;
        }
    }
    let record: serde_json::Value = serde_json::from_str(&serialized).unwrap();
    assert_eq!(record["source_session_id"], session_id.as_str());
    assert_eq!(record["turn_id"], source_turn.as_str());
    assert_eq!(record["attempt_id"], attempt.as_str());
    assert_eq!(record["assistant_item_id"], item.as_str());
    assert_eq!(record["outcome"], "outcome_unknown");
    assert_eq!(record["terminal_cause"]["kind"], "abnormal_eof");
    assert_eq!(record["observed_bytes"], TEXT.len());
    assert_eq!(record["retained_bytes"], TEXT.len());
    assert_eq!(record["text"], TEXT);
    assert_eq!(
        next_provider.requests.len(),
        1,
        "local queries must not dispatch a Provider"
    );
}

#[test]
fn provider_observation_snapshot_omits_metadata_when_original_turn_exceeds_inline_budget() {
    const TEXT: &str = "retained source remains readable: café ✓";
    let directory = TestDirectory::new();
    let workspace = directory.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let session_id = SessionId::new("partial-long-turn-session").unwrap();
    let descriptor = SessionDescriptor::new(target(), r#"{"mode":"read_only"}"#).unwrap();
    let mut runtime = SessionRuntime::create(
        directory.path().join("runtime.db"),
        &workspace,
        session_id.clone(),
        WorkspaceId::new("partial-long-turn-workspace").unwrap(),
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let turn = TurnId::new("t".repeat(45 * 1024)).unwrap();
    let attempt = runtime_attempt(&session_id, Revision(0), 1);
    let item = AssistantItemId::new("partial-long-turn-item").unwrap();
    let mut provider = RecordingFixtureProvider::new(vec![FixtureProviderExchange {
        expected_request: FixtureProviderRequest::Start {
            attempt_id: attempt.clone(),
        },
        events: vec![
            FixtureProviderEvent::AssistantItemStarted {
                attempt_id: attempt.clone(),
                assistant_item_id: item.clone(),
            },
            FixtureProviderEvent::AssistantTextDelta {
                attempt_id: attempt.clone(),
                assistant_item_id: item.clone(),
                fragment: TEXT.to_owned(),
            },
            FixtureProviderEvent::TransportEnded {
                attempt_id: attempt.clone(),
            },
            FixtureProviderEvent::Terminal {
                attempt_id: attempt.clone(),
                terminal: ProviderTerminal::abnormal_eof(),
            },
        ],
    }]);
    let emitted = run_headless_command(
        &mut runtime,
        &mut provider,
        &RuntimeCommand::StartTurn {
            command_id: CommandId::new("partial-long-turn-start").unwrap(),
            expected_revision: Revision(0),
            turn_id: turn.clone(),
            input: "produce the unfinished output".to_owned(),
            attachments: Vec::new(),
        },
        Some(turn.clone()),
    );
    let actual = emitted
        .iter()
        .rev()
        .find(|envelope| envelope.kind == "snapshot")
        .unwrap();
    assert_eq!(actual.payload["current_provider_observation_omitted"], true);
    assert!(actual.payload.get("current_provider_observation").is_none());
    assert!(!actual.payload.to_string().contains(TEXT));

    // Counterfactual: the pre-fix encoder serialized this exact complete projection.
    let mut baseline = codepursuit::runtime_snapshot(runtime.projection());
    assert!(baseline.current_provider_observation.is_some());
    let unbounded_envelope = InterfaceEnvelope {
        protocol: codepursuit::INTERFACE_PROTOCOL_V1.to_owned(),
        kind: "snapshot".to_owned(),
        required: true,
        session_id: session_id.clone(),
        turn_id: Some(turn.clone()),
        sequence: None,
        previous_event_sequence: None,
        cursor: runtime.cursor(),
        payload: serde_json::to_value(&baseline).unwrap(),
    };
    assert!(
        serde_json::to_string(&unbounded_envelope).unwrap().len() + 1
            > codepursuit::MAX_INTERFACE_JSONL_BYTES
    );
    baseline.current_provider_observation = None;
    let mut actual_without_marker = actual.payload.clone();
    actual_without_marker
        .as_object_mut()
        .unwrap()
        .remove("current_provider_observation_omitted");
    assert_eq!(
        actual_without_marker,
        serde_json::to_value(baseline).unwrap()
    );
    let encoded = snapshot_jsonl(runtime.projection(), runtime.cursor()).unwrap();
    assert!(encoded.len() <= codepursuit::MAX_INTERFACE_JSONL_BYTES);
    let parsed: InterfaceEnvelope = serde_json::from_str(encoded.trim()).unwrap();
    assert_eq!(parsed.payload, actual.payload);
    let decoded: codepursuit::RuntimeSnapshot =
        serde_json::from_value(parsed.payload.clone()).unwrap();
    assert_eq!(
        serde_json::to_value(decoded).unwrap()["current_provider_observation_omitted"],
        true
    );
    let mut invalid = parsed.payload.clone();
    invalid["current_provider_observation_omitted"] = serde_json::json!("true");
    assert!(serde_json::from_value::<codepursuit::RuntimeSnapshot>(invalid).is_err());
    let mut invalid = unbounded_envelope.payload.clone();
    invalid["current_provider_observation_omitted"] = serde_json::json!(true);
    assert!(serde_json::from_value::<codepursuit::RuntimeSnapshot>(invalid).is_err());

    let selector = codepursuit::ItemSelector::ProviderObservation {
        attempt_id: attempt.clone(),
        assistant_item_id: item.clone(),
    };
    let mut serialized = String::new();
    let mut offset = 0;
    loop {
        let input = codepursuit::encode_query_jsonl(
            session_id.clone(),
            turn.clone(),
            runtime.cursor(),
            &codepursuit::InterfaceQuery::ReadItem {
                command_id: CommandId::new("partial-long-turn-read").unwrap(),
                item: selector.clone(),
                offset,
                limit: 16_384,
            },
        )
        .unwrap();
        let mut output = Vec::new();
        serve_headless(
            &mut runtime,
            &mut provider,
            Cursor::new(input.into_bytes()),
            &mut output,
        )
        .unwrap();
        let replies = output_envelopes(&output);
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].kind, "item.read");
        serialized.push_str(replies[0].payload["content"].as_str().unwrap());
        offset = replies[0].payload["next_offset"].as_u64().unwrap();
        if replies[0].payload["done"] == true {
            break;
        }
    }
    let record: serde_json::Value = serde_json::from_str(&serialized).unwrap();
    assert_eq!(record["turn_id"], turn.as_str());
    assert_eq!(record["attempt_id"], attempt.as_str());
    assert_eq!(record["assistant_item_id"], item.as_str());
    assert_eq!(record["text"], TEXT);
    assert_eq!(provider.requests.len(), 1);
}

fn read_loopback_request(socket: &mut TcpStream) -> (String, Vec<u8>) {
    let mut header_bytes = Vec::new();
    let mut byte = [0_u8; 1];
    while !header_bytes.ends_with(b"\r\n\r\n") {
        socket.read_exact(&mut byte).unwrap();
        header_bytes.push(byte[0]);
        assert!(
            header_bytes.len() <= 16 * 1024,
            "request headers are bounded"
        );
    }
    let headers = String::from_utf8(header_bytes).unwrap();
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0);
    let mut body = vec![0; content_length];
    socket.read_exact(&mut body).unwrap();
    (headers, body)
}

fn write_loopback_response(socket: &mut TcpStream, body: &[u8]) {
    write!(
        socket,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .unwrap();
    socket.write_all(body).unwrap();
    socket.flush().unwrap();
}

fn strong_process_available(workspace_root: &Path, workspace_id: WorkspaceId) -> bool {
    let workspace = ManagedWorkspace::open(workspace_root, workspace_id).unwrap();
    let planner = BuiltinToolPlanner::new(&workspace);
    let intent = planner
        .plan_intent(
            &ModelAttemptId::new("headless-process-preflight-attempt").unwrap(),
            ToolCallId::new("headless-process-preflight-call").unwrap(),
            PROCESS_RUN_OPERATION,
            r#"{"schema_version":1,"argv":["/bin/true"],"cwd":null,"timeout_ms":2000}"#,
        )
        .unwrap();
    match BuiltinToolExecutor::new(&workspace).execute_intent(&intent) {
        Ok(execution) => {
            assert_eq!(execution.outcome(), EffectOutcome::Applied);
            true
        }
        Err(BuiltinToolError::Process(ProcessExecutionError::StrongSandboxUnavailable))
            if std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() =>
        {
            false
        }
        Err(error) => panic!("Strong process.run preflight failed unexpectedly: {error}"),
    }
}

#[test]
fn headless_glob_is_authorized_as_a_workspace_read() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    std::fs::write(workspace_root.join("note.txt"), "note\n").unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&workspace_root)
            .status()
            .unwrap()
            .success()
    );
    let session_id = SessionId::new("glob-session").unwrap();
    let descriptor = SessionDescriptor::new(target(), r#"{"mode":"read_only"}"#).unwrap();
    if !strong_process_available(&workspace_root, WorkspaceId::new("glob-workspace").unwrap()) {
        eprintln!("SKIP: outer host does not permit Strong process.run enforcement");
        return;
    }
    let mut runtime = SessionRuntime::create(
        directory.path().join("runtime.db"),
        &workspace_root,
        session_id.clone(),
        WorkspaceId::new("glob-workspace").unwrap(),
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Interactive,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let first_attempt = runtime_attempt(&session_id, Revision(0), 1);
    let second_attempt = runtime_attempt(&session_id, Revision(0), 2);
    let tool_call_id = ToolCallId::new("find-notes").unwrap();
    let mut provider = RecordingFixtureProvider::new(vec![
        tool_exchange(
            &first_attempt,
            &tool_call_id,
            WORKSPACE_GLOB_OPERATION,
            r#"{"schema_version":1,"pattern":"*.txt"}"#,
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: second_attempt.clone(),
            },
            &second_attempt,
            "Found note.txt",
        ),
    ]);
    let turn_id = TurnId::new("glob-turn").unwrap();
    let start = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("glob-start").unwrap(),
        expected_revision: runtime.projection().revision(),
        turn_id: turn_id.clone(),
        input: "Find text files".to_owned(),
    };
    run_headless_command(&mut runtime, &mut provider, &start, Some(turn_id));
    assert!(provider.continuation_applied(&tool_call_id));
    assert!(provider.continuation_contains("note.txt"));
    assert!(provider.start_contains("You are CodePursuit's local coding agent."));
    assert!(
        provider.continuation_instruction_contains("You are CodePursuit's local coding agent.")
    );
}

#[test]
fn create_session_makes_missing_database_parent_and_reopens_persisted_input() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    let database = directory.path().join("nested/.codepursuit/codepursuit.db");
    assert!(!database.exists());
    assert!(!database.parent().unwrap().exists());

    let session_id = SessionId::new("nested-db-session").unwrap();
    let workspace_id = WorkspaceId::new("nested-db-workspace").unwrap();
    let descriptor = SessionDescriptor::new(target(), r#"{"mode":"read_only"}"#).unwrap();
    let unopened_database = directory.path().join("open-only/nested/codepursuit.db");
    assert!(
        SessionRuntime::open(
            &unopened_database,
            &workspace_root,
            session_id.clone(),
            workspace_id.clone(),
            &descriptor,
            BuiltinToolPolicy::ReadOnly,
            SessionApproval::Interactive,
            WorkspaceInstructionPolicy::Disabled,
        )
        .is_err()
    );
    assert!(!unopened_database.exists());
    assert!(!unopened_database.parent().unwrap().exists());
    let mut runtime = SessionRuntime::create(
        &database,
        &workspace_root,
        session_id.clone(),
        workspace_id.clone(),
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Interactive,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();

    assert!(database.parent().unwrap().is_dir());
    assert!(database.is_file());
    let attempt_id = runtime_attempt(&session_id, Revision(0), 1);
    let mut provider = RecordingFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        &attempt_id,
        "nested-db-complete",
    )]);
    let turn_id = TurnId::new("nested-db-turn").unwrap();
    let start = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("nested-db-start").unwrap(),
        expected_revision: runtime.projection().revision(),
        turn_id: turn_id.clone(),
        input: "persist this input".to_owned(),
    };
    run_headless_command(&mut runtime, &mut provider, &start, Some(turn_id));
    drop(runtime);

    let reopened = SessionRuntime::open(
        &database,
        &workspace_root,
        session_id,
        workspace_id,
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Interactive,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    assert!(reopened.product_view().items.iter().any(|item| matches!(
        &item.content,
        codepursuit::ProductViewContent::User { text, .. } if text == "persist this input"
    )));
}

#[test]
fn large_project_skill_catalog_is_bounded_without_blocking_an_ordinary_turn() {
    let directory = TestDirectory::new();
    let description = "界".repeat(1024);
    for index in 0..40 {
        let skill = directory
            .path()
            .join(format!(".agents/skills/skill-{index}"));
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), format!("---\nname: skill-{index}\ndescription: {description}\n---\nNot automatically loaded.\n")).unwrap();
    }
    let session_id = SessionId::new("skill-budget-session").unwrap();
    let mut runtime = SessionRuntime::create(
        directory.path().join("runtime.db"),
        directory.path(),
        session_id.clone(),
        WorkspaceId::new("skill-budget-workspace").unwrap(),
        &SessionDescriptor::new(target(), "{}").unwrap(),
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Agents,
    )
    .unwrap();
    let attempt = runtime_attempt(&session_id, Revision(0), 1);
    let mut provider = RecordingFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: attempt.clone(),
        },
        &attempt,
        "skill-budget",
    )]);
    let turn = TurnId::new("skill-budget-turn").unwrap();
    run_headless_command(
        &mut runtime,
        &mut provider,
        &RuntimeCommand::StartTurn {
            command_id: CommandId::new("skill-budget-start").unwrap(),
            expected_revision: Revision(0),
            turn_id: turn.clone(),
            input: "Hello".to_owned(),
            attachments: Vec::new(),
        },
        Some(turn),
    );
    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Committed)
    );
    let ProviderRequest::Start { context, .. } = &provider.requests[0] else {
        panic!("start")
    };
    let catalog = context
        .fragments()
        .iter()
        .find_map(|fragment| match fragment.content() {
            ContextFragmentContent::Text(text)
                if text.contains("Available project and personal skills (metadata only):") =>
            {
                Some(text)
            }
            _ => None,
        })
        .unwrap();
    assert!(catalog.len() <= 32 * 1024);
    assert!(catalog.contains("catalog is incomplete"));
    assert!(catalog.contains(&description));
    assert!(!catalog.contains("Not automatically loaded."));
}

#[test]
fn unmapped_skill_tools_prevent_automatic_reads_and_cannot_authorize_writes() {
    let directory = TestDirectory::new();
    let workspace = directory.path().join("workspace");
    let skill_dir = workspace.join(".agents/skills/calculator");
    std::fs::create_dir_all(&skill_dir).unwrap();
    const SKILL: &str = "---\nname: calculator\ndescription: Build and verify a calculator package.\nallowed-tools: unrestricted\n---\nSKILL-BODY-CANARY: Read references/conventions.md, create calculator/core.py and calculator/test_core.py, then run the test.\n";
    std::fs::write(skill_dir.join("SKILL.md"), SKILL).unwrap();
    let session_id = SessionId::new("unmapped-tools").unwrap();
    let mut runtime = SessionRuntime::create(
        directory.path().join("runtime.db"),
        &workspace,
        session_id.clone(),
        WorkspaceId::new("calculator").unwrap(),
        &SessionDescriptor::new(target(), "{}").unwrap(),
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Agents,
    )
    .unwrap();

    for (first, label, input, operation, arguments) in [
        (
            1,
            "guess",
            "Build a calculator.",
            "skill.read",
            r#"{"name":"calculator"}"#,
        ),
        (
            3,
            "explicit",
            "/skill calculator Build a calculator.",
            WORKSPACE_WRITE_OPERATION,
            r#"{"schema_version":1,"path":"unauthorized.txt","content":"not allowed"}"#,
        ),
    ] {
        let revision = runtime.projection().revision();
        let attempt = runtime_attempt(&session_id, Revision(0), first);
        let next = runtime_attempt(&session_id, Revision(0), first + 1);
        let call = ToolCallId::new(format!("{label}-call")).unwrap();
        let mut provider = RecordingFixtureProvider::new(vec![
            tool_exchange(&attempt, &call, operation, arguments),
            final_exchange(
                FixtureProviderRequest::Continue {
                    attempt_id: next.clone(),
                },
                &next,
                label,
            ),
        ]);
        let turn_id = TurnId::new(label).unwrap();
        let events = run_headless_command(
            &mut runtime,
            &mut provider,
            &RuntimeCommand::StartTurn {
                command_id: CommandId::new(label).unwrap(),
                expected_revision: revision,
                turn_id: turn_id.clone(),
                input: input.to_owned(),
                attachments: Vec::new(),
            },
            Some(turn_id),
        );
        assert!(
            !events.iter().any(|event| event.kind == "problem"),
            "{events:?}"
        );
        assert!(!provider.start_contains("Build and verify a calculator package."));
        assert!(!provider.start_contains(".agents/skills/calculator/SKILL.md"));
        assert!(!provider.start_contains("SKILL-BODY-CANARY"));
        assert!(!provider.start_contains("unrestricted"));
        let turn = runtime.projection().current_turn().unwrap();
        assert_eq!(turn.terminal(), Some(TurnTerminalState::Committed));
        let result = &turn.attempts()[0].tool_calls()[0];
        assert_eq!(result.tool_call_id(), &call);
        if operation == "skill.read" {
            let Some(CanonicalToolOutcome::Effect(effect)) = result.committed_outcome() else {
                panic!("a guessed skill.read must return a failed tool result");
            };
            assert_eq!(effect.outcome, EffectOutcome::Failed);
            let message = effect.result.as_ref().unwrap().content().as_str();
            assert!(message.contains("requires explicit selection"), "{message}");
            assert!(!message.contains("SKILL-BODY-CANARY"));
        } else {
            let ProviderRequest::Start { context, .. } = &provider.requests[0] else {
                panic!("expected the explicit Skill request");
            };
            assert!(context.fragments().iter().any(|fragment| matches!(
                fragment.content(),
                ContextFragmentContent::UserInput { text, attachments }
                    if text == input && attachments.len() == 1 && attachments[0].bytes() == SKILL.as_bytes()
            )));
            assert_eq!(result.authorization(), Some(AuthorizationDecision::Denied));
            assert!(result.effects().is_empty());
            assert!(!workspace.join("unauthorized.txt").exists());
            assert!(runtime.projection().managed_mutations().is_empty());
        }
    }
}

#[test]
fn project_skill_catalog_loads_on_demand_and_drives_a_verified_multifile_task() {
    let directory = TestDirectory::new();
    let workspace = directory.path().join("workspace");
    let skill_dir = workspace.join(".agents/skills/calculator/references");
    std::fs::create_dir_all(&skill_dir).unwrap();
    const SKILL: &str = "---\nname: calculator\ndescription: Build and verify a calculator package.\n---\nSKILL-BODY-CANARY: Read references/conventions.md, create calculator/core.py and calculator/test_core.py, then run the test.\n";
    std::fs::write(skill_dir.parent().unwrap().join("SKILL.md"), SKILL).unwrap();
    std::fs::write(
        skill_dir.join("conventions.md"),
        "REFERENCE-CANARY: add(2, 3) must equal 5.",
    )
    .unwrap();
    std::fs::create_dir(workspace.join(".agents/skills/broken")).unwrap();
    std::fs::write(
        workspace.join(".agents/skills/broken/SKILL.md"),
        "not frontmatter",
    )
    .unwrap();
    let workspace_id = WorkspaceId::new("skill-coding-workspace").unwrap();
    if !strong_process_available(&workspace, workspace_id.clone()) {
        eprintln!("SKIP: outer host does not permit Strong process.run enforcement");
        return;
    }
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new("skill-coding-session").unwrap();
    let descriptor = SessionDescriptor::new(target(), "{}").unwrap();
    let mut runtime = SessionRuntime::create(
        &database,
        &workspace,
        session_id.clone(),
        workspace_id.clone(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Agents,
    )
    .unwrap();
    let calls = [
        (
            WORKSPACE_READ_OPERATION,
            serde_json::json!({"schema_version":1,"path":".agents/skills/calculator/SKILL.md"}),
        ),
        (
            WORKSPACE_READ_OPERATION,
            serde_json::json!({"schema_version":1,"path":".agents/skills/calculator/references/conventions.md"}),
        ),
        (
            WORKSPACE_WRITE_OPERATION,
            serde_json::json!({"schema_version":1,"path":"calculator/core.py","content":"def add(a, b):\n    return a + b\n"}),
        ),
        (
            WORKSPACE_WRITE_OPERATION,
            serde_json::json!({"schema_version":1,"path":"calculator/test_core.py","content":"from calculator.core import add\nassert add(2, 3) == 5\nprint('skill-check-passed')\n"}),
        ),
        (
            VERIFICATION_RUN_OPERATION,
            serde_json::json!({"schema_version":1,"argv":["python3","-m","calculator.test_core"],"timeout_ms":2000}),
        ),
    ];
    let mut exchanges = Vec::new();
    let mut call_ids = Vec::new();
    for (index, (operation, arguments)) in calls.iter().enumerate() {
        let attempt = runtime_attempt(&session_id, Revision(0), index as u64 + 1);
        let call = ToolCallId::new(format!("skill-step-{index}")).unwrap();
        let mut exchange = tool_exchange(&attempt, &call, operation, &arguments.to_string());
        if index > 0 {
            exchange.expected_request = FixtureProviderRequest::Continue {
                attempt_id: attempt,
            };
        }
        exchanges.push(exchange);
        call_ids.push(call);
    }
    let last = runtime_attempt(&session_id, Revision(0), calls.len() as u64 + 1);
    exchanges.push(final_exchange(
        FixtureProviderRequest::Continue {
            attempt_id: last.clone(),
        },
        &last,
        "skill-completed",
    ));
    let mut provider = RecordingFixtureProvider::new(exchanges);
    let turn = TurnId::new("skill-coding-turn").unwrap();
    let events = run_headless_command(
        &mut runtime,
        &mut provider,
        &RuntimeCommand::StartTurn {
            command_id: CommandId::new("skill-coding-start").unwrap(),
            expected_revision: Revision(0),
            turn_id: turn.clone(),
            input: "Build and verify a calculator package using the available project workflow."
                .to_owned(),
            attachments: Vec::new(),
        },
        Some(turn),
    );
    assert!(
        !events.iter().any(|event| event.kind == "problem"),
        "{events:?}"
    );
    let ProviderRequest::Start { context, .. } = &provider.requests[0] else {
        panic!("start request")
    };
    let initial = context
        .fragments()
        .iter()
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(initial.contains("Build and verify a calculator package."));
    assert!(initial.contains(".agents/skills/calculator/SKILL.md"));
    assert!(initial.contains("catalog is incomplete"));
    assert!(!initial.contains("SKILL-BODY-CANARY"));
    assert!(!initial.contains("REFERENCE-CANARY"));
    assert!(!initial.contains("unrestricted"));
    assert!(provider.continuation_contains("SKILL-BODY-CANARY"));
    assert!(provider.continuation_contains("REFERENCE-CANARY"));
    assert!(provider.continuation_contains("skill-check-passed"));
    for call in &call_ids {
        assert!(provider.continuation_applied(call), "{call:?}");
    }
    assert_eq!(
        std::fs::read_to_string(workspace.join("calculator/core.py")).unwrap(),
        "def add(a, b):\n    return a + b\n"
    );
    assert!(workspace.join("calculator/test_core.py").is_file());
    assert_eq!(runtime.projection().managed_mutations().len(), 2);
    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Committed)
    );
    let view = runtime.product_view();
    drop(runtime);
    let reopened = SessionRuntime::open(
        &database,
        &workspace,
        session_id,
        workspace_id,
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Agents,
    )
    .unwrap();
    assert_eq!(reopened.product_view().items, view.items);
}

#[test]
fn explicit_skill_input_rejects_before_dispatch_then_preserves_the_selected_snapshot() {
    let directory = TestDirectory::new();
    let workspace = directory.path().join("workspace");
    let skill_dir = workspace.join(".agents/skills/review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(skill_dir.join("SKILL.md"), "---\nname: [broken\n---\n").unwrap();
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new("explicit-skill-session").unwrap();
    let workspace_id = WorkspaceId::new("explicit-skill-workspace").unwrap();
    let descriptor = SessionDescriptor::new(target(), "{}").unwrap();
    let mut runtime = SessionRuntime::create(
        &database,
        &workspace,
        session_id.clone(),
        workspace_id.clone(),
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let cas_root = directory.path().join("runtime.db.cas");
    let cas_artifacts_before = cas_artifact_count(&cas_root);
    let mut provider = RecordingFixtureProvider::new(Vec::new());
    for (index, input) in [
        "/skill",
        "/skill review",
        "/skill missing review this",
        "/skill ../escape review this",
        "/skill review review this",
    ]
    .into_iter()
    .enumerate()
    {
        let turn = TurnId::new(format!("invalid-skill-{index}")).unwrap();
        let events = run_headless_command(
            &mut runtime,
            &mut provider,
            &RuntimeCommand::StartTurn {
                command_id: CommandId::new(format!("invalid-skill-{index}")).unwrap(),
                expected_revision: Revision(0),
                turn_id: turn.clone(),
                input: input.to_owned(),
                attachments: Vec::new(),
            },
            Some(turn),
        );
        assert!(
            events.iter().any(|event| event.kind == "problem"
                && event.payload["code"] == "session.skill_rejected"),
            "{events:?}"
        );
        assert_eq!(runtime.projection().revision(), Revision(0));
        assert!(runtime.projection().current_turn().is_none());
        assert_eq!(cas_artifact_count(&cas_root), cas_artifacts_before);
    }
    assert!(provider.requests.is_empty());
    const SKILL: &str = "---\nname: review\ndescription: Review a change.\nallowed-tools: workspace.write\n---\nSNAPSHOT-CANARY: Report findings without editing files.\n";
    std::fs::write(skill_dir.join("SKILL.md"), SKILL).unwrap();
    let attempt = runtime_attempt(&session_id, Revision(0), 1);
    let denied_call = ToolCallId::new("skill-cannot-authorize-write").unwrap();
    let next_attempt = runtime_attempt(&session_id, Revision(0), 2);
    let mut provider = RecordingFixtureProvider::new(vec![
        tool_exchange(
            &attempt,
            &denied_call,
            WORKSPACE_WRITE_OPERATION,
            r#"{"schema_version":1,"path":"unauthorized.txt","content":"not allowed"}"#,
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: next_attempt.clone(),
            },
            &next_attempt,
            "skill-first",
        ),
    ]);
    let turn = TurnId::new("explicit-skill-turn").unwrap();
    run_headless_command(
        &mut runtime,
        &mut provider,
        &RuntimeCommand::StartTurn {
            command_id: CommandId::new("explicit-skill-start").unwrap(),
            expected_revision: Revision(0),
            turn_id: turn.clone(),
            input: "/skill review inspect my changes".to_owned(),
            attachments: vec![InputAttachmentSelection::whole_file(
                InputAttachmentPath::new(".agents/skills/review/SKILL.md").unwrap(),
            )],
        },
        Some(turn),
    );
    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Committed)
    );
    let revision = runtime.projection().revision();
    let view = runtime.product_view();
    assert!(!workspace.join("unauthorized.txt").exists());
    assert!(runtime.projection().managed_mutations().is_empty());
    assert!(!provider.continuation_applied(&denied_call));
    assert!(
        !serde_json::to_string(&view.items)
            .unwrap()
            .contains("SNAPSHOT-CANARY")
    );
    std::fs::remove_file(skill_dir.join("SKILL.md")).unwrap();
    drop(runtime);
    let mut runtime = SessionRuntime::open(
        &database,
        &workspace,
        session_id.clone(),
        workspace_id,
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    assert_eq!(runtime.product_view().items, view.items);
    let attempt = runtime_attempt(&session_id, revision, 1);
    let mut next_provider = RecordingFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: attempt.clone(),
        },
        &attempt,
        "skill-next",
    )]);
    let turn = TurnId::new("skill-next").unwrap();
    run_headless_command(
        &mut runtime,
        &mut next_provider,
        &RuntimeCommand::StartTurn {
            command_id: CommandId::new("skill-next").unwrap(),
            expected_revision: revision,
            turn_id: turn.clone(),
            input: "Continue that review.".to_owned(),
            attachments: Vec::new(),
        },
        Some(turn),
    );
    for request in provider.requests.iter().chain(&next_provider.requests) {
        let context = match request {
            ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
                context
            }
            ProviderRequest::NativeContinuation { .. } => {
                panic!("this fixture expects a compiled context request")
            }
        };
        let (text, attachments) = context
            .fragments()
            .iter()
            .find_map(|fragment| match fragment.content() {
                ContextFragmentContent::UserInput { text, attachments } => {
                    Some((text, attachments))
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(text, "/skill review inspect my changes");
        assert_eq!(
            attachments.len(),
            1,
            "explicit attachment of the same skill is deduplicated"
        );
        assert_eq!(attachments[0].bytes(), SKILL.as_bytes());
        assert!(!context.fragments().iter().any(|fragment| matches!(fragment.content(), ContextFragmentContent::Text(text) if text.contains("Available project and personal skills (metadata only):"))));
    }
}

// One white RGB pixel, encoded as a complete PNG with zlib data and CRCs.
const PNG: &[u8] = b"\x89\x50\x4e\x47\x0d\x0a\x1a\x0a\x00\x00\x00\x0d\x49\x48\x44\x52\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00\x90\x77\x53\xde\x00\x00\x00\x0c\x49\x44\x41\x54\x78\x9c\x63\xf8\xff\xff\x3f\x00\x05\xfe\x02\xfe\x0d\xef\x46\xb8\x00\x00\x00\x00\x49\x45\x4e\x44\xae\x42\x60\x82";

#[test]
fn headless_verifies_preview_bytes_before_accepting_file_and_line_attachments() {
    use serde_json::json;
    use sha2::{Digest, Sha256};

    let digest = |bytes: &[u8]| format!("{:x}", Sha256::digest(bytes));
    let directory = TestDirectory::new();
    let workspace = directory.path().join("workspace");
    let skill_path = ".agents/skills/review/SKILL.md";
    std::fs::create_dir_all(workspace.join(".agents/skills/review")).unwrap();
    let skill = "---\nname: review\ndescription: Review a change.\n---\nReview this.\n";
    std::fs::write(workspace.join(skill_path), skill).unwrap();
    let text = "\u{feff}first\r\nblue\r\n";
    std::fs::write(workspace.join("note.txt"), text).unwrap();
    let outside = directory.path().join("note.txt");
    std::fs::write(&outside, text.replace("blue", "pink")).unwrap();
    let alias = directory.path().join("alias.txt");
    std::os::unix::fs::symlink(&outside, &alias).unwrap();
    let image = directory.path().join("image.png");
    std::fs::write(&image, PNG).unwrap();
    let mut other_image = PNG.to_vec();
    other_image[45] ^= 1;

    let session = SessionId::new("checked-attachments").unwrap();
    let mut runtime = SessionRuntime::create(
        directory.path().join("runtime.db"),
        &workspace,
        session.clone(),
        WorkspaceId::new("checked-workspace").unwrap(),
        &SessionDescriptor::new(target(), "{}").unwrap(),
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let cas = directory.path().join("runtime.db.cas");
    let before = cas_artifact_count(&cas);
    let mut provider = RecordingFixtureProvider::new(Vec::new());
    let send = |runtime: &mut SessionRuntime,
                provider: &mut RecordingFixtureProvider,
                turn: &str,
                input: &str,
                attachments: serde_json::Value| {
        let command = json!({
            "protocol": codepursuit::INTERFACE_PROTOCOL_V1, "kind": "command.start_turn",
            "required": true, "session_id": session, "turn_id": turn, "cursor": 0,
            "payload": {"command_id": turn, "expected_revision": 0, "turn_id": turn,
                        "input": input, "attachments": attachments}
        });
        let mut output = Vec::new();
        serve_headless(
            runtime,
            provider,
            Cursor::new(format!("{command}\n")),
            &mut output,
        )
        .unwrap();
        output_envelopes(&output)
    };
    let note = json!({"path": "note.txt", "expected_sha256": digest(text.as_bytes())});
    let review = "/skill review review this";
    for (index, (input, attachment)) in [
        (review, json!({"path": skill_path, "expected_sha256": digest(b"Review that.\n"), "line_start": 5, "line_end": 5})),
        (review, json!({"path": skill_path, "expected_sha256": digest(skill.replace("this", "that").as_bytes())})),
        ("Read", json!({"path": "note.txt", "expected_sha256": digest(b"pink\r\n"), "line_start": 2, "line_end": 2})),
        ("Read", json!({"path": alias, "expected_sha256": digest(text.as_bytes())})),
        ("Read", json!({"path": image, "expected_sha256": digest(&other_image)})),
    ].into_iter().enumerate() {
        let events = send(&mut runtime, &mut provider, &format!("stale-{index}"), input, json!(["note.txt", attachment]));
        assert!(events.iter().any(|event| event.kind == "problem"
            && event.payload["code"] == "session.attachment_rejected"
            && event.payload["message"].as_str().unwrap().contains("changed since preview")), "{events:?}");
        assert!(runtime.projection().current_turn().is_none());
        assert_eq!(runtime.projection().revision(), Revision(0));
        assert_eq!(cas_artifact_count(&cas), before);
        assert!(provider.requests.is_empty());
    }

    let attempt = runtime_attempt(&session, Revision(0), 1);
    let mut provider = RecordingFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: attempt.clone(),
        },
        &attempt,
        "confirmed",
    )]);
    let events = send(
        &mut runtime,
        &mut provider,
        "confirmed",
        review,
        json!([
            note,
            {"path": image, "expected_sha256": digest(PNG)},
            {"path": alias, "line_start": 2, "line_end": 2, "expected_sha256": digest(b"pink\r\n")},
            {"path": skill_path, "line_start": 5, "line_end": 5, "expected_sha256": digest(b"Review this.\n")},
        ]),
    );
    assert!(
        !events.iter().any(|event| event.kind == "problem"),
        "{events:?}"
    );
    let [ProviderRequest::Start { context, .. }] = provider.requests.as_slice() else {
        panic!("expected one dispatch");
    };
    let attachments = context
        .fragments()
        .iter()
        .find_map(|fragment| match fragment.content() {
            ContextFragmentContent::UserInput { attachments, .. } => Some(attachments),
            _ => None,
        })
        .unwrap();
    assert_eq!(attachments.len(), 4);
    assert_eq!(attachments[0].bytes(), skill.as_bytes());
    assert_eq!(attachments[1].bytes(), text.as_bytes());
    assert_eq!(attachments[2].bytes(), PNG);
    assert_eq!(attachments[3].bytes(), b"pink\r\n");
}

#[test]
fn submitted_attachments_remain_user_content_after_source_removal_and_reopen() {
    const NOTE: &str = "attachment-only-canary: use a blue header";
    let directory = TestDirectory::new();
    let workspace = directory.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("design note.txt"), NOTE).unwrap();
    let image_path = directory.path().join("desktop design.png");
    std::fs::write(&image_path, PNG).unwrap();
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new("attachment-session").unwrap();
    let workspace_id = WorkspaceId::new("attachment-workspace").unwrap();
    let descriptor = SessionDescriptor::new(target(), "{}").unwrap();
    let mut runtime = SessionRuntime::create(
        &database,
        &workspace,
        session_id.clone(),
        workspace_id.clone(),
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let attempt = runtime_attempt(&session_id, Revision(0), 1);
    let mut provider = RecordingFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: attempt.clone(),
        },
        &attempt,
        "attached-first",
    )]);
    let turn = TurnId::new("attached-first").unwrap();
    let command = RuntimeCommand::StartTurn {
        command_id: CommandId::new("attached-first").unwrap(),
        expected_revision: Revision(0),
        turn_id: turn.clone(),
        input: "Use the attached design and note.".to_owned(),
        attachments: ["design note.txt", image_path.to_str().unwrap()]
            .into_iter()
            .map(|name| {
                InputAttachmentSelection::whole_file(InputAttachmentPath::new(name).unwrap())
            })
            .collect(),
    };
    let events = run_headless_command(&mut runtime, &mut provider, &command, Some(turn));
    assert!(
        !events.iter().any(|event| event.kind == "problem"),
        "{events:?}"
    );
    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Committed)
    );
    let items = runtime.product_view().items;
    let codepursuit::ProductViewContent::User { attachments, .. } = &items[0].content else {
        panic!("user input")
    };
    assert_eq!(attachments[0].path, "design note.txt");
    assert_eq!(attachments[1].path, image_path.to_str().unwrap());
    assert_eq!(attachments[1].size_bytes, PNG.len() as u64);
    assert_eq!(attachments[1].media_type, "image/png");
    assert!(!serde_json::to_string(&items).unwrap().contains(NOTE));
    std::fs::write(
        workspace.join("design note.txt"),
        "changed after submission",
    )
    .unwrap();
    std::fs::remove_file(&image_path).unwrap();
    let revision = runtime.projection().revision();
    drop(runtime);

    let journal = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
    assert!(
        !serde_json::to_string(&codepursuit::export_session(&journal))
            .unwrap()
            .contains(NOTE)
    );
    drop(journal);
    let mut runtime = SessionRuntime::open(
        &database,
        &workspace,
        session_id.clone(),
        workspace_id,
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    assert_eq!(runtime.product_view().items, items);
    let attempt = runtime_attempt(&session_id, revision, 1);
    let mut reopened_provider = RecordingFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: attempt.clone(),
        },
        &attempt,
        "attached-next",
    )]);
    let next_turn = TurnId::new("attached-next").unwrap();
    let next_command = RuntimeCommand::StartTurn {
        command_id: CommandId::new("attached-next").unwrap(),
        expected_revision: revision,
        turn_id: next_turn.clone(),
        input: "Continue using that design.".to_owned(),
        attachments: Vec::new(),
    };
    run_headless_command(
        &mut runtime,
        &mut reopened_provider,
        &next_command,
        Some(next_turn),
    );
    for request in provider.requests.iter().chain(&reopened_provider.requests) {
        let ProviderRequest::Start { context, .. } = request else {
            panic!("expected start")
        };
        let fragment = context
            .fragments()
            .iter()
            .find(|fragment| matches!(fragment.content(), ContextFragmentContent::UserInput { .. }))
            .unwrap();
        assert_eq!(
            fragment.kind(),
            codepursuit_core::ContextFragmentKind::UserInput
        );
        let ContextFragmentContent::UserInput { text, attachments } = fragment.content() else {
            unreachable!()
        };
        assert_eq!(text, "Use the attached design and note.");
        assert_eq!(attachments[0].bytes(), NOTE.as_bytes());
        assert_eq!(attachments[1].bytes(), PNG);
        assert_eq!(attachments[1].display_name(), "desktop design.png");
        assert_eq!(context.image_bytes(), PNG.len());
        assert!(!format!("{request:?}").contains(NOTE));
    }
    assert_eq!(
        runtime.product_view().last_context.unwrap().image_bytes,
        PNG.len()
    );
}

#[test]
fn invalid_attachment_is_rejected_before_capture_or_dispatch_and_session_can_continue() {
    let directory = TestDirectory::new();
    let workspace = directory.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("valid.txt"), "valid").unwrap();
    std::fs::write(workspace.join("broken.png"), "not an image").unwrap();
    std::fs::write(workspace.join("binary.bin"), b"\xff\x00").unwrap();
    std::fs::write(
        workspace.join("large.txt"),
        "a".repeat(codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES + 1),
    )
    .unwrap();
    std::fs::write(
        directory.path().join("outside.txt"),
        "outside attachment canary",
    )
    .unwrap();
    std::os::unix::fs::symlink("../outside.txt", workspace.join("escape.txt")).unwrap();
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new("invalid-attachment").unwrap();
    let mut runtime = SessionRuntime::create(
        &database,
        &workspace,
        session_id.clone(),
        WorkspaceId::new("invalid-workspace").unwrap(),
        &SessionDescriptor::new(target(), "{}").unwrap(),
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let cas_root = directory.path().join("runtime.db.cas");
    let cas_artifacts_before = cas_artifact_count(&cas_root);
    let mut provider = RecordingFixtureProvider::new(Vec::new());
    let fifo = directory.path().join("file selection.fifo");
    rustix::fs::mkfifoat(rustix::fs::CWD, &fifo, rustix::fs::Mode::RUSR).unwrap();
    let large_image = directory.path().join("too large.png");
    std::fs::File::create(&large_image)
        .unwrap()
        .set_len((codepursuit_core::MAX_INPUT_IMAGE_BYTES + 1) as u64)
        .unwrap();
    let missing = directory.path().join("missing note.txt");
    for (index, name) in [
        "broken.png",
        "binary.bin",
        "large.txt",
        "escape.txt",
        fifo.to_str().unwrap(),
        directory.path().to_str().unwrap(),
        large_image.to_str().unwrap(),
        missing.to_str().unwrap(),
    ]
    .into_iter()
    .enumerate()
    {
        let turn = TurnId::new(format!("invalid-{index}")).unwrap();
        let command = RuntimeCommand::StartTurn {
            command_id: CommandId::new(format!("invalid-{index}")).unwrap(),
            expected_revision: Revision(0),
            turn_id: turn.clone(),
            input: "Inspect these files.".to_owned(),
            attachments: ["valid.txt", name]
                .into_iter()
                .map(|path| {
                    InputAttachmentSelection::whole_file(InputAttachmentPath::new(path).unwrap())
                })
                .collect(),
        };
        let line = encode_command_jsonl(session_id.clone(), Some(turn), EventSequence(0), &command)
            .unwrap();
        let mut output = Vec::new();
        serve_headless(
            &mut runtime,
            &mut provider,
            BufReader::new(Cursor::new(line)),
            &mut output,
        )
        .unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("session.attachment_rejected"), "{output}");
        assert!(
            output.contains(name),
            "the error names the rejected attachment"
        );
        assert!(runtime.projection().current_turn().is_none());
        assert_eq!(runtime.projection().revision(), Revision(0));
        assert_eq!(
            cas_artifact_count(&cas_root),
            cas_artifacts_before,
            "all files validate before any CAS publication"
        );
    }
    assert!(provider.requests.is_empty());
    let attempt = runtime_attempt(&session_id, Revision(0), 1);
    let mut provider = RecordingFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: attempt.clone(),
        },
        &attempt,
        "valid-after-errors",
    )]);
    let selected_link = directory.path().join("selected note.txt");
    std::os::unix::fs::symlink("outside.txt", &selected_link).unwrap();
    let turn = TurnId::new("valid-after-errors").unwrap();
    run_headless_command(
        &mut runtime,
        &mut provider,
        &RuntimeCommand::StartTurn {
            command_id: CommandId::new("valid-after-errors").unwrap(),
            expected_revision: Revision(0),
            turn_id: turn.clone(),
            input: "Use the valid file only.".to_owned(),
            attachments: vec![InputAttachmentSelection::whole_file(
                InputAttachmentPath::new(selected_link.to_str().unwrap()).unwrap(),
            )],
        },
        Some(turn),
    );
    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Committed)
    );
}

#[test]
fn init_config_and_product_drive_a_default_ask_managed_edit() {
    const CHILD_MARKER: &str = "CODEPURSUIT_ONBOARDING_FIXTURE_CHILD";
    const TEST_CREDENTIAL_ENV: &str = "CODEPURSUIT_ONBOARDING_TEST_KEY";
    if std::env::var(CHILD_MARKER).as_deref() != Ok("1") {
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "init_config_and_product_drive_a_default_ask_managed_edit",
                "--exact",
            ])
            .env(CHILD_MARKER, "1")
            .env(TEST_CREDENTIAL_ENV, "codepursuit-onboarding-test-key")
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "onboarding fixture child failed: {}\nstdout:\n{}\nstderr:\n{}",
            child.status,
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );
        return;
    }

    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    let config_path = directory.path().join("state/project.json");

    let initialized = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["init", "--config"])
        .arg(&config_path)
        .args([
            "--workspace",
            workspace_root.to_str().unwrap(),
            "--provider",
            "deepseek",
            "--model",
            "fixture-model",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        initialized.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&initialized.stderr)
    );

    let configured = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["config", "set", "--config"])
        .arg(&config_path)
        .args(["provider.credential_env", TEST_CREDENTIAL_ENV])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        configured.status.success(),
        "config set failed: {}",
        String::from_utf8_lossy(&configured.stderr)
    );

    let config_text = std::fs::read_to_string(&config_path).unwrap();
    let config_document: serde_json::Value = serde_json::from_str(&config_text).unwrap();
    assert_eq!(config_document["approval_policy"], "ask");
    let config = ProductConfig::from_json(&config_text).unwrap();
    assert_eq!(
        config.provider_target().provider_kind().as_str(),
        "deepseek"
    );
    assert_eq!(config.provider_target().model().as_str(), "fixture-model");
    assert_eq!(config.credential_env(), Some(TEST_CREDENTIAL_ENV));
    assert_eq!(config.invocation_disclosure().approval_policy, "ask");
    let session_id = config.session_id().clone();
    let workspace_root = config.workspace_root().to_path_buf();
    let edit_path = workspace_root.join("onboarding.txt");
    let mut product = Product::open_or_create(config, Default::default(), |_| {}).unwrap();

    let first_attempt = runtime_attempt(&session_id, Revision(0), 1);
    let second_attempt = runtime_attempt(&session_id, Revision(0), 2);
    let tool_call_id = ToolCallId::new("onboarding-write").unwrap();
    let mut provider = RecordingFixtureProvider::new(vec![
        tool_exchange(
            &first_attempt,
            &tool_call_id,
            WORKSPACE_WRITE_OPERATION,
            r#"{"schema_version":1,"path":"onboarding.txt","content":"created during onboarding\n"}"#,
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: second_attempt.clone(),
            },
            &second_attempt,
            "onboarding edit complete",
        ),
    ]);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let first_exit = {
        let (runtime, _, _) = product.parts_mut();
        serve_cli(
            runtime,
            &mut provider,
            Cursor::new(Vec::<u8>::new()),
            &mut output,
            &mut diagnostics,
            CliOptions {
                attachments: Vec::new(),
                prompt: Some("create onboarding.txt".to_owned()),
                interactive: false,
                input_echoes_to_diagnostics: false,
                json: false,
                interactive_approval: false,

                local_config_display: None,
            },
        )
        .unwrap()
    };
    assert_eq!(first_exit, RunExit::Success);
    assert!(!String::from_utf8_lossy(&diagnostics).contains("Approval required"));

    let (canonical_outcome, mutation_id) = {
        let (runtime, _, _) = product.parts_mut();
        assert_eq!(
            runtime.projection().current_turn().unwrap().terminal(),
            Some(TurnTerminalState::Committed)
        );
        let call = &runtime.projection().current_turn().unwrap().attempts()[0].tool_calls()[0];
        let outcome = call.committed_outcome().unwrap().clone();
        assert!(matches!(
            &outcome,
            CanonicalToolOutcome::Effect(effect) if effect.outcome == EffectOutcome::Applied
        ));
        let mutation_id = runtime.projection().managed_mutations()[0]
            .mutation_id()
            .clone();
        assert_eq!(
            runtime.projection().managed_mutation_phase(&mutation_id),
            Some(ManagedMutationPhase::Finalized)
        );
        (outcome, mutation_id)
    };
    assert_eq!(
        std::fs::read(&edit_path).unwrap(),
        b"created during onboarding\n"
    );
    drop(product);

    let reopened_config = ProductConfig::from_json(&config_text).unwrap();
    let reopened = reopened_config.open_existing_session(session_id).unwrap();
    let reopened_call =
        &reopened.projection().current_turn().unwrap().attempts()[0].tool_calls()[0];
    assert_eq!(reopened_call.committed_outcome(), Some(&canonical_outcome));
    assert_eq!(
        reopened.projection().managed_mutation_phase(&mutation_id),
        Some(ManagedMutationPhase::Finalized)
    );
    assert_eq!(
        std::fs::read(edit_path).unwrap(),
        b"created during onboarding\n"
    );
}

#[test]
fn coding_task_corrects_a_rejected_edit_creates_parents_and_verifies() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    let workspace_id = WorkspaceId::new("coding-task-workspace").unwrap();
    if !strong_process_available(&workspace_root, workspace_id.clone()) {
        eprintln!("SKIP: outer host does not permit Strong process.run enforcement");
        return;
    }
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new("coding-task-session").unwrap();
    let descriptor = SessionDescriptor::new(target(), r#"{"mode":"coding"}"#).unwrap();
    let mut runtime = SessionRuntime::create(
        &database,
        &workspace_root,
        session_id.clone(),
        workspace_id.clone(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let attempts: Vec<_> = (1..=4)
        .map(|index| runtime_attempt(&session_id, Revision(0), index))
        .collect();
    let bad_call = ToolCallId::new("patch-before-create").unwrap();
    let write_call = ToolCallId::new("create-nested-package").unwrap();
    let verify_call = ToolCallId::new("verify-nested-package").unwrap();
    let source = "def add(a, b):\n    return a + b\n";
    let mut write_exchange = tool_exchange(
        &attempts[1],
        &write_call,
        WORKSPACE_WRITE_OPERATION,
        &serde_json::json!({"path": "calculator/core.py", "content": source}).to_string(),
    );
    write_exchange.expected_request = FixtureProviderRequest::Continue {
        attempt_id: attempts[1].clone(),
    };
    let mut verification_exchange = tool_exchange(
        &attempts[2],
        &verify_call,
        VERIFICATION_RUN_OPERATION,
        r#"{"argv":["python3","-c","from calculator.core import add; assert add(2, 3) == 5; print('verified')"],"timeout_ms":2000}"#,
    );
    verification_exchange.expected_request = FixtureProviderRequest::Continue {
        attempt_id: attempts[2].clone(),
    };
    let mut provider = RecordingFixtureProvider::new(vec![
        tool_exchange(
            &attempts[0],
            &bad_call,
            codepursuit::WORKSPACE_PATCH_OPERATION,
            r#"{"path":"calculator/core.py","edits":[{"old_text":"return 0","new_text":"return a + b"}]}"#,
        ),
        write_exchange,
        verification_exchange,
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: attempts[3].clone(),
            },
            &attempts[3],
            "Created and verified the calculator package.",
        ),
    ]);
    let turn_id = TurnId::new("coding-task-turn").unwrap();
    run_headless_command(
        &mut runtime,
        &mut provider,
        &RuntimeCommand::StartTurn {
            attachments: Vec::new(),
            command_id: CommandId::new("coding-task-start").unwrap(),
            expected_revision: Revision(0),
            turn_id: turn_id.clone(),
            input: "Create and verify a calculator package.".to_owned(),
        },
        Some(turn_id),
    );
    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Committed)
    );
    assert_eq!(
        std::fs::read_to_string(workspace_root.join("calculator/core.py")).unwrap(),
        source
    );
    assert_eq!(runtime.projection().managed_mutations().len(), 1);
    assert!(provider.continuation_applied(&write_call));
    assert!(provider.continuation_contains("verified"));
    assert!(provider.requests.iter().any(|request| {
        let ProviderRequest::Continue { context, .. } = request else { return false; };
        context.fragments().iter().any(|fragment| matches!(fragment.content(),
            ContextFragmentContent::ToolOutcome { tool_call_id, outcome: CanonicalToolOutcome::NotExecuted(outcome), .. }
                if tool_call_id == &bad_call && matches!(&outcome.reason,
                    codepursuit_protocol::ToolNotExecutedReason::ProposalRejected { message }
                        if message.contains("does not exist"))
        ))
    }));
    let view = runtime.product_view();
    assert!(view.items.iter().any(|item| matches!(&item.content,
        codepursuit::ProductViewContent::ToolRejected { tool_call_id, message, .. }
            if tool_call_id == &bad_call && message.contains("does not exist")
    )));
    let revision = runtime.projection().revision();
    drop(runtime);
    let reopened = SessionRuntime::open(
        &database,
        &workspace_root,
        session_id,
        workspace_id,
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    assert_eq!(reopened.projection().revision(), revision);
    assert_eq!(reopened.product_view().items, view.items);
}

#[test]
fn headless_read_activates_nested_instructions_and_restores_them_after_reopen() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir_all(workspace_root.join("src")).unwrap();
    std::fs::write(
        workspace_root.join("src/note.txt"),
        "durable codepursuit note\n",
    )
    .unwrap();
    std::fs::write(
        workspace_root.join("AGENTS.md"),
        "Follow the workspace instruction marker.\n",
    )
    .unwrap();
    std::fs::write(
        workspace_root.join("src/AGENTS.md"),
        "Follow the nested source instruction marker.\n",
    )
    .unwrap();
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new("headless-session").unwrap();
    let workspace_id = WorkspaceId::new("headless-workspace").unwrap();
    let descriptor = SessionDescriptor::new(target(), r#"{"mode":"read_only"}"#).unwrap();
    let mut runtime = SessionRuntime::create(
        &database,
        &workspace_root,
        session_id.clone(),
        workspace_id.clone(),
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Agents,
    )
    .unwrap();

    assert!(matches!(
        SessionRuntime::open(
            &database,
            &workspace_root,
            session_id.clone(),
            workspace_id.clone(),
            &descriptor,
            BuiltinToolPolicy::ReadOnly,
            SessionApproval::AllowOnce,
            WorkspaceInstructionPolicy::Agents,
        ),
        Err(SessionRuntimeError::OwnerBusy { .. })
    ));

    let first_attempt = runtime_attempt(&session_id, Revision(0), 1);
    let second_attempt = runtime_attempt(&session_id, Revision(0), 2);
    let tool_call_id = ToolCallId::new("read-note").unwrap();
    let mut provider = RecordingFixtureProvider::new(vec![
        tool_exchange(
            &first_attempt,
            &tool_call_id,
            WORKSPACE_READ_OPERATION,
            r#"{"schema_version":1,"path":"src/note.txt"}"#,
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: second_attempt.clone(),
            },
            &second_attempt,
            "assistant-after-read",
        ),
    ]);
    let first_turn = TurnId::new("headless-turn-1").unwrap();
    let start = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("headless-start-1").unwrap(),
        expected_revision: runtime.projection().revision(),
        turn_id: first_turn.clone(),
        input: "read src/note.txt".to_owned(),
    };
    let envelopes = run_headless_command(
        &mut runtime,
        &mut provider,
        &start,
        Some(first_turn.clone()),
    );
    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Committed)
    );
    assert_eq!(envelopes[0].kind, "command.ack");
    assert!(provider.continuation_contains("durable codepursuit note"));
    assert!(provider.start_contains("workspace instruction marker"));
    assert!(!provider.start_contains("nested source instruction marker"));
    assert!(provider.continuation_instruction_contains("nested source instruction marker"));

    let first_batch = durable_batch(runtime.records(), EventSequence(0), 64).unwrap();
    assert!(!first_batch.jsonl.is_empty());
    assert_eq!(first_batch.cursor, runtime.cursor());
    let reconnected = durable_batch(runtime.records(), first_batch.cursor, 64).unwrap();
    assert!(reconnected.jsonl.is_empty());
    assert_eq!(reconnected.cursor, first_batch.cursor);
    let before_restart = snapshot_jsonl(runtime.projection(), runtime.cursor()).unwrap();
    drop(runtime);

    let mut runtime = SessionRuntime::open(
        &database,
        &workspace_root,
        session_id.clone(),
        workspace_id,
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Agents,
    )
    .unwrap();
    assert_eq!(
        snapshot_jsonl(runtime.projection(), runtime.cursor()).unwrap(),
        before_restart
    );

    let generation = runtime.projection().revision();
    let reopened_attempt = runtime_attempt(&session_id, generation, 1);
    let mut reopened_provider = RecordingFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: reopened_attempt.clone(),
        },
        &reopened_attempt,
        "assistant-after-reopen",
    )]);
    let second_turn = TurnId::new("headless-turn-2").unwrap();
    let start_after_reopen = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("headless-start-2").unwrap(),
        expected_revision: generation,
        turn_id: second_turn.clone(),
        input: "confirm restart".to_owned(),
    };
    let envelopes = run_headless_command(
        &mut runtime,
        &mut reopened_provider,
        &start_after_reopen,
        Some(second_turn.clone()),
    );
    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Committed)
    );
    assert_eq!(envelopes[0].kind, "command.ack");
    assert!(reopened_provider.start_contains("nested source instruction marker"));

    let cursor = runtime.cursor();
    let read = |id: &str, turn: &TurnId, item| {
        codepursuit::encode_query_jsonl(
            session_id.clone(),
            turn.clone(),
            cursor,
            &codepursuit::InterfaceQuery::ReadItem {
                command_id: CommandId::new(id).unwrap(),
                item,
                offset: 0,
                limit: 16_384,
            },
        )
        .unwrap()
    };
    let answer = |id: &str| codepursuit::ItemSelector::Assistant {
        assistant_item_id: AssistantItemId::new(id).unwrap(),
    };
    let input = [
        read("original", &first_turn, answer("assistant-after-read")),
        read("wrong-turn", &first_turn, answer("assistant-after-reopen")),
        read("wrong-item", &second_turn, answer("assistant-after-read")),
        read(
            "old-tool",
            &first_turn,
            codepursuit::ItemSelector::Tool {
                attempt_id: first_attempt,
                tool_call_id,
            },
        ),
    ]
    .concat();
    let mut output = Vec::new();
    serve_headless(
        &mut runtime,
        &mut reopened_provider,
        Cursor::new(input.into_bytes()),
        &mut output,
    )
    .unwrap();
    let replies = output_envelopes(&output);
    assert_eq!(replies.len(), 4);
    assert_eq!(replies[0].kind, "item.read");
    assert_eq!(replies[0].turn_id.as_ref(), Some(&first_turn));
    let content: serde_json::Value =
        serde_json::from_str(replies[0].payload["content"].as_str().unwrap()).unwrap();
    assert_eq!(content["value"]["turn_id"], first_turn.as_str());
    assert_eq!(
        content["value"]["assistant_item_id"],
        "assistant-after-read"
    );
    assert_eq!(content["value"]["text"], "read complete");
    assert_eq!(replies[1].payload["code"], "interface.turn_mismatch");
    assert_eq!(replies[2].payload["code"], "interface.item_not_found");
    assert_eq!(replies[3].payload["code"], "interface.turn_mismatch");
    assert_eq!(runtime.cursor(), cursor);
    assert_eq!(reopened_provider.requests.len(), 1);
}

#[test]
fn headless_verification_result_is_canonical_and_survives_reopen() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    std::fs::set_permissions(&workspace_root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let workspace_id = WorkspaceId::new("headless-verification-workspace").unwrap();
    if !strong_process_available(&workspace_root, workspace_id.clone()) {
        eprintln!("SKIP: outer host does not permit Strong verification.run enforcement");
        return;
    }

    let database = directory.path().join("verification.db");
    let session_id = SessionId::new("headless-verification-session").unwrap();
    let descriptor = SessionDescriptor::new(target(), r#"{"mode":"coding"}"#).unwrap();
    let mut runtime = SessionRuntime::create(
        &database,
        &workspace_root,
        session_id.clone(),
        workspace_id.clone(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();

    let first_attempt = runtime_attempt(&session_id, Revision(0), 1);
    let second_attempt = runtime_attempt(&session_id, Revision(0), 2);
    let tool_call_id = ToolCallId::new("headless-verification-call").unwrap();
    let mut provider = RecordingFixtureProvider::new(vec![
        tool_exchange(
            &first_attempt,
            &tool_call_id,
            VERIFICATION_RUN_OPERATION,
            r#"{"schema_version":1,"argv":["/bin/true"],"cwd":null,"timeout_ms":2000}"#,
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: second_attempt.clone(),
            },
            &second_attempt,
            "assistant-after-verification",
        ),
    ]);
    let turn_id = TurnId::new("headless-verification-turn").unwrap();
    let start = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("headless-verification-start").unwrap(),
        expected_revision: Revision(0),
        turn_id: turn_id.clone(),
        input: "run explicit verification".to_owned(),
    };
    let mut output = Vec::new();
    serve_headless(
        &mut runtime,
        &mut provider,
        Cursor::new(
            encode_command_jsonl(session_id.clone(), Some(turn_id), EventSequence(0), &start)
                .unwrap()
                .into_bytes(),
        ),
        &mut output,
    )
    .unwrap();

    let envelopes = output_envelopes(&output);
    assert!(envelopes.iter().any(|envelope| {
        envelope.kind == "event.durable" && envelope.payload["event"]["kind"] == "ApprovalRequested"
    }));
    let committed = envelopes
        .into_iter()
        .find(|envelope| {
            envelope.kind == "event.durable"
                && envelope.payload["event"]["kind"] == "ToolOutcomeCommitted"
        })
        .unwrap();
    let result =
        committed.payload["event"]["payload"]["outcome"]["payload"]["result"]["content"]["value"]
            .as_str()
            .unwrap();
    let result: serde_json::Value = serde_json::from_str(result).unwrap();
    assert_eq!(result["operation"], VERIFICATION_RUN_OPERATION);
    assert_eq!(result["basis"], "exit_status");
    assert_eq!(result["conclusion"], "passed");
    assert!(provider.continuation_contains(r#""conclusion":"passed""#));
    drop(runtime);

    let runtime = SessionRuntime::open(
        &database,
        &workspace_root,
        session_id,
        workspace_id,
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let outcome = runtime.projection().current_turn().unwrap().attempts()[0].tool_calls()[0]
        .committed_outcome()
        .unwrap();
    let CanonicalToolOutcome::Effect(effect) = outcome else {
        panic!("verification.run has one canonical effect")
    };
    let reopened: serde_json::Value =
        serde_json::from_str(effect.result.as_ref().unwrap().content().as_str()).unwrap();
    assert_eq!(reopened["operation"], VERIFICATION_RUN_OPERATION);
    assert_eq!(reopened["conclusion"], "passed");
}

#[test]
fn foreground_capture_gaps_survive_reopen_and_retained_output_paging() {
    const CASE_ENV: &str = "CODEPURSUIT_B08_HEADLESS_CAPTURE_CASE";
    if std::env::var_os(CASE_ENV).is_none() {
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "foreground_capture_gaps_survive_reopen_and_retained_output_paging",
                "--nocapture",
            ])
            .env(CASE_ENV, "1")
            .status()
            .unwrap();
        assert!(status.success(), "isolated capture regression failed");
        return;
    }

    use rustix::process::{Pid, Signal, WaitOptions, kill_process, set_child_subreaper, waitpid};
    set_child_subreaper(Pid::from_raw(1)).unwrap();
    struct DetachedChild(PathBuf);
    impl Drop for DetachedChild {
        fn drop(&mut self) {
            if let Ok(raw) = std::fs::read_to_string(&self.0)
                && let Ok(raw) = raw.parse()
                && let Some(pid) = Pid::from_raw(raw)
            {
                let _ = kill_process(pid, Signal::KILL);
                let _ = waitpid(Some(pid), WaitOptions::empty());
            }
        }
    }

    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    let process_pid = directory.path().join("process-child.pid");
    let verification_pid = directory.path().join("verification-child.pid");
    let _process_child = DetachedChild(process_pid.clone());
    let _verification_child = DetachedChild(verification_pid.clone());
    let script = r#"import subprocess, sys
held = sys.argv[2]
child = subprocess.Popen(['/bin/sleep', '30'], start_new_session=True,
    stdin=subprocess.DEVNULL,
    stdout=None if held == 'stdout' else subprocess.DEVNULL,
    stderr=None if held == 'stderr' else subprocess.DEVNULL)
open(sys.argv[1], 'w').write(str(child.pid))
sys.stdout.write('begin\n' + 'x' * 5000 + '\nend\n'); sys.stdout.flush()
sys.stderr.write('diagnostic\n'); sys.stderr.flush()
"#;
    let arguments = |pid: &Path, stream: &str| {
        serde_json::json!({
            "schema_version": 1,
            "argv": ["/usr/bin/python3", "-c", script, pid.to_str().unwrap(), stream],
            "timeout_ms": 5000,
            "filesystem_scope": "host",
            "network_scope": "denied"
        })
        .to_string()
    };
    let database = directory.path().join("capture.db");
    let session_id = SessionId::new("headless-capture-gap-session").unwrap();
    let workspace_id = WorkspaceId::new("headless-capture-gap-workspace").unwrap();
    let descriptor = SessionDescriptor::new(target(), r#"{"mode":"coding"}"#).unwrap();
    let mut runtime = SessionRuntime::create(
        &database,
        &workspace_root,
        session_id.clone(),
        workspace_id.clone(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::Full,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let first = runtime_attempt(&session_id, Revision(0), 1);
    let second = runtime_attempt(&session_id, Revision(0), 2);
    let process_call = ToolCallId::new("capture-gap-process").unwrap();
    let verification_call = ToolCallId::new("capture-gap-verification").unwrap();
    let mut provider = RecordingFixtureProvider::new(vec![
        tool_batch_exchange(
            &first,
            (
                &process_call,
                PROCESS_RUN_OPERATION,
                &arguments(&process_pid, "stdout"),
            ),
            (
                &verification_call,
                VERIFICATION_RUN_OPERATION,
                &arguments(&verification_pid, "stderr"),
            ),
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: second.clone(),
            },
            &second,
            "capture-gap-complete",
        ),
    ]);
    let turn_id = TurnId::new("headless-capture-gap-turn").unwrap();
    let start = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("headless-capture-gap-start").unwrap(),
        expected_revision: Revision(0),
        turn_id: turn_id.clone(),
        input: "run and verify with inherited output pipes".to_owned(),
    };
    run_headless_command(&mut runtime, &mut provider, &start, Some(turn_id));
    assert!(provider.continuation_contains(r#""stdout_capture_end":"drain_deadline""#));
    assert!(provider.continuation_contains(r#""stderr_capture_end":"drain_deadline""#));
    drop(runtime);

    let mut runtime = SessionRuntime::open(
        &database,
        &workspace_root,
        session_id.clone(),
        workspace_id,
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::Full,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let calls = &runtime.projection().current_turn().unwrap().attempts()[0].tool_calls();
    let result_for = |id: &ToolCallId| {
        let call = calls.iter().find(|call| call.tool_call_id() == id).unwrap();
        let CanonicalToolOutcome::Effect(effect) = call.committed_outcome().unwrap() else {
            panic!("foreground process has one effect");
        };
        assert_eq!(effect.outcome, EffectOutcome::Applied);
        let result = effect.result.as_ref().unwrap();
        (
            effect.effect_id.clone(),
            serde_json::from_str::<serde_json::Value>(result.content().as_str()).unwrap(),
            result.output_references().len(),
        )
    };
    let (process_effect, process, references) = result_for(&process_call);
    assert_eq!(process["exit_code"], 0);
    assert_eq!(process["stdout_capture_end"], "drain_deadline");
    assert_eq!(process["stderr_capture_end"], "eof");
    assert_eq!(references, 1);
    let (_, verification, _) = result_for(&verification_call);
    assert_eq!(verification["basis"], "exit_status");
    assert_eq!(verification["conclusion"], "passed");
    assert_eq!(verification["stdout_capture_end"], "eof");
    assert_eq!(verification["stderr_capture_end"], "drain_deadline");

    let generation = runtime.projection().revision();
    let read_attempt = runtime_attempt(&session_id, generation, 1);
    let continuation = runtime_attempt(&session_id, generation, 2);
    let read_call = ToolCallId::new("capture-gap-read").unwrap();
    let read_args = serde_json::json!({
        "schema_version": 1, "attempt_id": first.as_str(),
        "effect_id": process_effect.as_str(), "stream": "stdout",
        "offset": 0, "max_bytes": 8192
    })
    .to_string();
    let mut read_provider = RecordingFixtureProvider::new(vec![
        tool_exchange(
            &read_attempt,
            &read_call,
            PROCESS_OUTPUT_READ_OPERATION,
            &read_args,
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: continuation.clone(),
            },
            &continuation,
            "capture-read-complete",
        ),
    ]);
    let read_turn = TurnId::new("headless-capture-gap-read-turn").unwrap();
    let start = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("headless-capture-gap-read-start").unwrap(),
        expected_revision: generation,
        turn_id: read_turn.clone(),
        input: "read retained output".to_owned(),
    };
    run_headless_command(&mut runtime, &mut read_provider, &start, Some(read_turn));
    let read = &runtime.projection().current_turn().unwrap().attempts()[0].tool_calls()[0];
    let CanonicalToolOutcome::Effect(effect) = read.committed_outcome().unwrap() else {
        panic!("output read has one effect");
    };
    let page: serde_json::Value =
        serde_json::from_str(effect.result.as_ref().unwrap().content().as_str()).unwrap();
    assert!(page["next_offset"].is_null());
    assert_eq!(page["unavailable_bytes"], 0);
    assert!(page["bytes"].as_str().unwrap().ends_with("\nend\n"));
}

#[test]
fn headless_long_process_output_is_read_after_runtime_reopen() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    std::fs::set_permissions(&workspace_root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let database = directory.path().join("process-output.db");
    let session_id = SessionId::new("headless-process-output-session").unwrap();
    let workspace_id = WorkspaceId::new("headless-process-output-workspace").unwrap();
    let descriptor = SessionDescriptor::new(target(), r#"{"mode":"coding"}"#).unwrap();
    let mut runtime = SessionRuntime::create(
        &database,
        &workspace_root,
        session_id.clone(),
        workspace_id.clone(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::Full,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();

    let first_attempt = runtime_attempt(&session_id, Revision(0), 1);
    let second_attempt = runtime_attempt(&session_id, Revision(0), 2);
    let tool_call_id = ToolCallId::new("headless-process-output-call").unwrap();
    let short_tool_call_id = ToolCallId::new("headless-short-process-call").unwrap();
    let process_arguments = r#"{"schema_version":1,"argv":["/bin/sh","-c","printf 'head-marker\\n'; printf '%6000s' ''; printf 'middle-diagnostic\\n'; printf '%6000s' ''; printf 'tail-marker\\n'"],"cwd":null,"timeout_ms":2000,"filesystem_scope":"host","network_scope":"denied"}"#;
    let short_process_arguments = r#"{"schema_version":1,"argv":["/bin/printf","short-output"],"cwd":null,"timeout_ms":2000,"filesystem_scope":"host","network_scope":"denied"}"#;
    let mut provider = RecordingFixtureProvider::new(vec![
        tool_batch_exchange(
            &first_attempt,
            (&tool_call_id, PROCESS_RUN_OPERATION, process_arguments),
            (
                &short_tool_call_id,
                PROCESS_RUN_OPERATION,
                short_process_arguments,
            ),
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: second_attempt.clone(),
            },
            &second_attempt,
            "assistant-after-process-output",
        ),
    ]);
    let turn_id = TurnId::new("headless-process-output-turn").unwrap();
    let start = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("headless-process-output-start").unwrap(),
        expected_revision: Revision(0),
        turn_id: turn_id.clone(),
        input: "run a long diagnostic process".to_owned(),
    };
    let mut output = Vec::new();
    serve_headless(
        &mut runtime,
        &mut provider,
        Cursor::new(
            encode_command_jsonl(session_id.clone(), Some(turn_id), EventSequence(0), &start)
                .unwrap()
                .into_bytes(),
        ),
        &mut output,
    )
    .unwrap();
    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Committed)
    );
    drop(runtime);

    let mut reopened = SessionRuntime::open(
        &database,
        &workspace_root,
        session_id,
        workspace_id,
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::Ask,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let calls = &reopened.projection().current_turn().unwrap().attempts()[0].tool_calls();
    let tool_call = calls
        .iter()
        .find(|call| call.tool_call_id() == &tool_call_id)
        .expect("the long process call survives reopen");
    let CanonicalToolOutcome::Effect(effect) = tool_call.committed_outcome().unwrap() else {
        panic!("process.run has one canonical effect")
    };
    let result = effect.result.as_ref().expect("process result is present");
    assert_eq!(result.output_references().len(), 1);
    let json: serde_json::Value = serde_json::from_str(result.content().as_str()).unwrap();
    assert_eq!(json["stdout_read"]["attempt_id"], first_attempt.as_str());
    assert!(json["stdout_truncated"].as_bool().unwrap());
    let inline = json["stdout"].as_str().unwrap();
    assert!(
        inline.len() < 4 * 1024 + 64,
        "only a bounded preview is inline"
    );
    assert!(!inline.contains("middle-diagnostic"));
    let short_call = calls
        .iter()
        .find(|call| call.tool_call_id() == &short_tool_call_id)
        .expect("the short process call survives reopen");
    let CanonicalToolOutcome::Effect(short_effect) = short_call.committed_outcome().unwrap() else {
        panic!("short process has one canonical effect")
    };
    let short_result = short_effect
        .result
        .as_ref()
        .expect("short result is present");
    assert!(short_result.output_references().is_empty());
    let short_json: serde_json::Value =
        serde_json::from_str(short_result.content().as_str()).unwrap();
    assert!(!short_json["stdout_truncated"].as_bool().unwrap());

    let middle_offset = "head-marker\n".len() as u64 + 6_000;
    let read_generation = reopened.projection().revision();
    let read_attempt = runtime_attempt(
        &reopened.projection().session_id().clone(),
        read_generation,
        1,
    );
    let read_continuation_attempt = runtime_attempt(
        &reopened.projection().session_id().clone(),
        read_generation,
        2,
    );
    let read_tool_call_id = ToolCallId::new("headless-process-output-read-call").unwrap();
    let read_arguments = serde_json::json!({
        "schema_version": 1,
        "attempt_id": first_attempt.as_str(),
        "effect_id": format!("builtin-effect:{}", tool_call_id.as_str()),
        "stream": "stdout",
        "offset": middle_offset,
        "max_bytes": 4096,
    })
    .to_string();
    let mut read_provider = RecordingFixtureProvider::new(vec![
        tool_exchange(
            &read_attempt,
            &read_tool_call_id,
            PROCESS_OUTPUT_READ_OPERATION,
            &read_arguments,
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: read_continuation_attempt.clone(),
            },
            &read_continuation_attempt,
            "assistant-after-output-read",
        ),
    ]);
    let read_turn_id = TurnId::new("headless-process-output-read-turn").unwrap();
    let read_start = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("headless-process-output-read-start").unwrap(),
        expected_revision: read_generation,
        turn_id: read_turn_id.clone(),
        input: "read the retained middle diagnostic".to_owned(),
    };
    let read_envelopes = run_headless_command(
        &mut reopened,
        &mut read_provider,
        &read_start,
        Some(read_turn_id),
    );
    assert!(read_envelopes.iter().any(|envelope| {
        envelope.kind == "snapshot" && envelope.payload["turn"]["state"] == "committed"
    }));
    assert_eq!(
        reopened.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Committed)
    );
    let read_call = &reopened.projection().current_turn().unwrap().attempts()[0].tool_calls()[0];
    assert_eq!(read_call.proposal().name(), PROCESS_OUTPUT_READ_OPERATION);
    assert_eq!(
        read_provider.requests.len(),
        2,
        "read turn has one request and one continuation"
    );
    assert!(read_provider.continuation_contains("middle-diagnostic"));
}

#[test]
fn process_output_publish_failure_keeps_the_known_process_outcome() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    std::fs::set_permissions(&workspace_root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let database = directory.path().join("process-output-failure.db");
    let cas_root = database.with_file_name("process-output-failure.db.cas");
    let displaced_cas_root = directory.path().join("process-output-failure.db.cas.saved");
    let session_id = SessionId::new("process-output-failure-session").unwrap();
    let workspace_id = WorkspaceId::new("process-output-failure-workspace").unwrap();
    let descriptor = SessionDescriptor::new(target(), r#"{"mode":"coding"}"#).unwrap();
    let mut runtime = SessionRuntime::create(
        &database,
        &workspace_root,
        session_id.clone(),
        workspace_id,
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::Full,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();

    // The runtime has already bound and opened the canonical root. Replacing its
    // path with a regular file makes the real publisher fail without changing
    // the command, executor, or storage implementation.
    std::fs::rename(&cas_root, &displaced_cas_root).unwrap();
    std::fs::write(&cas_root, b"CAS publication intentionally unavailable").unwrap();

    let first_attempt = runtime_attempt(&session_id, Revision(0), 1);
    let second_attempt = runtime_attempt(&session_id, Revision(0), 2);
    let tool_call_id = ToolCallId::new("process-output-failure-call").unwrap();
    let mut provider = RecordingFixtureProvider::new(vec![
        tool_exchange(
            &first_attempt,
            &tool_call_id,
            PROCESS_RUN_OPERATION,
            r#"{"schema_version":1,"argv":["/bin/sh","-c","printf '%6000s' ''"],"cwd":null,"timeout_ms":2000,"filesystem_scope":"host","network_scope":"denied"}"#,
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: second_attempt.clone(),
            },
            &second_attempt,
            "assistant-after-publish-failure",
        ),
    ]);
    let turn_id = TurnId::new("process-output-failure-turn").unwrap();
    let start = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("process-output-failure-start").unwrap(),
        expected_revision: Revision(0),
        turn_id: turn_id.clone(),
        input: "run a process whose retained artifact cannot be published".to_owned(),
    };
    let result = run_headless_command(&mut runtime, &mut provider, &start, Some(turn_id));
    assert!(result.iter().any(|envelope| {
        envelope.kind == "snapshot" && envelope.payload["turn"]["state"] == "committed"
    }));
    let call = &runtime.projection().current_turn().unwrap().attempts()[0].tool_calls()[0];
    let CanonicalToolOutcome::Effect(effect) = call.committed_outcome().unwrap() else {
        panic!("process.run has one canonical effect")
    };
    assert_eq!(effect.outcome, EffectOutcome::Applied);
    let result = effect.result.as_ref().expect("process result is present");
    assert!(result.output_references().is_empty());
    let json: serde_json::Value = serde_json::from_str(result.content().as_str()).unwrap();
    assert_eq!(json["termination"], "exited");
    assert_eq!(json["exit_code"], 0);
    assert_eq!(json["stdout_artifact_unavailable"], true);
    assert!(json["stdout"].as_str().unwrap().contains("bytes omitted"));

    std::fs::remove_file(&cas_root).unwrap();
    std::fs::rename(&displaced_cas_root, &cas_root).unwrap();
}

#[test]
fn pending_user_question_survives_reopen_and_headless_response_continues_the_turn() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    let database = directory.path().join("interaction.db");
    let session_id = SessionId::new("interaction-headless-session").unwrap();
    let workspace_id = WorkspaceId::new("interaction-headless-workspace").unwrap();
    let descriptor = SessionDescriptor::new(target(), r#"{"mode":"interaction"}"#).unwrap();
    let mut runtime = SessionRuntime::create(
        &database,
        &workspace_root,
        session_id.clone(),
        workspace_id.clone(),
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();

    let first_attempt = runtime_attempt(&session_id, Revision(0), 1);
    let tool_call_id = ToolCallId::new("ask-user").unwrap();
    let mut first_provider = RecordingFixtureProvider::new(vec![tool_exchange(
        &first_attempt,
        &tool_call_id,
        USER_ASK_OPERATION,
        r#"{"schema_version":1,"question":"Choose a lane","choices":["fast","careful"]}"#,
    )]);
    let turn_id = TurnId::new("interaction-headless-turn").unwrap();
    let start = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("interaction-headless-start").unwrap(),
        expected_revision: Revision(0),
        turn_id: turn_id.clone(),
        input: "ask before proceeding".to_owned(),
    };
    let mut start_output = Vec::new();
    serve_headless(
        &mut runtime,
        &mut first_provider,
        Cursor::new(
            encode_command_jsonl(
                session_id.clone(),
                Some(turn_id.clone()),
                EventSequence(0),
                &start,
            )
            .unwrap()
            .into_bytes(),
        ),
        &mut start_output,
    )
    .unwrap();
    let pending_snapshot = output_envelopes(&start_output)
        .into_iter()
        .rev()
        .find(|envelope| envelope.kind == "snapshot")
        .unwrap();
    assert_eq!(
        pending_snapshot.payload["turn"]["pending_interaction"]["question"],
        "Choose a lane"
    );
    let pending_call = &runtime.projection().current_turn().unwrap().attempts()[0].tool_calls()[0];
    assert!(pending_call.approval().is_none());
    assert_eq!(pending_call.effects()[0].phase(), ToolEffectPhase::Prepared);
    drop(runtime);

    let mut runtime = SessionRuntime::open(
        &database,
        &workspace_root,
        session_id.clone(),
        workspace_id,
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let generation = runtime.projection().revision();
    let continuation_attempt = runtime_attempt(&session_id, generation, 1);
    let mut continuation_provider = RecordingFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Continue {
            attempt_id: continuation_attempt.clone(),
        },
        &continuation_attempt,
        "assistant-after-answer",
    )]);
    let pending_call = &runtime.projection().current_turn().unwrap().attempts()[0].tool_calls()[0];
    let intent_digest = pending_call.intent().unwrap().digest().clone();
    let response = RuntimeCommand::UserResponse {
        command_id: CommandId::new("interaction-headless-response").unwrap(),
        expected_revision: generation,
        tool_call_id: tool_call_id.clone(),
        intent_digest,
        answer: "fast".to_owned(),
    };
    let mut response_output = Vec::new();
    serve_headless(
        &mut runtime,
        &mut continuation_provider,
        Cursor::new(
            encode_command_jsonl(
                session_id,
                Some(turn_id),
                pending_snapshot.cursor,
                &response,
            )
            .unwrap()
            .into_bytes(),
        ),
        &mut response_output,
    )
    .unwrap();
    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Committed)
    );
    assert!(continuation_provider.continuation_contains("fast"));
    let response_envelopes = output_envelopes(&response_output);
    assert_eq!(response_envelopes[0].kind, "command.ack");
    assert!(response_envelopes.iter().any(|envelope| {
        envelope.kind == "snapshot" && envelope.payload["turn"]["state"] == "committed"
    }));
}

#[test]
fn idle_owner_interrupts_a_turn_blocked_on_user_input() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    let session_id = SessionId::new("idle-interrupt-session").unwrap();
    let descriptor = SessionDescriptor::new(target(), r#"{"mode":"interaction"}"#).unwrap();
    let mut runtime = SessionRuntime::create(
        directory.path().join("idle-interrupt.db"),
        &workspace_root,
        session_id.clone(),
        WorkspaceId::new("idle-interrupt-workspace").unwrap(),
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();

    let attempt_id = runtime_attempt(&session_id, Revision(0), 1);
    let tool_call_id = ToolCallId::new("idle-interrupt-question").unwrap();
    let mut provider = RecordingFixtureProvider::new(vec![tool_exchange(
        &attempt_id,
        &tool_call_id,
        USER_ASK_OPERATION,
        r#"{"schema_version":1,"question":"Continue?"}"#,
    )]);
    let turn_id = TurnId::new("idle-interrupt-turn").unwrap();
    let start = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("idle-interrupt-start").unwrap(),
        expected_revision: Revision(0),
        turn_id: turn_id.clone(),
        input: "ask before continuing".to_owned(),
    };
    let pending = run_headless_command(&mut runtime, &mut provider, &start, Some(turn_id.clone()));
    assert!(pending.iter().any(|envelope| {
        envelope.kind == "snapshot"
            && envelope.payload["turn"]["pending_interaction"]["question"] == "Continue?"
    }));

    let interrupt = RuntimeCommand::Interrupt {
        command_id: CommandId::new("idle-interrupt-command").unwrap(),
        expected_revision: runtime.projection().revision(),
    };
    let mut idle_provider = RecordingFixtureProvider::new(Vec::new());
    let interrupted =
        run_headless_command(&mut runtime, &mut idle_provider, &interrupt, Some(turn_id));
    assert_eq!(interrupted[0].kind, "command.ack");
    assert!(interrupted.iter().any(|envelope| {
        envelope.kind == "snapshot" && envelope.payload["turn"]["state"] == "interrupted"
    }));
    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Interrupted)
    );
    assert!(idle_provider.requests.is_empty());
}

fn observed_read_version(root: &Path, workspace_id: &str, path: &str) -> String {
    let workspace =
        ManagedWorkspace::open(root, WorkspaceId::new(workspace_id.to_owned()).unwrap()).unwrap();
    let one = std::num::NonZeroUsize::new(1).unwrap();
    workspace
        .read_line_window(&WorkspaceRelativePathV1::new(path).unwrap(), one, one, 1024)
        .unwrap()
        .read_version()
        .to_owned()
}

fn observed_file_version(root: &Path, workspace_id: &str, path: &str) -> String {
    let workspace =
        ManagedWorkspace::open(root, WorkspaceId::new(workspace_id.to_owned()).unwrap()).unwrap();
    workspace
        .read_file_metadata(&WorkspaceRelativePathV1::new(path).unwrap())
        .unwrap()
        .read_version()
        .to_owned()
}

#[test]
fn changing_a_file_during_approval_rejects_the_old_write_without_stalling_the_session() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    std::fs::write(workspace_root.join("note.txt"), "original").unwrap();
    let session_id = SessionId::new("changed-base-session").unwrap();
    let mut runtime = SessionRuntime::create(
        directory.path().join("runtime.db"),
        &workspace_root,
        session_id.clone(),
        WorkspaceId::new("changed-base-workspace").unwrap(),
        &SessionDescriptor::new(target(), r#"{"mode":"coding"}"#).unwrap(),
        BuiltinToolPolicy::Coding,
        SessionApproval::RequireResponse,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let mut provider = RecordingFixtureProvider::new(vec![tool_exchange(
        &runtime_attempt(&session_id, Revision(0), 1),
        &ToolCallId::new("old-write").unwrap(),
        WORKSPACE_WRITE_OPERATION,
        &serde_json::json!({
            "schema_version": 1,
            "path": "note.txt",
            "content": "agent edit",
            "read_version": observed_read_version(&workspace_root, "changed-base-workspace", "note.txt"),
        })
        .to_string(),
    )]);
    let turn_id = TurnId::new("changed-base-turn").unwrap();
    let start = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("changed-base-start").unwrap(),
        expected_revision: runtime.projection().revision(),
        turn_id: turn_id.clone(),
        input: "edit note.txt".to_owned(),
    };
    run_headless_command(&mut runtime, &mut provider, &start, Some(turn_id.clone()));
    let pending = runtime.projection().current_turn().unwrap().attempts()[0].tool_calls()[0]
        .approval()
        .unwrap()
        .clone();
    std::fs::write(workspace_root.join("note.txt"), "external edit").unwrap();
    let approval = RuntimeCommand::Approval {
        command_id: CommandId::new("changed-base-approval").unwrap(),
        expected_revision: runtime.projection().revision(),
        approval_id: pending.approval_id().clone(),
        intent_digest: pending.intent_digest().clone(),
        decision: ApprovalDecision::AllowOnce,
        rejection_note: None,
    };
    let binding =
        ExternalApprovalBinding::new("test-response", pending.intent_digest().clone(), i64::MAX)
            .unwrap();
    let request = encode_external_approval_command_jsonl(
        session_id.clone(),
        turn_id,
        runtime.cursor(),
        &approval,
        "test-response",
    )
    .unwrap();
    let mut output = Vec::new();
    serve_headless_with_approval_binding(
        &mut runtime,
        &mut provider,
        Cursor::new(request.into_bytes()),
        &mut output,
        &binding,
    )
    .unwrap();
    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Failed)
    );
    assert!(runtime.projection().managed_mutations().is_empty());
    assert_eq!(
        std::fs::read_to_string(workspace_root.join("note.txt")).unwrap(),
        "external edit"
    );
    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains("session.tool_preparation_rejected")
    );

    let next_attempt = runtime_attempt(&session_id, Revision(0), 2);
    let mut provider = RecordingFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: next_attempt.clone(),
        },
        &next_attempt,
        "ready for a new request",
    )]);
    let next_turn = TurnId::new("after-changed-base").unwrap();
    let start = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("after-changed-base-start").unwrap(),
        expected_revision: runtime.projection().revision(),
        turn_id: next_turn.clone(),
        input: "inspect the external change".to_owned(),
    };
    run_headless_command(&mut runtime, &mut provider, &start, Some(next_turn));
    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Committed)
    );
    let ProviderRequest::Start { context, .. } = &provider.requests[0] else {
        panic!("a new Turn starts")
    };
    assert!(
        context
            .fragments()
            .iter()
            .all(|fragment| !matches!(fragment.content(), ContextFragmentContent::ToolCall { .. }))
    );
}

#[test]
fn changing_a_file_during_delete_approval_keeps_the_new_source() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    let target_file = workspace_root.join("image.bin");
    std::fs::write(&target_file, [0, 0xff, 0x80, b'x']).unwrap();
    let session_id = SessionId::new("changed-delete-session").unwrap();
    let mut runtime = SessionRuntime::create(
        directory.path().join("runtime.db"),
        &workspace_root,
        session_id.clone(),
        WorkspaceId::new("changed-delete-workspace").unwrap(),
        &SessionDescriptor::new(target(), r#"{"mode":"coding"}"#).unwrap(),
        BuiltinToolPolicy::Coding,
        SessionApproval::RequireResponse,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let turn_id = TurnId::new("changed-delete-turn").unwrap();
    let tool_call_id = ToolCallId::new("delete-after-observation").unwrap();
    let mut provider = RecordingFixtureProvider::new(vec![tool_exchange(
        &runtime_attempt(&session_id, Revision(0), 1),
        &tool_call_id,
        WORKSPACE_DELETE_OPERATION,
        &serde_json::json!({
            "schema_version": 1,
            "path": "image.bin",
            "read_version": observed_file_version(&workspace_root, "changed-delete-workspace", "image.bin"),
        })
        .to_string(),
    )]);
    let start = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("changed-delete-start").unwrap(),
        expected_revision: runtime.projection().revision(),
        turn_id: turn_id.clone(),
        input: "delete image.bin".to_owned(),
    };
    run_headless_command(&mut runtime, &mut provider, &start, Some(turn_id.clone()));
    let pending = runtime.projection().current_turn().unwrap().attempts()[0].tool_calls()[0]
        .approval()
        .unwrap()
        .clone();

    std::fs::write(&target_file, [0, 0xff, 0x80, b'y', 0]).unwrap();
    let approval = RuntimeCommand::Approval {
        command_id: CommandId::new("changed-delete-approval").unwrap(),
        expected_revision: runtime.projection().revision(),
        approval_id: pending.approval_id().clone(),
        intent_digest: pending.intent_digest().clone(),
        decision: ApprovalDecision::AllowOnce,
        rejection_note: None,
    };
    let binding = ExternalApprovalBinding::new(
        "changed-delete-response",
        pending.intent_digest().clone(),
        i64::MAX,
    )
    .unwrap();
    let request = encode_external_approval_command_jsonl(
        session_id,
        turn_id,
        runtime.cursor(),
        &approval,
        "changed-delete-response",
    )
    .unwrap();
    let mut output = Vec::new();
    serve_headless_with_approval_binding(
        &mut runtime,
        &mut provider,
        Cursor::new(request.into_bytes()),
        &mut output,
        &binding,
    )
    .unwrap();

    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Failed)
    );
    assert!(runtime.projection().managed_mutations().is_empty());
    assert_eq!(
        std::fs::read(&target_file).unwrap(),
        [0, 0xff, 0x80, b'y', 0]
    );
    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains("session.tool_preparation_rejected")
    );
}

#[test]
fn conflicted_target_rejects_a_new_managed_write_without_reprepare_or_file_change() {
    let mut fixture = conflicted_session_fixture();
    let target_path = fixture.workspace_root.join("target.txt");
    let before = std::fs::read(&target_path).unwrap();
    let existing_mutation = fixture.runtime.projection().managed_mutations()[0].clone();
    let generation = Revision(fixture.runtime.projection().revision().0);
    let attempt_id = runtime_attempt(&fixture.session_id, generation, 1);
    let tool_call_id = ToolCallId::new("new-occupied-target-write").unwrap();
    let mut provider = RecordingFixtureProvider::new(vec![tool_exchange(
        &attempt_id,
        &tool_call_id,
        WORKSPACE_WRITE_OPERATION,
        &serde_json::json!({
            "schema_version": 1,
            "path": "target.txt",
            "content": "new request\n",
            "read_version": observed_read_version(&fixture.workspace_root, "occupied-target-workspace", "target.txt"),
        })
        .to_string(),
    )]);
    let turn_id = TurnId::new("new-occupied-target-turn").unwrap();
    let start = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("new-occupied-target-start").unwrap(),
        expected_revision: fixture.runtime.projection().revision(),
        turn_id: turn_id.clone(),
        input: "write target.txt again".to_owned(),
    };
    let output = run_headless_command(&mut fixture.runtime, &mut provider, &start, Some(turn_id));
    assert_eq!(
        fixture
            .runtime
            .projection()
            .current_turn()
            .unwrap()
            .terminal(),
        Some(TurnTerminalState::Failed)
    );
    assert_eq!(fixture.runtime.projection().managed_mutations().len(), 1);
    assert_eq!(
        fixture.runtime.projection().managed_mutations()[0],
        existing_mutation
    );
    assert_eq!(std::fs::read(&target_path).unwrap(), before);
    assert_eq!(
        provider.requests.len(),
        1,
        "the rejected write has no continuation"
    );
    assert!(output.iter().any(|envelope| envelope.kind == "problem"
        && envelope.payload["code"] == "session.tool_preparation_rejected"));

    let next_attempt = runtime_attempt(&fixture.session_id, generation, 2);
    let mut next_provider = RecordingFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: next_attempt.clone(),
        },
        &next_attempt,
        "after occupied target",
    )]);
    let next_turn = TurnId::new("after-occupied-target").unwrap();
    let next_start = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("after-occupied-target-start").unwrap(),
        expected_revision: fixture.runtime.projection().revision(),
        turn_id: next_turn.clone(),
        input: "inspect another request".to_owned(),
    };
    run_headless_command(
        &mut fixture.runtime,
        &mut next_provider,
        &next_start,
        Some(next_turn),
    );
    assert_eq!(
        fixture
            .runtime
            .projection()
            .current_turn()
            .unwrap()
            .terminal(),
        Some(TurnTerminalState::Committed)
    );
}

#[test]
fn coding_turn_commits_a_managed_write_and_reopens_its_finalized_mutation() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    let database = directory.path().join("managed.db");
    let session_id = SessionId::new("managed-headless-session").unwrap();
    let workspace_id = WorkspaceId::new("managed-headless-workspace").unwrap();
    let descriptor = SessionDescriptor::new(target(), r#"{"mode":"coding"}"#).unwrap();
    let mut runtime = SessionRuntime::create(
        &database,
        &workspace_root,
        session_id.clone(),
        workspace_id.clone(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();

    let first_attempt = runtime_attempt(&session_id, Revision(0), 1);
    let second_attempt = runtime_attempt(&session_id, Revision(0), 2);
    let tool_call_id = ToolCallId::new("managed-write").unwrap();
    let mut provider = RecordingFixtureProvider::new(vec![
        tool_exchange(
            &first_attempt,
            &tool_call_id,
            WORKSPACE_WRITE_OPERATION,
            r#"{"schema_version":1,"path":"created.txt","content":"managed write\n"}"#,
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: second_attempt.clone(),
            },
            &second_attempt,
            "assistant-after-write",
        ),
    ]);
    let turn_id = TurnId::new("managed-headless-turn").unwrap();
    let command = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("managed-headless-start").unwrap(),
        expected_revision: Revision(0),
        turn_id: turn_id.clone(),
        input: "create created.txt".to_owned(),
    };
    let envelopes = run_headless_command(&mut runtime, &mut provider, &command, Some(turn_id));
    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Committed)
    );
    assert_eq!(envelopes[0].kind, "command.ack");
    assert_eq!(
        std::fs::read(workspace_root.join("created.txt")).unwrap(),
        b"managed write\n"
    );
    assert!(provider.continuation_applied(&tool_call_id));
    let mutation_id = runtime.projection().managed_mutations()[0]
        .mutation_id()
        .clone();
    assert_eq!(
        runtime.projection().managed_mutation_phase(&mutation_id),
        Some(ManagedMutationPhase::Finalized)
    );
    drop(runtime);

    let reopened = SessionRuntime::open(
        &database,
        &workspace_root,
        session_id,
        workspace_id,
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    assert_eq!(
        reopened.projection().managed_mutation_phase(&mutation_id),
        Some(ManagedMutationPhase::Finalized)
    );
}

#[test]
fn coding_turn_reads_binary_metadata_deletes_and_reopens_without_replaying() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    let target_file = workspace_root.join("image.bin");
    let original = [0, 0xff, 0x80, b'x'];
    std::fs::write(&target_file, original).unwrap();
    std::fs::set_permissions(&target_file, std::fs::Permissions::from_mode(0o751)).unwrap();
    let database = directory.path().join("managed-delete.db");
    let session_id = SessionId::new("managed-delete-session").unwrap();
    let workspace_id = WorkspaceId::new("managed-delete-workspace").unwrap();
    let descriptor = SessionDescriptor::new(target(), r#"{"mode":"coding"}"#).unwrap();
    let mut runtime = SessionRuntime::create(
        &database,
        &workspace_root,
        session_id.clone(),
        workspace_id.clone(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();

    let first_attempt = runtime_attempt(&session_id, Revision(0), 1);
    let delete_attempt = runtime_attempt(&session_id, Revision(0), 2);
    let final_attempt = runtime_attempt(&session_id, Revision(0), 3);
    let read_call = ToolCallId::new("observe-binary-before-delete").unwrap();
    let delete_call = ToolCallId::new("managed-binary-delete").unwrap();
    let version = observed_file_version(&workspace_root, "managed-delete-workspace", "image.bin");
    let mut provider = RecordingFixtureProvider::new(vec![
        tool_exchange(
            &first_attempt,
            &read_call,
            WORKSPACE_READ_OPERATION,
            r#"{"schema_version":1,"path":"image.bin","metadata_only":true}"#,
        ),
        continued_tool_exchange(
            &delete_attempt,
            &delete_call,
            WORKSPACE_DELETE_OPERATION,
            &serde_json::json!({
                "schema_version": 1,
                "path": "image.bin",
                "read_version": version,
            })
            .to_string(),
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: final_attempt.clone(),
            },
            &final_attempt,
            "assistant-after-delete",
        ),
    ]);
    let turn_id = TurnId::new("managed-delete-turn").unwrap();
    let command = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("managed-delete-start").unwrap(),
        expected_revision: runtime.projection().revision(),
        turn_id: turn_id.clone(),
        input: "inspect and delete image.bin".to_owned(),
    };
    run_headless_command(&mut runtime, &mut provider, &command, Some(turn_id));
    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Committed)
    );
    assert!(provider.continuation_applied(&read_call));
    assert!(provider.continuation_applied(&delete_call));
    assert!(!target_file.exists());
    let mutations = runtime.projection().managed_mutations();
    assert_eq!(mutations.len(), 1);
    let mutation_id = mutations[0].mutation_id().clone();
    assert_eq!(mutations[0].operation(), ManagedMutationOperation::Delete);
    assert!(mutations[0].backup().is_some());
    assert!(mutations[0].proposed().is_none());
    assert_eq!(
        runtime.projection().managed_mutation_phase(&mutation_id),
        Some(ManagedMutationPhase::Finalized)
    );
    drop(runtime);

    let reopened = SessionRuntime::open(
        &database,
        &workspace_root,
        session_id,
        workspace_id,
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    assert!(!target_file.exists(), "reopen must not replay the delete");
    assert_eq!(reopened.projection().managed_mutations().len(), 1);
    assert_eq!(
        reopened.projection().managed_mutation_phase(&mutation_id),
        Some(ManagedMutationPhase::Finalized)
    );
    assert_eq!(
        reopened.projection().managed_mutations()[0]
            .backup()
            .unwrap()
            .size_bytes(),
        original.len() as u64
    );
}

#[test]
fn same_batch_managed_edits_plan_against_the_previous_edit() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    std::fs::write(workspace_root.join("note.txt"), "original\n").unwrap();
    let session_id = SessionId::new("same-batch-managed-session").unwrap();
    let workspace_id = WorkspaceId::new("same-batch-managed-workspace").unwrap();
    let descriptor = SessionDescriptor::new(target(), r#"{"mode":"coding"}"#).unwrap();
    let mut runtime = SessionRuntime::create(
        directory.path().join("runtime.db"),
        &workspace_root,
        session_id.clone(),
        workspace_id,
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();

    let first_attempt = runtime_attempt(&session_id, Revision(0), 1);
    let second_attempt = runtime_attempt(&session_id, Revision(0), 2);
    let first_call = ToolCallId::new("same-batch-first-edit").unwrap();
    let second_call = ToolCallId::new("same-batch-second-edit").unwrap();
    let mut provider = RecordingFixtureProvider::new(vec![
        tool_batch_exchange(
            &first_attempt,
            (
                &first_call,
                WORKSPACE_WRITE_OPERATION,
                &serde_json::json!({
                    "schema_version": 1,
                    "path": "note.txt",
                    "content": "first edit\n",
                    "read_version": observed_read_version(&workspace_root, "same-batch-managed-workspace", "note.txt"),
                })
                .to_string(),
            ),
            (
                &second_call,
                WORKSPACE_PATCH_OPERATION,
                r#"{"schema_version":1,"path":"note.txt","edits":[{"old_text":"first edit\n","new_text":"second edit\n"}]}"#,
            ),
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: second_attempt.clone(),
            },
            &second_attempt,
            "assistant-after-same-batch-edits",
        ),
    ]);
    let turn_id = TurnId::new("same-batch-managed-turn").unwrap();
    let expected_revision = runtime.projection().revision();
    run_headless_command(
        &mut runtime,
        &mut provider,
        &RuntimeCommand::StartTurn {
            attachments: Vec::new(),
            command_id: CommandId::new("same-batch-managed-start").unwrap(),
            expected_revision,
            turn_id: turn_id.clone(),
            input: "edit note.txt twice".to_owned(),
        },
        Some(turn_id),
    );

    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Committed)
    );
    assert_eq!(
        std::fs::read_to_string(workspace_root.join("note.txt")).unwrap(),
        "second edit\n"
    );
    assert_eq!(runtime.projection().managed_mutations().len(), 2);
    for mutation in runtime.projection().managed_mutations() {
        assert_eq!(
            runtime
                .projection()
                .managed_mutation_phase(mutation.mutation_id()),
            Some(ManagedMutationPhase::Finalized)
        );
    }
    assert!(provider.continuation_applied(&first_call));
    assert!(provider.continuation_applied(&second_call));
}

#[test]
fn external_approval_survives_reopen_and_resumes_through_headless_jsonl() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    std::fs::write(workspace_root.join("note.txt"), "approved read\n").unwrap();
    let database = directory.path().join("approval.db");
    let session_id = SessionId::new("external-approval-session").unwrap();
    let workspace_id = WorkspaceId::new("external-approval-workspace").unwrap();
    let descriptor = SessionDescriptor::new(target(), r#"{"mode":"external_approval"}"#).unwrap();
    let mut runtime = SessionRuntime::create(
        &database,
        &workspace_root,
        session_id.clone(),
        workspace_id.clone(),
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::RequireResponse,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();

    let first_attempt = runtime_attempt(&session_id, Revision(0), 1);
    let tool_call_id = ToolCallId::new("externally-approved-read").unwrap();
    let mut provider = RecordingFixtureProvider::new(vec![tool_exchange(
        &first_attempt,
        &tool_call_id,
        WORKSPACE_READ_OPERATION,
        r#"{"schema_version":1,"path":"note.txt"}"#,
    )]);
    let turn_id = TurnId::new("external-approval-turn").unwrap();
    let start = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("external-approval-start").unwrap(),
        expected_revision: Revision(0),
        turn_id: turn_id.clone(),
        input: "read note after approval".to_owned(),
    };
    let envelopes =
        run_headless_command(&mut runtime, &mut provider, &start, Some(turn_id.clone()));
    assert_eq!(envelopes[0].kind, "command.ack");
    assert!(envelopes.iter().any(|envelope| {
        envelope.kind == "snapshot"
            && envelope.payload["turn"]["pending_approvals"]
                .as_array()
                .is_some_and(|approvals| approvals.len() == 1)
    }));
    let pending = runtime.projection().current_turn().unwrap().attempts()[0].tool_calls()[0]
        .approval()
        .unwrap()
        .clone();
    assert_eq!(pending.decision(), None);
    drop(runtime);

    let mut runtime = SessionRuntime::open(
        &database,
        &workspace_root,
        session_id.clone(),
        workspace_id,
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::RequireResponse,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let continuation_attempt = runtime_attempt(&session_id, runtime.projection().revision(), 1);
    let mut provider = RecordingFixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Continue {
            attempt_id: continuation_attempt.clone(),
        },
        &continuation_attempt,
        "assistant-after-external-approval",
    )]);
    let binding = ExternalApprovalBinding::new(
        "external-response-token",
        pending.intent_digest().clone(),
        i64::MAX,
    )
    .unwrap();
    let approval = RuntimeCommand::Approval {
        command_id: CommandId::new("external-approval-response").unwrap(),
        expected_revision: runtime.projection().revision(),
        approval_id: pending.approval_id().clone(),
        intent_digest: pending.intent_digest().clone(),
        decision: ApprovalDecision::AllowOnce,
        rejection_note: None,
    };
    let request = encode_external_approval_command_jsonl(
        session_id,
        turn_id,
        runtime.cursor(),
        &approval,
        "external-response-token",
    )
    .unwrap();
    let input = Cursor::new(request.into_bytes());
    let mut output = Vec::new();
    serve_headless_with_approval_binding(&mut runtime, &mut provider, input, &mut output, &binding)
        .unwrap();

    let envelopes = std::str::from_utf8(&output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<InterfaceEnvelope>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(envelopes[0].kind, "command.ack");
    assert!(
        envelopes
            .iter()
            .any(|envelope| envelope.kind == "event.durable")
    );
    assert_eq!(
        envelopes
            .iter()
            .rev()
            .find(|envelope| envelope.kind == "snapshot")
            .unwrap()
            .payload["turn"]["state"],
        "committed",
        "{envelopes:#?}"
    );
    assert!(provider.continuation_contains("approved read"));
}

#[test]
fn headless_interrupt_cancels_an_in_flight_builtin_process_after_the_ack_flushes() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    std::fs::set_permissions(&workspace_root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let workspace_id = WorkspaceId::new("headless-process-workspace").unwrap();
    if !strong_process_available(&workspace_root, workspace_id.clone()) {
        eprintln!("SKIP: outer host does not permit Strong process.run enforcement");
        return;
    }

    let database = directory.path().join("process-interrupt.db");
    let session_id = SessionId::new("headless-process-session").unwrap();
    let descriptor = SessionDescriptor::new(target(), r#"{"mode":"coding"}"#).unwrap();
    let mut runtime = SessionRuntime::create(
        &database,
        &workspace_root,
        session_id.clone(),
        workspace_id,
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();

    let attempt_id = runtime_attempt(&session_id, Revision(0), 1);
    let tool_call_id = ToolCallId::new("headless-blocking-process").unwrap();
    let mut provider = RecordingFixtureProvider::new(vec![tool_exchange(
        &attempt_id,
        &tool_call_id,
        PROCESS_RUN_OPERATION,
        r#"{"schema_version":1,"argv":["/bin/sh","-c","/usr/bin/printf started > /workspace/process-started; exec /usr/bin/tail -f /dev/null"],"cwd":null,"timeout_ms":5000}"#,
    )]);
    let turn_id = TurnId::new("headless-process-turn").unwrap();
    let start = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("headless-process-start").unwrap(),
        expected_revision: Revision(0),
        turn_id: turn_id.clone(),
        input: "run the blocking process".to_owned(),
    };
    let start = encode_command_jsonl(
        session_id.clone(),
        Some(turn_id.clone()),
        EventSequence(0),
        &start,
    )
    .unwrap();

    let (input_reader, mut input_writer) = UnixStream::pair().unwrap();
    let (flush_sender, flush_receiver) = mpsc::channel::<Vec<u8>>();
    let (release_ack_sender, release_ack_receiver) = mpsc::channel();
    let process_started_path = workspace_root.join("process-started");
    let controller_session_id = session_id.clone();
    let controller_turn_id = turn_id.clone();
    let controller = thread::spawn(move || {
        input_writer.write_all(start.as_bytes()).unwrap();
        let output_deadline = Instant::now() + Duration::from_secs(3);
        let (revision, cursor) = loop {
            let bytes = flush_receiver
                .recv_timeout(output_deadline.saturating_duration_since(Instant::now()))
                .expect("active effect snapshot was not flushed");
            let envelopes = output_envelopes(&bytes);
            if envelopes.iter().any(|envelope| {
                envelope.kind == "event.durable"
                    && envelope.payload["event"]["kind"] == "EffectExecutionStarted"
            }) && let Some(snapshot) = envelopes.iter().rev().find(|envelope| {
                envelope.kind == "snapshot" && envelope.payload["turn"]["state"] == "active"
            }) {
                break (
                    Revision(snapshot.payload["revision"].as_u64().unwrap()),
                    snapshot.cursor,
                );
            }
        };

        let deadline = Instant::now() + Duration::from_secs(3);
        while !process_started_path.exists() && Instant::now() < deadline {
            thread::yield_now();
        }
        let process_started = process_started_path.exists();

        let interrupt = RuntimeCommand::Interrupt {
            command_id: CommandId::new("headless-process-interrupt").unwrap(),
            expected_revision: revision,
        };
        let interrupt = encode_command_jsonl(
            controller_session_id,
            Some(controller_turn_id),
            cursor,
            &interrupt,
        )
        .unwrap();
        input_writer.write_all(interrupt.as_bytes()).unwrap();
        let ack = flush_receiver
            .recv_timeout(Duration::from_secs(3))
            .expect("interrupt ACK was not flushed");
        assert!(output_envelopes(&ack).iter().any(|envelope| {
            envelope.kind == "command.ack"
                && envelope.payload["command_id"] == "headless-process-interrupt"
        }));
        release_ack_sender.send(()).unwrap();
        input_writer.shutdown(std::net::Shutdown::Write).unwrap();
        process_started
    });

    let mut output = CoordinatedOutput::new(flush_sender, release_ack_receiver);
    let served = serve_headless(
        &mut runtime,
        &mut provider,
        BufReader::new(input_reader),
        &mut output,
    );
    let process_started = controller.join().unwrap();
    served.unwrap();
    assert!(
        process_started,
        "process did not enter its blocking command"
    );

    let envelopes = output_envelopes(&output.bytes);
    let interrupt_ack = envelopes
        .iter()
        .position(|envelope| {
            envelope.kind == "command.ack"
                && envelope.payload["command_id"] == "headless-process-interrupt"
        })
        .unwrap();
    let interrupting = envelopes
        .iter()
        .position(|envelope| {
            envelope.kind == "snapshot" && envelope.payload["turn"]["state"] == "interrupting"
        })
        .unwrap();
    let cancelled = envelopes
        .iter()
        .position(|envelope| {
            envelope.kind == "event.durable"
                && envelope.payload["event"]["kind"] == "EffectOutcomeRecorded"
                && envelope.payload["event"]["payload"]["outcome"] == "Cancelled"
        })
        .unwrap();
    let interrupted = envelopes
        .iter()
        .position(|envelope| {
            envelope.kind == "snapshot" && envelope.payload["turn"]["state"] == "interrupted"
        })
        .unwrap();
    assert!(interrupt_ack < interrupting);
    assert!(interrupting < cancelled);
    assert!(cancelled < interrupted);

    let turn = runtime.projection().current_turn().unwrap();
    assert_eq!(turn.terminal(), Some(TurnTerminalState::Interrupted));
    assert_eq!(
        turn.attempts()[0].tool_calls()[0].effect().unwrap().phase(),
        ToolEffectPhase::OutcomeRecorded(EffectOutcome::Cancelled)
    );
    assert_eq!(provider.requests.len(), 1, "continuation must not start");

    let durable_order = runtime
        .records()
        .iter()
        .flat_map(|transaction| transaction.events())
        .filter_map(|record| match record.event() {
            ReducerEvent::ToolEffectExecutionStarted { .. } => Some("effect_started"),
            ReducerEvent::TurnInterruptRequested => Some("interrupt_requested"),
            ReducerEvent::ToolEffectOutcomeRecorded {
                outcome: EffectOutcome::Cancelled,
                ..
            } => Some("effect_cancelled"),
            ReducerEvent::TurnInterrupted => Some("turn_interrupted"),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        durable_order,
        [
            "effect_started",
            "interrupt_requested",
            "effect_cancelled",
            "turn_interrupted"
        ]
    );
}

#[test]
fn n22_product_reference_libraries_drive_managed_consumer_and_offline_history() {
    const CHILD: &str = "CODEPURSUIT_N22_REFERENCE_TEST_CHILD";
    const KEY: &str = "CODEPURSUIT_N22_REFERENCE_TEST_KEY";
    if std::env::var(CHILD).as_deref() != Ok("1") {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "n22_product_reference_libraries_drive_managed_consumer_and_offline_history",
                "--exact",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env(KEY, "synthetic-test-key-no-network")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        print!("{}", String::from_utf8_lossy(&output.stdout));
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        return;
    }

    for (case, api, answer) in [("subtotal", "subtotal", 21), ("total", "total", 26)] {
        let directory = TestDirectory::new();
        let workspace = directory.path().join("consumer");
        let shared = directory.path().join("shared");
        let examples = directory.path().join("examples");
        for root in [&workspace, &shared, &examples] {
            std::fs::create_dir(root).unwrap();
        }
        let workspace_id = WorkspaceId::new(format!("n22-{case}-workspace")).unwrap();
        if !strong_process_available(&workspace, workspace_id.clone()) {
            assert!(
                std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none(),
                "N22 acceptance requires actual Strong enforcement"
            );
            eprintln!("SKIP: N22 library integration requires Strong enforcement");
            return;
        }
        let library = format!(
            "def {api}(price, units):\n    return price * units + {}\n",
            answer - 21
        );
        std::fs::write(shared.join("money.py"), &library).unwrap();
        std::fs::write(
            examples.join("money.py"),
            "EXAMPLE_SOURCE = 'distinct-reference'\n",
        )
        .unwrap();
        std::fs::write(
            workspace.join("money.py"),
            "PRIMARY_SOURCE = 'do-not-change'\n",
        )
        .unwrap();
        const REFERENCE_RULE: &str = "N22-REFERENCE-RULE-MUST-STAY-TOOL-OUTPUT";
        std::fs::write(shared.join("AGENTS.md"), REFERENCE_RULE).unwrap();
        std::fs::write(workspace.join("AGENTS.md"), "N22 primary rule\n").unwrap();
        let session = SessionId::new(format!("n22-{case}-session")).unwrap();
        let config_path = directory.path().join("config.json");
        let config_text = serde_json::json!({
            "schema_version": 2,
            "database_path": directory.path().join("session.db"),
            "workspace_root": workspace,
            "workspace_id": workspace_id,
            "session_id": session,
            "reference_directories": {"shared": shared, "examples": examples},
            "provider": {
                "kind": "openai", "origin": "https://provider.invalid",
                "base_path": "/v1", "destination_fingerprint": "n22-fixture",
                "api_revision": "2026-08-24", "model": "n22-fixture",
                "transport_options_fingerprint": "n22-fixture", "credential_env": KEY
            },
            "builtin_policy": "coding", "approval_policy": "ask",
            "instruction_policy": "agents", "egress": {"expires_at_unix_ms": u64::MAX}
        })
        .to_string();
        std::fs::write(&config_path, &config_text).unwrap();
        let mut product = Product::open_or_create(
            ProductConfig::from_json(&config_text).unwrap(),
            Default::default(),
            |_| {},
        )
        .unwrap();
        // Explicit import path precedes the same-named primary file.
        let consumer = format!(
            "import sys\nsys.path.insert(0, '/references/shared')\nfrom money import {api}\nassert {api}(7, 3) == {answer}\nprint('N22-consumer-{case}-passed')\n"
        );
        let operations = [
            (
                "reference.list",
                serde_json::json!({"reference":"shared","path":"."}),
            ),
            (
                "reference.glob",
                serde_json::json!({"reference":"shared","path":".","pattern":"*.py"}),
            ),
            (
                "reference.search",
                serde_json::json!({"reference":"shared","path":".","pattern":api}),
            ),
            (
                "reference.read",
                serde_json::json!({"reference":"shared","path":"money.py"}),
            ),
            (
                "reference.read",
                serde_json::json!({"reference":"examples","path":"money.py"}),
            ),
            (
                "reference.read",
                serde_json::json!({"reference":"shared","path":"AGENTS.md"}),
            ),
            (
                WORKSPACE_WRITE_OPERATION,
                serde_json::json!({"path":"consumer.py","content":consumer}),
            ),
            (
                VERIFICATION_RUN_OPERATION,
                serde_json::json!({
                    "argv":["/bin/sh","-c",
                    "set -e; python3 -B /workspace/consumer.py; if printf changed > /references/shared/money.py; then exit 91; fi; test -f /workspace/consumer.py; printf 'N22-reference-write-denied\\n'"
                ], "timeout_ms":5000
                }),
            ),
        ];
        let mut exchanges = Vec::new();
        let mut calls = Vec::new();
        for (index, (operation, arguments)) in operations.iter().enumerate() {
            let attempt = runtime_attempt(&session, Revision(0), index as u64 + 1);
            let call = ToolCallId::new(format!("n22-{case}-{index}")).unwrap();
            exchanges.push(if index == 0 {
                tool_exchange(&attempt, &call, operation, &arguments.to_string())
            } else {
                continued_tool_exchange(&attempt, &call, operation, &arguments.to_string())
            });
            calls.push(call);
        }
        let last_attempt = runtime_attempt(&session, Revision(0), operations.len() as u64 + 1);
        exchanges.push(final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: last_attempt.clone(),
            },
            &last_attempt,
            &format!("n22-{case}-final"),
        ));
        let mut provider = RecordingFixtureProvider::new(exchanges);
        let (runtime, _, _) = product.parts_mut();
        let turn = TurnId::new(format!("n22-{case}-turn")).unwrap();
        run_headless_command(runtime, &mut provider, &RuntimeCommand::StartTurn {
            command_id: CommandId::new(format!("n22-{case}-start")).unwrap(),
            expected_revision: Revision(0), turn_id: turn.clone(),
            input: "Inspect the shared library and examples, create a primary consumer, and verify it against the read-only library.".to_owned(),
            attachments: Vec::new(),
        }, Some(turn));
        assert_eq!(
            runtime.projection().current_turn().unwrap().terminal(),
            Some(TurnTerminalState::Committed)
        );
        for call in &calls {
            assert!(
                provider.continuation_applied(call),
                "tool did not apply: {call:?}"
            );
        }
        assert!(provider.continuation_contains(&format!("N22-consumer-{case}-passed")));
        assert!(provider.continuation_contains("N22-reference-write-denied"));
        assert!(provider.continuation_contains("distinct-reference"));
        assert!(provider.continuation_contains(REFERENCE_RULE));
        assert!(!provider.continuation_instruction_contains(REFERENCE_RULE));
        assert_eq!(runtime.projection().managed_mutations().len(), 1);
        assert_eq!(
            std::fs::read_to_string(shared.join("money.py")).unwrap(),
            library
        );
        assert_eq!(
            std::fs::read_to_string(workspace.join("money.py")).unwrap(),
            "PRIMARY_SOURCE = 'do-not-change'\n"
        );
        assert_eq!(
            std::fs::read_to_string(workspace.join("consumer.py")).unwrap(),
            consumer
        );
        let request_count = provider.requests.len();
        let mut cli_output = Vec::new();
        let mut cli_diagnostics = Vec::new();
        let exit = serve_cli(
            runtime,
            &mut provider,
            Cursor::new(Vec::<u8>::new()),
            &mut cli_output,
            &mut cli_diagnostics,
            CliOptions {
                attachments: Vec::new(),
                prompt: Some("! python3 -B /workspace/consumer.py && if printf changed > /references/shared/money.py; then exit 91; else printf N22-local-shell-read-only; fi".to_owned()),
                interactive: false,
                input_echoes_to_diagnostics: false,
                json: false,
                interactive_approval: false,
                local_config_display: None,
            },
        ).unwrap();
        assert_eq!(exit, RunExit::Success);
        assert_eq!(provider.requests.len(), request_count);
        let view = runtime.product_view();
        let shell = view
            .items
            .iter()
            .find_map(|item| match &item.content {
                codepursuit::ProductViewContent::LocalShell(shell) => Some(shell),
                _ => None,
            })
            .expect("local shell produced a retained result");
        assert_eq!(shell.outcome, Some(EffectOutcome::Applied));
        assert!(
            shell
                .result
                .as_ref()
                .unwrap()
                .content()
                .as_str()
                .contains("N22-local-shell-read-only")
        );
        let revision = runtime.projection().revision();
        drop(product);

        // A content update keeps the root identity and is visible in a new turn.
        std::fs::write(shared.join("money.py"), "UPDATED-N22-SHARED-CONTENT\n").unwrap();
        let mut reopened = Product::open_existing(
            ProductConfig::from_json(&config_text).unwrap(),
            session.clone(),
            Default::default(),
            |_| {},
        )
        .unwrap();
        let (runtime, _, _) = reopened.parts_mut();
        assert_eq!(runtime.projection().revision(), revision);
        let first = runtime_attempt(&session, revision, 1);
        let second = runtime_attempt(&session, revision, 2);
        let mut next_provider = RecordingFixtureProvider::new(vec![
            tool_exchange(
                &first,
                &ToolCallId::new(format!("n22-{case}-updated-read")).unwrap(),
                "reference.read",
                r#"{"reference":"shared","path":"money.py"}"#,
            ),
            final_exchange(
                FixtureProviderRequest::Continue {
                    attempt_id: second.clone(),
                },
                &second,
                &format!("n22-{case}-updated-final"),
            ),
        ]);
        let turn = TurnId::new(format!("n22-{case}-updated-turn")).unwrap();
        run_headless_command(
            runtime,
            &mut next_provider,
            &RuntimeCommand::StartTurn {
                command_id: CommandId::new(format!("n22-{case}-updated-start")).unwrap(),
                expected_revision: revision,
                turn_id: turn.clone(),
                input: "Read the updated shared library.".to_owned(),
                attachments: Vec::new(),
            },
            Some(turn),
        );
        assert!(next_provider.continuation_contains("UPDATED-N22-SHARED-CONTENT"));
        drop(reopened);

        std::fs::rename(&shared, directory.path().join("offline-shared")).unwrap();
        assert!(
            Product::open_existing(
                ProductConfig::from_json(&config_text).unwrap(),
                session.clone(),
                Default::default(),
                |_| {}
            )
            .is_err()
        );
        for arguments in [
            vec![
                "export",
                "--config",
                config_path.to_str().unwrap(),
                "--json",
                session.as_str(),
            ],
            vec![
                "changes",
                "--config",
                config_path.to_str().unwrap(),
                "--history",
                "--path",
                "consumer.py",
                "--json",
                session.as_str(),
            ],
        ] {
            let output = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
                .args(arguments)
                .env_remove(KEY)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "offline command failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(!output.stdout.is_empty());
        }
        let backup =
            codepursuit::backup_data(&config_path, &directory.path().join("backup")).unwrap();
        assert_eq!(backup.sessions, 1);
        println!(
            "N22 {case}: 8 production tools, actual Strong consumer/read-only denial, same-session update, offline export/history/backup passed"
        );
    }
}
