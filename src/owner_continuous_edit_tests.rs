use super::*;
use crate::tools::{BuiltinToolExecutor, BuiltinToolPlanner, WORKSPACE_READ_OPERATION};
use crate::{BuiltinToolPolicy, SessionApproval, WorkspaceInstructionPolicy};
use codepursuit_core::{
    AccountProfileIdentity, ProviderApiSurfaceV1, ProviderCancellationOutcome, ProviderEvent,
    ProviderKind, ProviderModelIdentity, ProviderPort, ProviderTargetV1, ProviderTerminal,
    ProviderTransportOptionsFingerprint, RuntimePortError, RuntimeProgress, RuntimeStep,
};
use codepursuit_protocol::{
    AssistantItemId, CommandId, ModelAttemptId, SessionId, ToolCallId, ToolResultContent, TurnId,
    WorkspaceId,
};
use codepursuit_storage::SessionDescriptor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone)]
struct NoopCancellation;

impl DispatchCancellation for NoopCancellation {
    fn cancel(&self) {}
}

#[derive(Clone)]
struct WriteSpec {
    call_id: &'static str,
    path: &'static str,
    content: &'static str,
}

#[derive(Clone)]
enum ProviderResponse {
    Writes(Vec<WriteSpec>),
    Text(&'static str),
    Process,
}

struct ApprovalProvider {
    responses: Vec<ProviderResponse>,
    next: usize,
    read_version: Option<String>,
}

impl ApprovalProvider {
    fn two_turns() -> Self {
        Self {
            responses: vec![
                ProviderResponse::Writes(vec![
                    WriteSpec {
                        call_id: "edit-one",
                        path: "one.txt",
                        content: "one",
                    },
                    WriteSpec {
                        call_id: "edit-two",
                        path: "two.txt",
                        content: "two",
                    },
                ]),
                ProviderResponse::Text("first Turn complete"),
                ProviderResponse::Writes(vec![WriteSpec {
                    call_id: "edit-three",
                    path: "three.txt",
                    content: "three",
                }]),
                ProviderResponse::Text("second Turn complete"),
            ],
            next: 0,
            read_version: None,
        }
    }

    fn one_write() -> Self {
        Self::one_write_with_read_version(None)
    }

    fn one_write_with_read_version(read_version: Option<String>) -> Self {
        Self {
            responses: vec![ProviderResponse::Writes(vec![WriteSpec {
                call_id: "edit-one",
                path: "one.txt",
                content: "one",
            }])],
            next: 0,
            read_version,
        }
    }

    fn process() -> Self {
        Self {
            responses: vec![ProviderResponse::Process],
            next: 0,
            read_version: None,
        }
    }
}

impl ProviderPort for ApprovalProvider {
    fn send(
        &mut self,
        request: codepursuit_core::ProviderRequest,
    ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        let attempt_id = request.attempt_id().clone();
        let response = self
            .responses
            .get(self.next)
            .cloned()
            .expect("the test Provider received an expected request");
        self.next += 1;
        Ok(match response {
            ProviderResponse::Writes(writes) => {
                write_events(attempt_id, &writes, self.read_version.as_deref())
            }
            ProviderResponse::Text(text) => completed_events(attempt_id, text),
            ProviderResponse::Process => process_events(attempt_id),
        })
    }

    fn cancel(
        &mut self,
        _attempt_id: &ModelAttemptId,
    ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
        Ok(ProviderCancellationOutcome::LocalTransportAborted)
    }
}

impl CancellableProviderPort for ApprovalProvider {
    type Cancellation = NoopCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        NoopCancellation
    }
}

fn completed_events(attempt_id: ModelAttemptId, text: &str) -> Vec<ProviderEvent> {
    let assistant_item_id = AssistantItemId::new(format!("{}:assistant", attempt_id.as_str()))
        .expect("test Assistant item ID is non-empty");
    vec![
        ProviderEvent::AssistantItemStarted {
            attempt_id: attempt_id.clone(),
            assistant_item_id: assistant_item_id.clone(),
        },
        ProviderEvent::AssistantTextDelta {
            attempt_id: attempt_id.clone(),
            assistant_item_id: assistant_item_id.clone(),
            fragment: text.to_owned(),
        },
        ProviderEvent::AssistantItemFinalized {
            attempt_id: attempt_id.clone(),
            assistant_item_id: assistant_item_id.clone(),
        },
        ProviderEvent::AssistantProposalAccepted {
            attempt_id: attempt_id.clone(),
            assistant_item_ids: vec![assistant_item_id],
            tool_call_ids: Vec::new(),
        },
        ProviderEvent::TransportEnded {
            attempt_id: attempt_id.clone(),
        },
        ProviderEvent::Terminal {
            attempt_id,
            terminal: ProviderTerminal::completed(),
        },
    ]
}

fn write_events(
    attempt_id: ModelAttemptId,
    writes: &[WriteSpec],
    read_version: Option<&str>,
) -> Vec<ProviderEvent> {
    let assistant_item_id = AssistantItemId::new(format!("{}:assistant", attempt_id.as_str()))
        .expect("test Assistant item ID is non-empty");
    let mut events = vec![
        ProviderEvent::AssistantItemStarted {
            attempt_id: attempt_id.clone(),
            assistant_item_id: assistant_item_id.clone(),
        },
        ProviderEvent::AssistantTextDelta {
            attempt_id: attempt_id.clone(),
            assistant_item_id: assistant_item_id.clone(),
            fragment: "I will update the requested files.".to_owned(),
        },
        ProviderEvent::AssistantItemFinalized {
            attempt_id: attempt_id.clone(),
            assistant_item_id: assistant_item_id.clone(),
        },
    ];
    let mut tool_call_ids = Vec::with_capacity(writes.len());
    for write in writes {
        let tool_call_id = ToolCallId::new(write.call_id).expect("test Tool call ID is non-empty");
        tool_call_ids.push(tool_call_id.clone());
        events.push(ProviderEvent::ToolCallStarted {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            name: crate::WORKSPACE_WRITE_OPERATION.to_owned(),
        });
        let mut arguments = serde_json::json!({
            "schema_version": 1,
            "path": write.path,
            "content": write.content,
        });
        if let Some(read_version) = read_version {
            arguments["read_version"] = serde_json::Value::String(read_version.to_owned());
        }
        events.push(ProviderEvent::ToolCallFinalized {
            attempt_id: attempt_id.clone(),
            tool_call_id,
            arguments: arguments.to_string(),
        });
    }
    events.extend([
        ProviderEvent::AssistantProposalAccepted {
            attempt_id: attempt_id.clone(),
            assistant_item_ids: vec![assistant_item_id],
            tool_call_ids,
        },
        ProviderEvent::TransportEnded {
            attempt_id: attempt_id.clone(),
        },
        ProviderEvent::Terminal {
            attempt_id,
            terminal: ProviderTerminal::completed(),
        },
    ]);
    events
}

fn process_events(attempt_id: ModelAttemptId) -> Vec<ProviderEvent> {
    let assistant_item_id = AssistantItemId::new(format!("{}:assistant", attempt_id.as_str()))
        .expect("test Assistant item ID is non-empty");
    let tool_call_id = ToolCallId::new("process-call").unwrap();
    vec![
        ProviderEvent::AssistantItemStarted {
            attempt_id: attempt_id.clone(),
            assistant_item_id: assistant_item_id.clone(),
        },
        ProviderEvent::AssistantTextDelta {
            attempt_id: attempt_id.clone(),
            assistant_item_id: assistant_item_id.clone(),
            fragment: "I will run the requested command.".to_owned(),
        },
        ProviderEvent::AssistantItemFinalized {
            attempt_id: attempt_id.clone(),
            assistant_item_id: assistant_item_id.clone(),
        },
        ProviderEvent::ToolCallStarted {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            name: crate::PROCESS_RUN_OPERATION.to_owned(),
        },
        ProviderEvent::ToolCallFinalized {
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            arguments: serde_json::json!({
                "schema_version": 1,
                "argv": ["printf", "hello"],
                "cwd": null,
                "timeout_ms": 1_000,
            })
            .to_string(),
        },
        ProviderEvent::AssistantProposalAccepted {
            attempt_id: attempt_id.clone(),
            assistant_item_ids: vec![assistant_item_id],
            tool_call_ids: vec![tool_call_id],
        },
        ProviderEvent::TransportEnded {
            attempt_id: attempt_id.clone(),
        },
        ProviderEvent::Terminal {
            attempt_id,
            terminal: ProviderTerminal::completed(),
        },
    ]
}

fn test_descriptor() -> SessionDescriptor {
    let target = ProviderTargetV1::new(
        ProviderKind::new("fixture").unwrap(),
        codepursuit_core::ProviderEndpointV1::new(
            "https://fixture.invalid",
            "/v1",
            "fixture-target",
        )
        .unwrap(),
        AccountProfileIdentity::profile("fixture-account").unwrap(),
        ProviderApiSurfaceV1::new("fixture", "v1").unwrap(),
        ProviderModelIdentity::new("fixture-model").unwrap(),
        ProviderTransportOptionsFingerprint::new("fixture-transport").unwrap(),
    );
    SessionDescriptor::new(target, r#"{"schema_version":1}"#).unwrap()
}

fn test_runtime(
    label: &str,
    approval: SessionApproval,
) -> (PathBuf, SessionId, WorkspaceId, SessionRuntime) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let directory = std::env::temp_dir().join(format!(
        "codepursuit-owner-continuous-edits-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir(&directory).unwrap();
    let session_id = SessionId::new(format!("continuous-{label}-session")).unwrap();
    let workspace_id = WorkspaceId::new(format!("continuous-{label}-workspace")).unwrap();
    let runtime = SessionRuntime::create(
        directory.join("runtime.db"),
        &directory,
        session_id.clone(),
        workspace_id.clone(),
        &test_descriptor(),
        BuiltinToolPolicy::Coding,
        approval,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    (directory, session_id, workspace_id, runtime)
}

fn initial_approval(
    runtime: &mut SessionRuntime,
    provider: &mut ApprovalProvider,
    turn_id: &str,
) -> RuntimeProgress {
    let step = runtime
        .start_turn_step(
            CommandId::new(format!("{turn_id}-start")).unwrap(),
            TurnId::new(turn_id).unwrap(),
            "update the files".to_owned(),
            Vec::new(),
        )
        .unwrap();
    let RuntimeStep::ProviderDispatch {
        attempt_id,
        request,
    } = step
    else {
        panic!("a new Turn dispatches to the Provider")
    };
    let step = runtime
        .complete_provider_step(attempt_id, Ok(provider.send(request).unwrap()))
        .unwrap();
    let RuntimeStep::Blocked(progress) = step else {
        panic!("the managed edit must stop at approval")
    };
    progress
}

fn workspace_read_version(runtime: &SessionRuntime, path: &str) -> String {
    let workspace = runtime.workspace_handle();
    let intent = BuiltinToolPlanner::new(workspace.as_ref())
        .plan_intent(
            &ModelAttemptId::new("continuous-edit-read-version-attempt").unwrap(),
            ToolCallId::new("continuous-edit-read-version-call").unwrap(),
            WORKSPACE_READ_OPERATION,
            &serde_json::json!({"schema_version":1,"path":path}).to_string(),
        )
        .unwrap();
    let read = BuiltinToolExecutor::new(workspace.as_ref())
        .execute_intent(&intent)
        .unwrap();
    let ToolResultContent::Text(text) = read.result().content() else {
        panic!("workspace.read returns text")
    };
    text.lines()
        .find_map(|line| line.strip_prefix("read_version: "))
        .expect("workspace.read returns its observed file version")
        .to_owned()
}

#[test]
fn interactive_allow_edits_covers_only_this_turn_and_not_reopen() {
    let (directory, session_id, workspace_id, mut runtime) =
        test_runtime("scope", SessionApproval::Interactive);
    let mut provider = ApprovalProvider::two_turns();
    let progress = initial_approval(&mut runtime, &mut provider, "scope-first-turn");
    assert!(matches!(progress, RuntimeProgress::ApprovalPending { .. }));
    assert!(!runtime.turn_edits_allowed());
    assert!(runtime.can_allow_turn_edits());

    let step = runtime
        .allow_turn_edits_step(CommandId::new("allow-first-turn-edits").unwrap())
        .unwrap();
    let RuntimeStep::ProviderDispatch {
        attempt_id,
        request,
    } = step
    else {
        panic!("both managed edits should finish before the next Provider dispatch")
    };
    assert!(runtime.turn_edits_allowed());
    assert_eq!(std::fs::read(directory.join("one.txt")).unwrap(), b"one");
    assert_eq!(std::fs::read(directory.join("two.txt")).unwrap(), b"two");
    assert_eq!(runtime.projection().managed_mutations().len(), 2);
    assert!(matches!(
        runtime
            .projection()
            .current_turn()
            .unwrap()
            .attempts()
            .first()
            .unwrap()
            .tool_calls()
            .iter()
            .map(|call| call.committed_outcome())
            .collect::<Vec<_>>()
            .as_slice(),
        [Some(_), Some(_)]
    ));

    let step = runtime
        .complete_provider_step(attempt_id, Ok(provider.send(request).unwrap()))
        .unwrap();
    assert!(matches!(
        step,
        RuntimeStep::Blocked(RuntimeProgress::Terminal(
            codepursuit_core::TurnTerminalState::Committed
        ))
    ));
    assert!(!runtime.turn_edits_allowed());
    assert!(!runtime.can_allow_turn_edits());

    let progress = initial_approval(&mut runtime, &mut provider, "scope-second-turn");
    assert!(matches!(progress, RuntimeProgress::ApprovalPending { .. }));
    assert!(!runtime.turn_edits_allowed());
    assert!(runtime.can_allow_turn_edits());

    let step = runtime
        .allow_turn_edits_step(CommandId::new("allow-second-turn-edits").unwrap())
        .unwrap();
    let RuntimeStep::ProviderDispatch {
        attempt_id,
        request,
    } = step
    else {
        panic!("the second Turn edit should complete after its own authorization")
    };
    assert!(runtime.turn_edits_allowed());
    assert_eq!(
        std::fs::read(directory.join("three.txt")).unwrap(),
        b"three"
    );
    drop(runtime);
    let mut runtime = SessionRuntime::open(
        directory.join("runtime.db"),
        &directory,
        session_id,
        workspace_id,
        &test_descriptor(),
        BuiltinToolPolicy::Coding,
        SessionApproval::Interactive,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    assert!(!runtime.turn_edits_allowed());
    assert!(!runtime.can_allow_turn_edits());
    let revision = runtime.projection().revision();
    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(codepursuit_core::TurnTerminalState::Failed)
    );
    assert!(matches!(
        runtime.complete_provider_step(attempt_id, provider.send(request)),
        Err(SessionRuntimeError::Runtime(
            codepursuit_core::RuntimeDriverError::DispatchIdentityMismatch
        )),
    ));
    assert_eq!(
        runtime.projection().revision(),
        revision,
        "a late reply cannot reopen the stopped request"
    );
    let read_version = workspace_read_version(&runtime, "one.txt");
    assert!(matches!(
        initial_approval(
            &mut runtime,
            &mut ApprovalProvider::one_write_with_read_version(Some(read_version)),
            "after-reopen"
        ),
        RuntimeProgress::ApprovalPending { .. }
    ));
    assert!(!runtime.turn_edits_allowed());
    drop(runtime);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn allow_edits_rejects_noninteractive_and_nonmanaged_approvals() {
    let (directory, _session_id, _workspace_id, mut noninteractive) =
        test_runtime("external", SessionApproval::RequireResponse);
    let mut provider = ApprovalProvider::one_write();
    let progress = initial_approval(&mut noninteractive, &mut provider, "external-turn");
    assert!(matches!(progress, RuntimeProgress::ApprovalPending { .. }));
    assert!(!noninteractive.can_allow_turn_edits());
    assert!(matches!(
        noninteractive
            .allow_turn_edits_step(CommandId::new("reject-external").unwrap())
            .unwrap_err(),
        SessionRuntimeError::TurnEditApprovalUnavailable
    ));
    assert!(
        noninteractive
            .projection()
            .current_turn()
            .is_some_and(|turn| turn.terminal().is_none())
    );
    drop(noninteractive);
    std::fs::remove_dir_all(directory).unwrap();

    let (directory, _session_id, _workspace_id, mut process_runtime) =
        test_runtime("process", SessionApproval::Interactive);
    let mut provider = ApprovalProvider::process();
    let progress = initial_approval(&mut process_runtime, &mut provider, "process-turn");
    assert!(matches!(progress, RuntimeProgress::ApprovalPending { .. }));
    assert!(!process_runtime.can_allow_turn_edits());
    assert!(matches!(
        process_runtime
            .allow_turn_edits_step(CommandId::new("reject-process").unwrap())
            .unwrap_err(),
        SessionRuntimeError::TurnEditApprovalUnavailable
    ));
    drop(process_runtime);
    std::fs::remove_dir_all(directory).unwrap();
}
