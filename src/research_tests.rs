use super::*;
use crate::research_child::tests::{
    CodingScriptProvider, ContinuationBudget, RejectedCompactionProvider, RejectedCompactionUsage,
};
use crate::{CliOptions, RunExit, serve_cli};
use codepursuit_core::{
    AccountProfileIdentity, ContextFragmentContent, ContextLimitSource, ContextReserveSource,
    ModelContextLimits, PlannedEffect, ProviderApiSurfaceV1, ProviderKind, ProviderModelIdentity,
    ProviderTargetV1, ProviderTerminal, ProviderTransportOptionsFingerprint, ProviderUsage,
    ToolIntent, ToolPrincipal, ToolPrincipalKind, UsageFinality, UsageSource,
};
use codepursuit_protocol::{
    AssistantItemId, CanonicalToolOutcome, EffectId, EffectOutcome, MAX_TOOL_RESULT_BYTES,
    ModelAttemptId, ReviewStartedPayload, SessionId, TurnId, WorkspaceId,
};
use codepursuit_storage::SqliteRuntimeJournal;
use std::collections::{BTreeMap, VecDeque};
use std::io::Cursor;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "codepursuit-research-product-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(root.join("workspace")).unwrap();
        std::fs::write(root.join("workspace/one.txt"), "first file").unwrap();
        std::fs::write(root.join("workspace/two.txt"), "second file").unwrap();
        Self(root)
    }

    fn descriptor(&self) -> SessionDescriptor {
        SessionDescriptor::new(
            ProviderTargetV1::new(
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
            ),
            "{}",
        )
        .unwrap()
    }

    fn runtime(&self) -> SessionRuntime {
        let db = self.0.join("parent.db");
        let workspace = Arc::new(
            ManagedWorkspace::open(
                self.0.join("workspace"),
                WorkspaceId::new("research-workspace").unwrap(),
            )
            .unwrap(),
        );
        let arguments = (SessionId::new("parent").unwrap(), self.descriptor());
        if db.exists() {
            SessionRuntime::open_in_workspace(
                &db,
                workspace,
                arguments.0,
                &arguments.1,
                BuiltinToolPolicy::Coding,
                SessionApproval::AllowOnce,
                WorkspaceInstructionPolicy::Disabled,
            )
            .unwrap()
        } else {
            SessionRuntime::create_in_workspace(
                &db,
                workspace,
                arguments.0,
                &arguments.1,
                BuiltinToolPolicy::Coding,
                SessionApproval::AllowOnce,
                WorkspaceInstructionPolicy::Disabled,
            )
            .unwrap()
        }
    }

    fn registry(
        &self,
        runtime: &SessionRuntime,
        observed: Arc<Mutex<Vec<ProviderRequest>>>,
    ) -> Arc<ResearchRegistry> {
        Arc::new(ResearchRegistry::new(
            runtime.workspace_handle(),
            self.0.join("parent.research"),
            runtime.projection().session_id().clone(),
            self.descriptor(),
            WorkspaceInstructionPolicy::Disabled,
            move |_, _, _, _| {
                Ok(Box::new(Script {
                    calls: VecDeque::from([
                        (
                            WORKSPACE_GLOB_OPERATION,
                            json!({"schema_version":1,"pattern":"*.txt"}),
                        ),
                        (
                            WORKSPACE_SEARCH_OPERATION,
                            json!({"schema_version":1,"pattern":"file","include":"*.txt"}),
                        ),
                        (
                            WORKSPACE_READ_OPERATION,
                            json!({"schema_version":1,"path":"one.txt"}),
                        ),
                        (
                            WORKSPACE_READ_OPERATION,
                            json!({"schema_version":1,"path":"two.txt"}),
                        ),
                        (
                            crate::WORKSPACE_WRITE_OPERATION,
                            json!({"schema_version":1,"path":"one.txt","content":"not allowed"}),
                        ),
                    ]),
                    observed: observed.clone(),
                }))
            },
        ))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn read_version_from_context(request: &ProviderRequest, target: &str) -> Option<String> {
    let context = match request {
        ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
            context
        }
        ProviderRequest::NativeContinuation { .. } => {
            panic!("this fixture expects a compiled context request")
        }
    };
    let expected_path_line = format!("path: {target}");
    context.fragments().iter().rev().find_map(|fragment| {
        let ContextFragmentContent::ToolOutcome { outcome, .. } = fragment.content() else {
            return None;
        };
        let CanonicalToolOutcome::Effect(effect) = outcome else {
            return None;
        };
        let result = effect.result.as_ref()?;
        let output = result.content().as_str();
        if !output.lines().any(|line| line == expected_path_line) {
            return None;
        }
        output
            .lines()
            .find_map(|line| line.strip_prefix("read_version: "))
            .map(str::to_owned)
    })
}

fn git_diff_result_from_context(request: &ProviderRequest) -> Option<&str> {
    let context = match request {
        ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
            context
        }
        ProviderRequest::NativeContinuation { .. } => {
            panic!("this fixture expects a compiled context request")
        }
    };
    let outcome =
        context
            .fragments()
            .iter()
            .rev()
            .find_map(|fragment| match fragment.content() {
                ContextFragmentContent::ToolOutcome { outcome, .. } => Some(outcome),
                _ => None,
            })?;
    let CanonicalToolOutcome::Effect(effect) = outcome else {
        return None;
    };
    if effect.outcome != EffectOutcome::Applied {
        return None;
    }
    let output = effect.result.as_ref()?.content().as_str();
    let (header, _) = output.split_once("\n\nstdout:\n")?;
    header
        .lines()
        .any(|line| line == "operation: git.diff")
        .then_some(output)
}

struct Script {
    calls: VecDeque<(&'static str, serde_json::Value)>,
    observed: Arc<Mutex<Vec<ProviderRequest>>>,
}

impl ProviderPort for Script {
    fn send(&mut self, request: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        let attempt = request.attempt_id().clone();
        let next_call = self.calls.pop_front().map(|(name, mut arguments)| {
            if name == GIT_READ_FILE_OPERATION && arguments["path"] == "$git.glob.first_path" {
                let path = research_outputs(&request)
                    .into_iter()
                    .rev()
                    .filter_map(|output| serde_json::from_str::<serde_json::Value>(&output).ok())
                    .find_map(|result| result["paths"][0].as_str().map(str::to_owned))
                    .expect("scripted read follows a successful git.glob result");
                arguments["path"] = json!(path);
            }
            if name == crate::WORKSPACE_WRITE_OPERATION {
                let target = arguments["path"]
                    .as_str()
                    .expect("scripted workspace.write has a target");
                let read_version = read_version_from_context(&request, target)
                    .expect("scripted replacement follows a successful workspace.read");
                arguments["read_version"] = json!(read_version);
            }
            if name == GIT_DIFF_OPERATION
                && arguments["byte_offset"]
                    .as_u64()
                    .is_some_and(|offset| offset != 0)
                && arguments.get("diff_version").is_none()
            {
                let output = git_diff_result_from_context(&request)
                    .expect("scripted git.diff continuation follows a successful first page");
                let header = output.split_once("\n\nstdout:\n").unwrap().0;
                let version = header
                    .lines()
                    .find_map(|line| line.strip_prefix("diff_version: "))
                    .expect("the first page provides a diff version");
                arguments["diff_version"] = json!(version);
            }
            (name, arguments)
        });
        let diff_summary = if next_call.is_none() {
            git_diff_result_from_context(&request)
                .and_then(|result| result.split_once("\n\nstdout:\n"))
                .and_then(|(_, streams)| streams.rsplit_once("\n\nstderr:\n"))
                .map(|(stdout, _)| format!("Git diff excerpt: {stdout}"))
        } else {
            None
        };
        self.observed.lock().unwrap().push(request);
        let mut events = if let Some((name, arguments)) = next_call {
            // Deliberately reuse the Provider-local ID across attempts and resumed Turns.
            let call = ToolCallId::new("same-provider-call").unwrap();
            vec![
                ProviderEvent::ToolCallStarted {
                    attempt_id: attempt.clone(),
                    tool_call_id: call.clone(),
                    name: name.to_owned(),
                },
                ProviderEvent::ToolCallFinalized {
                    attempt_id: attempt.clone(),
                    tool_call_id: call.clone(),
                    arguments: arguments.to_string(),
                },
                ProviderEvent::AssistantProposalAccepted {
                    attempt_id: attempt.clone(),
                    assistant_item_ids: vec![],
                    tool_call_ids: vec![call],
                },
            ]
        } else {
            let item = AssistantItemId::new("summary").unwrap();
            vec![
                ProviderEvent::AssistantItemStarted {
                    attempt_id: attempt.clone(),
                    assistant_item_id: item.clone(),
                },
                ProviderEvent::AssistantTextDelta {
                    attempt_id: attempt.clone(),
                    assistant_item_id: item.clone(),
                    fragment: diff_summary.unwrap_or_else(|| {
                        "Investigated both files; writes are not allowed.".to_owned()
                    }),
                },
                ProviderEvent::AssistantItemFinalized {
                    attempt_id: attempt.clone(),
                    assistant_item_id: item.clone(),
                },
                ProviderEvent::AssistantProposalAccepted {
                    attempt_id: attempt.clone(),
                    assistant_item_ids: vec![item],
                    tool_call_ids: vec![],
                },
            ]
        };
        events.extend([
            ProviderEvent::UsageObserved {
                attempt_id: attempt.clone(),
                usage: ProviderUsage::new(
                    UsageSource::ProviderReported,
                    UsageFinality::Final,
                    Some(12),
                    Some(3),
                    None,
                    None,
                    Some(15),
                )
                .unwrap(),
            },
            ProviderEvent::TransportEnded {
                attempt_id: attempt.clone(),
            },
            ProviderEvent::Terminal {
                attempt_id: attempt,
                terminal: ProviderTerminal::completed(),
            },
        ]);
        Ok(events)
    }
    fn cancel(
        &mut self,
        _: &ModelAttemptId,
    ) -> Result<codepursuit_core::ProviderCancellationOutcome, RuntimePortError> {
        Ok(codepursuit_core::ProviderCancellationOutcome::LocalTransportAborted)
    }
}

impl CancellableProviderPort for Script {
    type Cancellation = ProcessCancellation;
    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        ProcessCancellation::default()
    }

    fn select_model(
        &mut self,
        _model: ProviderModelIdentity,
        _effort: Option<codepursuit_providers::NativeReasoningEffort>,
        _anthropic_thinking: Option<codepursuit_providers::AnthropicThinking>,
        _gemini_thinking: Option<codepursuit_providers::GeminiThinking>,
    ) -> Result<(), RuntimePortError> {
        Ok(())
    }

    fn set_tool_directory(
        &mut self,
        _tools: Vec<codepursuit_providers::ProviderToolDefinition>,
    ) -> Result<(), RuntimePortError> {
        Ok(())
    }
}

#[derive(Debug)]
struct CountingBudgetConsumer(Arc<AtomicU64>);

impl codepursuit_core::ContextBudgetConsumer for CountingBudgetConsumer {
    fn assess(
        &self,
        _: &codepursuit_core::CompiledContext,
    ) -> Result<codepursuit_core::ContextBudgetAssessment, codepursuit_core::ContextBudgetError>
    {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(codepursuit_core::ContextBudgetAssessment::new(
            1,
            None,
            None,
            ContextReserveSource::Unknown,
            None,
            0,
            false,
        ))
    }
}

struct BudgetScript {
    inner: Script,
    limits_seen: Arc<Mutex<Option<ModelContextLimits>>>,
    assessments: Arc<AtomicU64>,
}

impl ProviderPort for BudgetScript {
    fn send(&mut self, request: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        self.inner.send(request)
    }

    fn cancel(
        &mut self,
        attempt_id: &ModelAttemptId,
    ) -> Result<codepursuit_core::ProviderCancellationOutcome, RuntimePortError> {
        self.inner.cancel(attempt_id)
    }
}

impl CancellableProviderPort for BudgetScript {
    type Cancellation = ProcessCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        ProcessCancellation::default()
    }

    fn context_budget_consumer(
        &self,
        limits: Option<ModelContextLimits>,
    ) -> Result<Option<Arc<dyn codepursuit_core::ContextBudgetConsumer>>, RuntimePortError> {
        *self.limits_seen.lock().unwrap() = limits;
        Ok(Some(Arc::new(CountingBudgetConsumer(Arc::clone(
            &self.assessments,
        )))))
    }
}

struct CompactingResearchProvider {
    inner: CodingScriptProvider,
    requests: Arc<AtomicU64>,
}

impl ProviderPort for CompactingResearchProvider {
    fn send(&mut self, request: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        self.requests.fetch_add(1, Ordering::Relaxed);
        self.inner.send(request)
    }

    fn cancel(
        &mut self,
        attempt_id: &ModelAttemptId,
    ) -> Result<codepursuit_core::ProviderCancellationOutcome, RuntimePortError> {
        self.inner.cancel(attempt_id)
    }
}

impl CancellableProviderPort for CompactingResearchProvider {
    type Cancellation = ProcessCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        ProcessCancellation::default()
    }

    fn context_budget_consumer(
        &self,
        _limits: Option<ModelContextLimits>,
    ) -> Result<Option<Arc<dyn codepursuit_core::ContextBudgetConsumer>>, RuntimePortError> {
        Ok(Some(Arc::new(ContinuationBudget(AtomicU64::new(0)))))
    }
}

fn compacting_registry(
    fixture: &Fixture,
    runtime: &SessionRuntime,
    requests: Arc<AtomicU64>,
    compactions: Arc<AtomicU64>,
) -> Arc<ResearchRegistry> {
    Arc::new(ResearchRegistry::new(
        runtime.workspace_handle(),
        fixture.0.join("parent.research"),
        runtime.projection().session_id().clone(),
        fixture.descriptor(),
        WorkspaceInstructionPolicy::Disabled,
        move |_, _, _, _| {
            Ok(Box::new(CompactingResearchProvider {
                inner: CodingScriptProvider {
                    requests: 0,
                    compaction_requests: Arc::clone(&compactions),
                },
                requests: Arc::clone(&requests),
            }))
        },
    ))
}

fn rejected_compaction_registry(
    fixture: &Fixture,
    runtime: &SessionRuntime,
    requests: Arc<AtomicU64>,
) -> Arc<ResearchRegistry> {
    Arc::new(ResearchRegistry::new(
        runtime.workspace_handle(),
        fixture.0.join("parent.research"),
        runtime.projection().session_id().clone(),
        fixture.descriptor(),
        WorkspaceInstructionPolicy::Disabled,
        move |_, _, _, _| {
            Ok(Box::new(RejectedCompactionProvider {
                rejection: codepursuit_core::ContextCompactionRejection::ToolCallsProposed,
                usage: RejectedCompactionUsage::Final,
                requests: Arc::clone(&requests),
                invocation_requests: 0,
            }))
        },
    ))
}

fn assert_rejected_compaction_result_usage(result: &serde_json::Value) {
    assert_eq!(result["model_requests"], 2);
    assert_eq!(result["tool_calls"], 1);
    let usage = result["usage"].as_array().unwrap();
    assert_eq!(
        usage.len(),
        2,
        "both task and rejected compaction must be returned"
    );
    assert_eq!(usage[0]["total_tokens"], 6);
    assert_eq!(usage[1]["source"], "provider_reported");
    assert_eq!(usage[1]["finality"], "final");
    assert_eq!(usage[1]["input_tokens"], 321);
    assert_eq!(usage[1]["output_tokens"], 12);
    assert_eq!(usage[1]["total_tokens"], 333);
}

fn rejected_research_tool_result(runtime: &SessionRuntime) -> serde_json::Value {
    let view = runtime.product_view();
    let tool = view
        .items
        .iter()
        .rev()
        .find_map(|item| match &item.content {
            crate::ProductViewContent::Tool(tool) if tool.operation == RESEARCH_OPERATION => {
                Some(tool)
            }
            _ => None,
        })
        .expect("research tool result was saved");
    let Some(CanonicalToolOutcome::Effect(effect)) = &tool.outcome else {
        panic!("research effect was not settled")
    };
    assert_eq!(effect.outcome, EffectOutcome::Failed);
    serde_json::from_str(effect.result.as_ref().unwrap().content().as_str()).unwrap()
}

#[test]
fn rejected_compaction_research_result_survives_parent_reopen() {
    let fixture = Fixture::new();
    std::fs::write(fixture.0.join("workspace/note.txt"), "task facts\n").unwrap();
    let requests = Arc::new(AtomicU64::new(0));
    let mut runtime = fixture.runtime();
    runtime
        .set_goal("delegate the file investigation", Some(1_000))
        .unwrap();
    runtime.attach_research_registry(rejected_compaction_registry(
        &fixture,
        &runtime,
        Arc::clone(&requests),
    ));
    let mut parent = Script {
        calls: VecDeque::from([(
            RESEARCH_OPERATION,
            json!({"task":"Read note.txt and report its contents."}),
        )]),
        observed: Arc::new(Mutex::new(Vec::new())),
    };
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut runtime,
        &mut parent,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        CliOptions {
            prompt: Some("Delegate the file investigation.".to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(
        exit,
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(&diagnostics)
    );
    let saved = rejected_research_tool_result(&runtime);
    assert!(
        saved["summary"]
            .as_str()
            .unwrap()
            .contains("session.compaction_failed")
    );
    let parent_id = runtime.projection().session_id().clone();
    let goal = runtime.goal().unwrap().unwrap();
    assert_eq!(
        goal.known_tokens, 369,
        "child 339 plus two parent requests of 15"
    );
    assert_eq!(goal.unknown_requests, 0);
    assert_eq!(
        runtime
            .goal_store_handle()
            .pending_count_for(&parent_id)
            .unwrap(),
        0
    );
    drop(runtime);
    let reopened = fixture.runtime();
    let after_reopen = rejected_research_tool_result(&reopened);
    assert_eq!(after_reopen, saved);
    assert_eq!(reopened.goal().unwrap().unwrap().known_tokens, 369);
    assert_eq!(
        reopened
            .goal_store_handle()
            .pending_count_for(&parent_id)
            .unwrap(),
        0
    );
    assert_eq!(requests.load(Ordering::Relaxed), 2);
    assert_rejected_compaction_result_usage(&after_reopen);
}

#[test]
fn rejected_compaction_direct_review_returns_usage_without_recounting_goal() {
    let fixture = Fixture::new();
    std::fs::write(fixture.0.join("workspace/note.txt"), "task facts\n").unwrap();
    let requests = Arc::new(AtomicU64::new(0));
    let mut runtime = fixture.runtime();
    runtime.set_goal("review the file", Some(1_000)).unwrap();
    let registry = rejected_compaction_registry(&fixture, &runtime, Arc::clone(&requests));
    let turn_id = TurnId::new("parent:rejected-compaction-review:turn").unwrap();
    let task = "Read note.txt and report its contents.".to_owned();
    let review = ReviewStartedPayload {
        turn_id: turn_id.clone(),
        workspace_id: codepursuit_protocol::WorkspaceId::new("research-workspace").unwrap(),
        target: "worktree (unstaged + untracked)".to_owned(),
        task: task.clone(),
        scope: "worktree".to_owned(),
        resolved_base: None,
        resolved_head: None,
        branch: None,
        selected_paths: vec!["note.txt".to_owned()],
        child_session_id: registry.direct_child_id(&turn_id, &task),
        provider: "fixture".to_owned(),
        model: "fixture-model".to_owned(),
    };
    let outcome = registry
        .execute_direct(
            &review,
            &[],
            None,
            runtime.workspace_handle().as_ref(),
            ProcessCancellation::default(),
            Arc::new(|_| {}),
            runtime.goal_meter_binding().unwrap(),
        )
        .unwrap()
        .child;
    assert_eq!(
        outcome.outcome,
        EffectOutcome::Failed,
        "{}",
        outcome.summary
    );
    assert!(outcome.summary.contains("session.compaction_failed"));
    assert_eq!(requests.load(Ordering::Relaxed), 2);
    let parent_id = runtime.projection().session_id().clone();
    assert_eq!(runtime.goal().unwrap().unwrap().known_tokens, 339);
    assert_eq!(
        runtime
            .goal_store_handle()
            .pending_count_for(&parent_id)
            .unwrap(),
        0
    );
    let child_database = fixture.0.join("parent.research").join(format!(
        "{}.db",
        review
            .child_session_id
            .as_str()
            .strip_prefix("research-")
            .unwrap()
    ));
    let child =
        SqliteRuntimeJournal::open_read_only(child_database, review.child_session_id).unwrap();
    assert_eq!(
        child
            .records()
            .iter()
            .flat_map(|transaction| transaction.events())
            .filter(|record| {
                matches!(
                    record.event(),
                    codepursuit_core::ReducerEvent::FailedContextCompactionRecorded { .. }
                )
            })
            .count(),
        1
    );
    drop(child);
    drop(runtime);
    let reopened = fixture.runtime();
    assert_eq!(reopened.goal().unwrap().unwrap().known_tokens, 339);
    assert_eq!(
        reopened
            .goal_store_handle()
            .pending_count_for(&parent_id)
            .unwrap(),
        0
    );
    assert_eq!(requests.load(Ordering::Relaxed), 2);
    assert_rejected_compaction_result_usage(&json!({
        "model_requests": outcome.model_requests,
        "tool_calls": outcome.tool_calls,
        "usage": crate::view::provider_usage_views(&outcome.usage),
    }));
}

fn research_tool_result(runtime: &SessionRuntime) -> serde_json::Value {
    let view = runtime.product_view();
    let tool = view
        .items
        .iter()
        .rev()
        .find_map(|item| match &item.content {
            crate::ProductViewContent::Tool(tool) if tool.operation == RESEARCH_OPERATION => {
                Some(tool)
            }
            _ => None,
        })
        .expect("research tool result was saved");
    let Some(CanonicalToolOutcome::Effect(effect)) = &tool.outcome else {
        panic!("research effect was not settled")
    };
    assert_eq!(effect.outcome, EffectOutcome::Applied);
    serde_json::from_str(effect.result.as_ref().unwrap().content().as_str()).unwrap()
}

fn assert_compacting_result_usage(result: &serde_json::Value) {
    assert_eq!(result["model_requests"], 3);
    assert_eq!(result["tool_calls"], 1);
    let usage = result["usage"].as_array().unwrap();
    assert_eq!(
        usage.len(),
        3,
        "result must include the committed compaction"
    );
    for observation in usage {
        assert_eq!(observation["source"], "provider_reported");
        assert_eq!(observation["finality"], "final");
        assert_eq!(observation["input_tokens"], 4);
        assert_eq!(observation["output_tokens"], 2);
        assert_eq!(observation["total_tokens"], 6);
    }
    assert_eq!(
        usage
            .iter()
            .map(|value| value["total_tokens"].as_u64().unwrap())
            .sum::<u64>(),
        18
    );
}

#[test]
fn research_compaction_usage_is_saved_in_parent_result_and_reopens() {
    let fixture = Fixture::new();
    std::fs::write(fixture.0.join("workspace/note.txt"), "task facts\n").unwrap();
    let requests = Arc::new(AtomicU64::new(0));
    let compactions = Arc::new(AtomicU64::new(0));
    let mut runtime = fixture.runtime();
    runtime.attach_research_registry(compacting_registry(
        &fixture,
        &runtime,
        Arc::clone(&requests),
        Arc::clone(&compactions),
    ));
    let mut parent = Script {
        calls: VecDeque::from([(
            RESEARCH_OPERATION,
            json!({"task":"Read note.txt and report its contents."}),
        )]),
        observed: Arc::new(Mutex::new(Vec::new())),
    };
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut runtime,
        &mut parent,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        CliOptions {
            prompt: Some("Delegate the file investigation.".to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(
        exit,
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(&diagnostics)
    );
    let saved = research_tool_result(&runtime);
    drop(runtime);
    let reopened = fixture.runtime();
    let after_reopen = research_tool_result(&reopened);
    assert_eq!(after_reopen, saved);
    assert_eq!(requests.load(Ordering::Relaxed), 3);
    assert_eq!(compactions.load(Ordering::Relaxed), 1);
    assert_compacting_result_usage(&after_reopen);
}

#[test]
fn research_child_reads_deleted_git_diff_middle_and_parent_reopens() {
    let fixture = Fixture::new();
    assert!(!is_research_read(crate::PROCESS_OUTPUT_READ_OPERATION));
    let workspace = fixture.0.join("workspace");
    let marker = "research_deleted_marker_9c71";
    let deleted = format!("{}{marker}{}\n", "a".repeat(70_000), "b".repeat(70_000));
    std::fs::write(workspace.join("long.txt"), deleted).unwrap();
    for arguments in [
        &["init", "-q"][..],
        &["config", "core.autocrlf", "false"][..],
        &["add", "--", "long.txt"][..],
    ] {
        let output = std::process::Command::new("/usr/bin/git")
            .args(arguments)
            .current_dir(&workspace)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git setup failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    std::fs::write(workspace.join("long.txt"), "replacement\n").unwrap();
    assert!(
        !std::fs::read_to_string(workspace.join("long.txt"))
            .unwrap()
            .contains(marker)
    );

    let git_output = std::process::Command::new("/usr/bin/git")
        .args([
            "--no-pager",
            "--no-optional-locks",
            "--literal-pathspecs",
            "-c",
            "core.fsmonitor=false",
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--",
            "long.txt",
        ])
        .current_dir(&workspace)
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(git_output.status.success());
    let full_diff = String::from_utf8(git_output.stdout).unwrap();
    assert_eq!(full_diff.matches(marker).count(), 1);
    let marker_offset = full_diff.find(marker).unwrap();
    let page_offset = marker_offset - 64;
    assert!((69_000..=71_000).contains(&page_offset));

    let child_requests = Arc::new(Mutex::new(Vec::new()));
    let registry_requests = Arc::clone(&child_requests);
    let mut runtime = fixture.runtime();
    let registry = Arc::new(ResearchRegistry::new(
        runtime.workspace_handle(),
        fixture.0.join("parent.research"),
        runtime.projection().session_id().clone(),
        fixture.descriptor(),
        WorkspaceInstructionPolicy::Disabled,
        move |_, _, _, _| {
            Ok(Box::new(Script {
                calls: VecDeque::from([
                    (
                        GIT_DIFF_OPERATION,
                        json!({"schema_version":1,"staged":false,"path":"long.txt"}),
                    ),
                    (
                        GIT_DIFF_OPERATION,
                        json!({
                            "schema_version":1,
                            "staged":false,
                            "path":"long.txt",
                            "byte_offset":page_offset,
                            "byte_count":256
                        }),
                    ),
                ]),
                observed: Arc::clone(&registry_requests),
            }))
        },
    ));
    runtime.attach_research_registry(registry);
    let parent_requests = Arc::new(Mutex::new(Vec::new()));
    let mut parent = Script {
        calls: VecDeque::from([(
            RESEARCH_OPERATION,
            json!({"task":"Inspect the removed content in the Git diff for long.txt."}),
        )]),
        observed: Arc::clone(&parent_requests),
    };
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut runtime,
        &mut parent,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        CliOptions {
            prompt: Some("Investigate the removed content through research.".to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(
        exit,
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(&diagnostics)
    );

    let saved = research_tool_result(&runtime);
    assert_eq!(saved["model_requests"], 3);
    assert_eq!(saved["tool_calls"], 2);
    assert!(saved["summary"].as_str().unwrap().contains(marker));
    {
        let requests = child_requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let first = git_diff_result_from_context(&requests[1]).unwrap();
        let (first_header, first_streams) = first.split_once("\n\nstdout:\n").unwrap();
        let (first_stdout, _) = first_streams.rsplit_once("\n\nstderr:\n").unwrap();
        assert!(!first_stdout.is_empty());
        assert!(!first_stdout.contains(marker));
        assert!(full_diff.starts_with(first_stdout));
        assert!(first_header.lines().any(|line| line == "byte_offset: 0"));
        let first_version = first_header
            .lines()
            .find_map(|line| line.strip_prefix("diff_version: "))
            .unwrap();

        let continuation = git_diff_result_from_context(&requests[2]).unwrap();
        let (header, streams) = continuation.split_once("\n\nstdout:\n").unwrap();
        let (stdout, _) = streams.rsplit_once("\n\nstderr:\n").unwrap();
        assert!(stdout.contains(marker));
        assert_eq!(stdout, &full_diff[page_offset..page_offset + 256]);
        assert!(
            header
                .lines()
                .any(|line| line == format!("byte_offset: {page_offset}"))
        );
        assert!(
            header
                .lines()
                .any(|line| line == format!("diff_version: {first_version}"))
        );

        let context = match &requests[2] {
            ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
                context
            }
            ProviderRequest::NativeContinuation { .. } => {
                panic!("this fixture expects a compiled context request")
            }
        };
        let calls: Vec<_> = context
            .fragments()
            .iter()
            .filter_map(|fragment| match fragment.content() {
                ContextFragmentContent::ToolCall {
                    operation,
                    arguments,
                    ..
                } => Some((operation.as_str(), arguments.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, GIT_DIFF_OPERATION);
        assert_eq!(calls[1].0, GIT_DIFF_OPERATION);
        let arguments: serde_json::Value = serde_json::from_str(calls[1].1).unwrap();
        assert_eq!(arguments["byte_offset"], page_offset);
        assert_eq!(arguments["diff_version"], first_version);
    }

    let child_id = saved["session_id"].as_str().unwrap();
    let child_db = fixture.0.join("parent.research").join(format!(
        "{}.db",
        child_id.strip_prefix("research-").unwrap()
    ));
    let child_journal =
        SqliteRuntimeJournal::open_read_only(&child_db, SessionId::new(child_id).unwrap()).unwrap();
    assert_eq!(
        child_journal
            .projection()
            .current_turn()
            .and_then(|turn| turn.terminal()),
        Some(codepursuit_core::TurnTerminalState::Committed)
    );
    drop(child_journal);
    let parent_calls_before_reopen = parent_requests.lock().unwrap().len();
    let child_calls_before_reopen = child_requests.lock().unwrap().len();
    assert_eq!(parent_calls_before_reopen, 2);
    assert_eq!(child_calls_before_reopen, 3);
    drop(runtime);
    let reopened = fixture.runtime();
    assert_eq!(research_tool_result(&reopened), saved);
    assert_eq!(
        parent_requests.lock().unwrap().len(),
        parent_calls_before_reopen
    );
    assert_eq!(
        child_requests.lock().unwrap().len(),
        child_calls_before_reopen
    );
}

#[test]
fn parent_delegates_resumes_and_reopens_with_independent_read_only_child_evidence() {
    let fixture = Fixture::new();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let mut children = Vec::new();
    for _ in 0..2 {
        let mut runtime = fixture.runtime();
        runtime.attach_research_registry(fixture.registry(&runtime, observed.clone()));
        let mut parent = Script {
            calls: VecDeque::from([
                (
                    RESEARCH_OPERATION,
                    json!({"task":"Inspect both files and report the relationship."}),
                ),
                (
                    WORKSPACE_READ_OPERATION,
                    json!({"schema_version":1,"path":"one.txt"}),
                ),
            ]),
            observed: Arc::new(Mutex::new(Vec::new())),
        };
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let exit = serve_cli(
            &mut runtime,
            &mut parent,
            Cursor::new(Vec::<u8>::new()),
            &mut output,
            &mut diagnostics,
            CliOptions {
                prompt: Some(
                    "PARENT_CONTEXT_ONLY: investigate through a subtask, then continue".to_owned(),
                ),
                attachments: Vec::new(),
                interactive: false,
                input_echoes_to_diagnostics: false,
                json: false,
                interactive_approval: true,

                local_config_display: None,
            },
        )
        .unwrap();
        assert_eq!(
            exit,
            RunExit::Success,
            "{}",
            String::from_utf8_lossy(&diagnostics)
        );
        let view = runtime.product_view();
        let tool = view
            .items
            .iter()
            .rev()
            .find_map(|item| match &item.content {
                crate::ProductViewContent::Tool(tool) if tool.operation == RESEARCH_OPERATION => {
                    Some(tool)
                }
                _ => None,
            })
            .unwrap();
        let Some(CanonicalToolOutcome::Effect(effect)) = &tool.outcome else {
            panic!("research effect was not settled")
        };
        assert_eq!(effect.outcome, EffectOutcome::Applied);
        let result: serde_json::Value =
            serde_json::from_str(effect.result.as_ref().unwrap().content().as_str()).unwrap();
        assert_eq!(result["model_requests"], 6);
        assert_eq!(result["tool_calls"], 5);
        assert_eq!(result["usage"].as_array().unwrap().len(), 6);
        assert_eq!(result["usage"][0]["input_tokens"], 12);
        let id = result["session_id"].as_str().unwrap();
        children.push(id.to_owned());
        let db = fixture
            .0
            .join("parent.research")
            .join(format!("{}.db", id.strip_prefix("research-").unwrap()));
        let journal =
            SqliteRuntimeJournal::open_read_only(&db, SessionId::new(id).unwrap()).unwrap();
        let child_view = crate::ProductView::from_journal(&journal);
        let child_json = serde_json::to_string(&child_view).unwrap();
        assert!(
            child_json.contains("first file") && child_json.contains("second file"),
            "{child_json}"
        );
        assert!(child_json.contains("denied"), "{child_json}");
        assert!(!child_json.contains("PARENT_CONTEXT_ONLY"));
        assert_eq!(
            std::fs::read_to_string(fixture.0.join("workspace/one.txt")).unwrap(),
            "first file"
        );
        let request_context = format!("{:?}", parent.observed.lock().unwrap());
        assert!(request_context.contains("Investigated both files"));
        assert!(
            !request_context.contains("AuthorizationDenied"),
            "child tool transcript must not be copied into the parent"
        );
    }
    assert_ne!(
        children[0], children[1],
        "repeated tool IDs in resumed Turns need separate child Sessions"
    );
    let observed = format!("{:?}", observed.lock().unwrap());
    assert!(!observed.contains("PARENT_CONTEXT_ONLY"));
}

#[test]
fn research_receives_the_current_turns_captured_skill_snapshot() {
    const PROMPT: &str =
        "/skill billing-audit 委派research检查settlement.rs，按选中Skill检查项报告";
    const TASK: &str = "请使用 billing-audit Skill 检查 settlement.rs 并报告检查结果。";
    const SKILL_PATH: &str = ".agents/skills/billing-audit/SKILL.md";
    const CAPTURED_SKILL: &str = "---\nname: billing-audit\ndescription: Audit settlement records.\n---\nCAPTURED-BILLING-CHECK: Compare settlement totals with the captured ledger entries.\n";
    const CHANGED_SKILL: &str = "---\nname: billing-audit\ndescription: Audit settlement records.\n---\nCHANGED-BILLING-CHECK: Examine a different, later source version.\n";
    const PRIOR_PROMPT: &str = "/skill old-audit 检查之前的任务";
    const PRIOR_SKILL: &str = "---\nname: old-audit\ndescription: Inspect an earlier task.\n---\nPRIOR-TURN-ONLY: Inspect the previous ledger.\n";
    const OTHER_SKILL: &str = "---\nname: tax-audit\ndescription: Inspect tax records.\n---\nUNSELECTED-SKILL-ONLY: Inspect tax records.\n";
    const ROOT_RULE: &str = "PRIMARY-ROOT-RULE: Cite the inspected file.";

    struct ReplaceAfterAdmission {
        inner: Script,
        skill_path: Option<PathBuf>,
        replacement: &'static str,
    }

    impl ProviderPort for ReplaceAfterAdmission {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            if let Some(path) = self.skill_path.take() {
                std::fs::write(path, self.replacement).unwrap();
            }
            self.inner.send(request)
        }

        fn cancel(
            &mut self,
            attempt: &ModelAttemptId,
        ) -> Result<codepursuit_core::ProviderCancellationOutcome, RuntimePortError> {
            self.inner.cancel(attempt)
        }
    }

    impl CancellableProviderPort for ReplaceAfterAdmission {
        type Cancellation = ProcessCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            self.inner.prepare_dispatch()
        }

        fn set_tool_directory(
            &mut self,
            tools: Vec<codepursuit_providers::ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            self.inner.set_tool_directory(tools)
        }
    }

    let fixture = Fixture::new();
    let workspace_path = fixture.0.join("workspace");
    for (path, contents) in [
        (SKILL_PATH, CAPTURED_SKILL),
        (".agents/skills/old-audit/SKILL.md", PRIOR_SKILL),
        (".agents/skills/tax-audit/SKILL.md", OTHER_SKILL),
    ] {
        let path = workspace_path.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }
    std::fs::write(workspace_path.join("AGENTS.md"), ROOT_RULE).unwrap();
    std::fs::write(
        workspace_path.join("settlement.rs"),
        "fn settlement_total() -> i64 { 42 }\n",
    )
    .unwrap();
    let workspace = Arc::new(
        ManagedWorkspace::open(
            workspace_path.clone(),
            WorkspaceId::new("research-workspace").unwrap(),
        )
        .unwrap(),
    );
    let mut runtime = SessionRuntime::create_in_workspace(
        &fixture.0.join("parent.db"),
        workspace,
        SessionId::new("parent").unwrap(),
        &fixture.descriptor(),
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Agents,
    )
    .unwrap();

    let mut previous = Script {
        calls: VecDeque::new(),
        observed: Arc::new(Mutex::new(Vec::new())),
    };
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut runtime,
        &mut previous,
        Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &mut diagnostics,
        CliOptions {
            prompt: Some(PRIOR_PROMPT.to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(
        exit,
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(&diagnostics)
    );

    let child_requests = Arc::new(Mutex::new(Vec::new()));
    runtime.attach_research_registry(scoped_research_registry(
        &fixture,
        &runtime,
        None,
        Arc::new(Vec::new()),
        Arc::clone(&child_requests),
        Arc::new(Mutex::new(Vec::new())),
        VecDeque::from([(
            WORKSPACE_READ_OPERATION,
            json!({"schema_version":1,"path":"settlement.rs"}),
        )]),
    ));
    let parent_requests = Arc::new(Mutex::new(Vec::new()));
    let mut parent = ReplaceAfterAdmission {
        inner: Script {
            calls: VecDeque::from([(RESEARCH_OPERATION, json!({"task":TASK}))]),
            observed: Arc::clone(&parent_requests),
        },
        skill_path: Some(workspace_path.join(SKILL_PATH)),
        replacement: CHANGED_SKILL,
    };
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut runtime,
        &mut parent,
        Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &mut diagnostics,
        CliOptions {
            prompt: Some(PROMPT.to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(
        exit,
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(&diagnostics)
    );
    assert_eq!(
        std::fs::read_to_string(workspace_path.join(SKILL_PATH)).unwrap(),
        CHANGED_SKILL
    );

    let (captured_source, captured_text) = {
        let requests = parent_requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(research_project_instructions(&requests[0]).contains(ROOT_RULE));
        let ProviderRequest::Start { context, .. } = &requests[0] else {
            panic!("the first parent request must start the selected Skill Turn");
        };
        let input = |prompt: &str| {
            context
                .fragments()
                .iter()
                .find_map(|fragment| match fragment.content() {
                    ContextFragmentContent::UserInput { text, attachments } if text == prompt => {
                        Some(attachments)
                    }
                    _ => None,
                })
        };
        let prior = input(PRIOR_PROMPT).expect("the parent request contains the earlier Turn");
        assert_eq!(prior.len(), 1);
        assert_eq!(prior[0].bytes(), PRIOR_SKILL.as_bytes());
        let selected = input(PROMPT).expect("the selected Skill Turn was accepted");
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].display_name(), SKILL_PATH);
        assert_eq!(selected[0].bytes(), CAPTURED_SKILL.as_bytes());
        (
            selected[0].display_name().to_owned(),
            std::str::from_utf8(selected[0].bytes()).unwrap().to_owned(),
        )
    };

    let result = research_tool_result(&runtime);
    assert_eq!(result["model_requests"], 2);
    assert_eq!(result["tool_calls"], 1);
    let requests = child_requests.lock().unwrap();
    assert_eq!(requests.len(), 2, "research must reach the child Provider");
    assert!(research_project_instructions(&requests[0]).contains(ROOT_RULE));
    assert!(
        research_outputs(&requests[1])
            .join("\n")
            .contains("settlement_total")
    );
    let ProviderRequest::Start { context, .. } = &requests[0] else {
        panic!("the first child request must start the research Turn");
    };
    let mut visible = Vec::new();
    for fragment in context.fragments() {
        match fragment.content() {
            ContextFragmentContent::Text(text)
            | ContextFragmentContent::AssistantMessage { text, .. } => visible.push(text.clone()),
            ContextFragmentContent::UserInput { text, attachments } => {
                let mut input = text.clone();
                for attachment in attachments {
                    input.push('\n');
                    input.push_str(attachment.display_name());
                    if attachment.media_type() == "text/plain" {
                        input.push('\n');
                        input.push_str(std::str::from_utf8(attachment.bytes()).unwrap());
                    }
                }
                visible.push(input);
            }
            ContextFragmentContent::ToolCall {
                operation,
                arguments,
                ..
            } => {
                visible.push(format!("{operation}\n{arguments}"));
            }
            ContextFragmentContent::ToolOutcome {
                outcome,
                attachments,
                ..
            } => {
                let mut output = format!("{outcome:?}");
                if let CanonicalToolOutcome::Effect(effect) = outcome
                    && let Some(result) = &effect.result
                {
                    output.push_str(result.content().as_str());
                }
                for attachment in attachments {
                    output.push('\n');
                    output.push_str(attachment.display_name());
                    if attachment.media_type() == "text/plain" {
                        output.push('\n');
                        output.push_str(std::str::from_utf8(attachment.bytes()).unwrap());
                    }
                }
                visible.push(output);
            }
        }
    }
    let all_visible = visible.join("\n");
    assert!(all_visible.contains(TASK));
    for marker in [
        "CHANGED-BILLING-CHECK",
        "PRIOR-TURN-ONLY",
        "UNSELECTED-SKILL-ONLY",
    ] {
        assert!(
            !all_visible.contains(marker),
            "unexpected {marker} in child input"
        );
    }
    assert!(
        visible
            .iter()
            .any(|part| part.contains(captured_source.as_str())
                && part.contains(captured_text.as_str())),
        "research child first Provider input must include the parent Turn's captured Skill body and source {captured_source}; observed: {visible:#?}"
    );
}

fn skill_transfer_runtime(fixture: &Fixture, personal_root: Option<&Path>) -> SessionRuntime {
    let workspace = Arc::new(
        ManagedWorkspace::open(
            fixture.0.join("workspace"),
            WorkspaceId::new("research-workspace").unwrap(),
        )
        .unwrap(),
    );
    let mut runtime = SessionRuntime::create_in_workspace(
        &fixture.0.join("parent.db"),
        workspace,
        SessionId::new("parent").unwrap(),
        &fixture.descriptor(),
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Agents,
    )
    .unwrap();
    if let Some(root) = personal_root {
        let personal = Arc::new(
            ManagedWorkspace::open(root, WorkspaceId::new("personal-skills").unwrap()).unwrap(),
        );
        runtime
            .attach_personal_sources(Some(root.to_path_buf()), Some(personal), None)
            .unwrap();
    }
    runtime
}

fn skill_transfer_turn(
    runtime: &mut SessionRuntime,
    prompt: &str,
    research_arguments: Option<serde_json::Value>,
) -> Vec<ProviderRequest> {
    let observed = Arc::new(Mutex::new(Vec::new()));
    let mut parent = Script {
        calls: research_arguments
            .into_iter()
            .map(|arguments| (RESEARCH_OPERATION, arguments))
            .collect(),
        observed: Arc::clone(&observed),
    };
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        runtime,
        &mut parent,
        Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &mut diagnostics,
        CliOptions {
            prompt: Some(prompt.to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(
        exit,
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(&diagnostics)
    );
    std::mem::take(&mut *observed.lock().unwrap())
}

type ObservedInputAttachment = (String, Vec<u8>);
type ObservedUserInput = (String, Vec<ObservedInputAttachment>);

fn research_request_user_inputs(request: &ProviderRequest) -> Vec<ObservedUserInput> {
    let context = match request {
        ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
            context
        }
        ProviderRequest::NativeContinuation { .. } => {
            panic!("this fixture expects a compiled context request")
        }
    };
    context
        .fragments()
        .iter()
        .filter_map(|fragment| {
            if fragment.kind() != codepursuit_core::ContextFragmentKind::UserInput {
                return None;
            }
            match fragment.content() {
                // The compiler keeps attachment-free user input as Text and
                // resolves captured attachments into the UserInput variant.
                ContextFragmentContent::Text(text) => Some((text.clone(), Vec::new())),
                ContextFragmentContent::UserInput { text, attachments } => Some((
                    text.clone(),
                    attachments
                        .iter()
                        .map(|attachment| {
                            (
                                attachment.display_name().to_owned(),
                                attachment.bytes().to_vec(),
                            )
                        })
                        .collect(),
                )),
                other => panic!("unexpected user input fragment: {other:?}"),
            }
        })
        .collect()
}

fn skill_transfer_child_journal(fixture: &Fixture, id: &str) -> SqliteRuntimeJournal {
    let session_id = SessionId::new(id).unwrap();
    let db = fixture.0.join("parent.research").join(format!(
        "{}.db",
        research_child_identity_from_id(&session_id)
    ));
    SqliteRuntimeJournal::open_read_only(db, session_id).unwrap()
}

enum SkillTransferMutation {
    RemoveParentBlob(PathBuf),
    BlockChildBlob(PathBuf),
    ReplaceSource(PathBuf, String),
}

struct SkillTransferParent {
    inner: Script,
    mutation: Option<SkillTransferMutation>,
}

impl ProviderPort for SkillTransferParent {
    fn send(&mut self, request: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        if let Some(mutation) = self.mutation.take() {
            match mutation {
                SkillTransferMutation::RemoveParentBlob(path) => {
                    std::fs::remove_file(path).unwrap()
                }
                SkillTransferMutation::BlockChildBlob(path) => std::fs::create_dir(path).unwrap(),
                SkillTransferMutation::ReplaceSource(path, body) => {
                    std::fs::write(path, body).unwrap()
                }
            }
        }
        if self
            .inner
            .calls
            .front()
            .is_some_and(|(operation, _)| *operation == RESEARCH_WAIT_OPERATION)
        {
            let task_id = research_outputs(&request)
                .iter()
                .rev()
                .filter_map(|output| serde_json::from_str::<serde_json::Value>(output).ok())
                .find_map(|value| value["task_id"].as_str().map(str::to_owned))
                .expect("background admission returns its task ID");
            self.inner.calls.front_mut().unwrap().1 =
                json!({"task_id":task_id, "timeout_ms":10000});
        }
        self.inner.send(request)
    }

    fn cancel(
        &mut self,
        attempt: &ModelAttemptId,
    ) -> Result<codepursuit_core::ProviderCancellationOutcome, RuntimePortError> {
        self.inner.cancel(attempt)
    }
}

impl CancellableProviderPort for SkillTransferParent {
    type Cancellation = ProcessCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        self.inner.prepare_dispatch()
    }

    fn set_tool_directory(
        &mut self,
        tools: Vec<codepursuit_providers::ProviderToolDefinition>,
    ) -> Result<(), RuntimePortError> {
        self.inner.set_tool_directory(tools)
    }
}

#[test]
fn research_skill_transfer_cas_failures_preserve_the_reason_without_child_dispatch() {
    const BODY: &str = "---\nname: audit\ndescription: Audit.\n---\nCAPTURED-AUDIT\n";
    for (fail_parent_read, background) in [(true, false), (false, false), (false, true)] {
        let fixture = Fixture::new();
        let skill = fixture.0.join("workspace/.agents/skills/audit/SKILL.md");
        std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
        std::fs::write(&skill, BODY).unwrap();
        let mut runtime = skill_transfer_runtime(&fixture, None);
        let observed = Arc::new(Mutex::new(Vec::new()));
        let factories = Arc::new(Mutex::new(Vec::new()));
        let registry = scoped_research_registry(
            &fixture,
            &runtime,
            None,
            Arc::new(Vec::new()),
            Arc::clone(&observed),
            Arc::clone(&factories),
            VecDeque::new(),
        );
        let digest = format!("{:x}", Sha256::digest(BODY.as_bytes()));
        let previous_child = if fail_parent_read {
            None
        } else {
            let initial = registry
                .intent(
                    ToolCallId::new("cas-initial").unwrap(),
                    "Create an empty research history",
                    false,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
            let result = execute_scoped(&registry, &initial, "cas-initial-attempt");
            assert_eq!(result.outcome(), EffectOutcome::Applied);
            let value: serde_json::Value =
                serde_json::from_str(result.result().content().as_str()).unwrap();
            let id = value["session_id"].as_str().unwrap().to_owned();
            observed.lock().unwrap().clear();
            factories.lock().unwrap().clear();
            Some(id)
        };
        let mutation = if let Some(id) = &previous_child {
            let child = SessionId::new(id.as_str()).unwrap();
            let object = fixture.0.join("parent.research").join(format!(
                "{}.db.cas/objects/{digest}",
                research_child_identity_from_id(&child)
            ));
            // The unreferenced address is occupied only after the parent has captured
            // its Skill, so the real child CAS must reject the subsequent publish.
            SkillTransferMutation::BlockChildBlob(object)
        } else {
            SkillTransferMutation::RemoveParentBlob(
                fixture.0.join("parent.db.cas/objects").join(&digest),
            )
        };
        runtime.attach_research_registry(Arc::clone(&registry));
        let mut arguments = json!({"task":"Transfer the captured audit"});
        if let Some(id) = &previous_child {
            arguments["child_session_id"] = json!(id);
        }
        if background {
            arguments["background"] = json!(true);
        }
        let mut calls = VecDeque::from([(RESEARCH_OPERATION, arguments)]);
        if background {
            calls.push_back((RESEARCH_WAIT_OPERATION, json!({})));
        }
        let parent_requests = Arc::new(Mutex::new(Vec::new()));
        let mut parent = SkillTransferParent {
            inner: Script {
                calls,
                observed: Arc::clone(&parent_requests),
            },
            mutation: Some(mutation),
        };
        let mut diagnostics = Vec::new();
        let exit = serve_cli(
            &mut runtime,
            &mut parent,
            Cursor::new(Vec::<u8>::new()),
            &mut Vec::new(),
            &mut diagnostics,
            CliOptions {
                prompt: Some("/skill audit transfer this snapshot".to_owned()),
                attachments: Vec::new(),
                interactive: false,
                input_echoes_to_diagnostics: false,
                json: false,
                interactive_approval: true,
                local_config_display: None,
            },
        );
        if !fail_parent_read {
            assert_eq!(
                exit.unwrap(),
                RunExit::Success,
                "{}",
                String::from_utf8_lossy(&diagnostics)
            );
        }
        let requests = parent_requests.lock().unwrap();
        assert_eq!(
            research_request_user_inputs(&requests[0])[0].1[0].1,
            BODY.as_bytes()
        );
        drop(requests);
        assert!(
            observed.lock().unwrap().is_empty(),
            "failed transfer dispatched a child Provider"
        );
        assert!(
            factories.lock().unwrap().is_empty(),
            "failed transfer created a child Provider"
        );

        let parent_journal = SqliteRuntimeJournal::open_read_only(
            fixture.0.join("parent.db"),
            SessionId::new("parent").unwrap(),
        )
        .unwrap();
        let view = crate::ProductView::from_journal(&parent_journal);
        let effect = view
            .items
            .iter()
            .find_map(|item| match &item.content {
                crate::ProductViewContent::Tool(tool) if tool.operation == RESEARCH_OPERATION => {
                    match &tool.outcome {
                        Some(CanonicalToolOutcome::Effect(effect)) => Some(effect),
                        _ => None,
                    }
                }
                _ => None,
            })
            .expect("the parent must durably settle the research effect");
        let expected_reason = if fail_parent_read {
            "could not read captured Skill from parent CAS"
        } else {
            "could not publish captured Skill to child CAS"
        };
        if background {
            assert_eq!(effect.outcome, EffectOutcome::Applied);
            let tasks = runtime.background_research_tasks().unwrap();
            assert_eq!(tasks.len(), 1);
            assert_eq!(
                tasks[0].state,
                codepursuit_storage::BackgroundResearchTaskState::Failed
            );
            let terminal: serde_json::Value =
                serde_json::from_str(tasks[0].terminal_json.as_ref().unwrap()).unwrap();
            assert_eq!(terminal["model_requests"], 0);
            let detail = terminal["summary"].as_str().unwrap();
            assert!(
                detail.contains(expected_reason) && detail.contains("existing CAS object"),
                "{detail}"
            );
        } else {
            assert_eq!(effect.outcome, EffectOutcome::Failed);
            let detail = effect.result.as_ref().unwrap().content().as_str();
            assert!(detail.contains(expected_reason), "{detail}");
            if fail_parent_read {
                assert!(detail.contains("CAS syscall failed"), "{detail}");
            } else {
                assert!(
                    detail.contains("existing CAS object") && detail.contains(&digest),
                    "{detail}"
                );
            }
        }
        if let Some(id) = previous_child {
            let journal = skill_transfer_child_journal(&fixture, &id);
            assert_eq!(
                journal
                    .ledger()
                    .iter()
                    .filter(|entry| matches!(
                        entry,
                        codepursuit_core::SemanticLedgerEntry::UserInputAccepted { .. }
                    ))
                    .count(),
                1,
                "a failed transfer must not accept another child Turn"
            );
        }
    }
}

#[derive(Debug)]
struct SkillTransferByteBudget;

impl codepursuit_core::ContextBudgetConsumer for SkillTransferByteBudget {
    fn assess(
        &self,
        context: &codepursuit_core::CompiledContext,
    ) -> Result<codepursuit_core::ContextBudgetAssessment, codepursuit_core::ContextBudgetError>
    {
        let bytes: usize = context
            .fragments()
            .iter()
            .map(|fragment| match fragment.content() {
                ContextFragmentContent::Text(text) => text.len(),
                ContextFragmentContent::UserInput { text, attachments } => {
                    text.len()
                        + attachments
                            .iter()
                            .map(|attachment| attachment.bytes().len())
                            .sum::<usize>()
                }
                _ => 0,
            })
            .sum();
        Ok(codepursuit_core::ContextBudgetAssessment::new(
            bytes as u64,
            Some(8_192),
            None,
            ContextReserveSource::Unknown,
            None,
            0,
            false,
        ))
    }
}

struct SkillTransferBudgetProvider(Script);

impl ProviderPort for SkillTransferBudgetProvider {
    fn send(&mut self, request: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        self.0.send(request)
    }

    fn cancel(
        &mut self,
        attempt: &ModelAttemptId,
    ) -> Result<codepursuit_core::ProviderCancellationOutcome, RuntimePortError> {
        self.0.cancel(attempt)
    }
}

impl CancellableProviderPort for SkillTransferBudgetProvider {
    type Cancellation = ProcessCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        self.0.prepare_dispatch()
    }

    fn context_budget_consumer(
        &self,
        _limits: Option<ModelContextLimits>,
    ) -> Result<Option<Arc<dyn codepursuit_core::ContextBudgetConsumer>>, RuntimePortError> {
        Ok(Some(Arc::new(SkillTransferByteBudget)))
    }
}

#[test]
fn background_research_skill_task_keeps_the_captured_snapshot_after_source_changes() {
    const ORIGINAL: &str =
        "---\nname: audit\ndescription: Audit.\n---\nORIGINAL-BACKGROUND-AUDIT\n";
    const CHANGED: &str = "---\nname: audit\ndescription: Audit.\n---\nCHANGED-BACKGROUND-AUDIT\n";
    const TASK: &str = "/skill audit inspect one.txt in the background";
    let fixture = Fixture::new();
    let skill = fixture.0.join("workspace/.agents/skills/audit/SKILL.md");
    std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
    std::fs::write(&skill, ORIGINAL).unwrap();
    let mut runtime = skill_transfer_runtime(&fixture, None);
    let observed = Arc::new(Mutex::new(Vec::new()));
    let child_observed = Arc::clone(&observed);
    let parent_database = fixture.0.join("parent.db");
    let admission_checks = Arc::new(AtomicU64::new(0));
    let checked = Arc::clone(&admission_checks);
    let registry = Arc::new(ResearchRegistry::new(
        runtime.workspace_handle(),
        fixture.0.join("parent.research"),
        runtime.projection().session_id().clone(),
        fixture.descriptor(),
        WorkspaceInstructionPolicy::Agents,
        move |_, _, _, _| {
            let journal = SqliteRuntimeJournal::open_read_only(
                &parent_database,
                SessionId::new("parent").unwrap(),
            )
            .unwrap();
            let tasks = journal.list_background_research_tasks().unwrap();
            assert_eq!(tasks.len(), 1);
            assert_eq!(
                tasks[0].state,
                codepursuit_storage::BackgroundResearchTaskState::Running
            );
            assert_eq!(tasks[0].objective, TASK);
            assert!(!tasks[0].intent_digest.is_empty());
            checked.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Script {
                calls: VecDeque::new(),
                observed: Arc::clone(&child_observed),
            }))
        },
    ));
    runtime.attach_research_registry(registry);
    let mut parent = SkillTransferParent {
        inner: Script {
            calls: VecDeque::from([
                (RESEARCH_OPERATION, json!({"task":TASK, "background":true})),
                (RESEARCH_WAIT_OPERATION, json!({})),
            ]),
            observed: Arc::new(Mutex::new(Vec::new())),
        },
        mutation: Some(SkillTransferMutation::ReplaceSource(
            skill.clone(),
            CHANGED.to_owned(),
        )),
    };
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut runtime,
        &mut parent,
        Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &mut diagnostics,
        CliOptions {
            prompt: Some("/skill audit delegate the background task".to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(
        exit,
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(&diagnostics)
    );
    assert_eq!(std::fs::read_to_string(&skill).unwrap(), CHANGED);
    assert_eq!(admission_checks.load(Ordering::SeqCst), 1);
    let requests = observed.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        research_request_user_inputs(&requests[0]),
        vec![(
            TASK.to_owned(),
            vec![(
                ".agents/skills/audit/SKILL.md".to_owned(),
                ORIGINAL.as_bytes().to_vec()
            )]
        )]
    );
    let tasks = runtime.background_research_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(
        tasks[0].state,
        codepursuit_storage::BackgroundResearchTaskState::Completed
    );
    let journal = skill_transfer_child_journal(&fixture, &tasks[0].child_session_id);
    let attachments = journal
        .ledger()
        .iter()
        .find_map(|entry| match entry {
            codepursuit_core::SemanticLedgerEntry::UserInputAccepted {
                input, attachments, ..
            } if input == TASK => Some(attachments),
            _ => None,
        })
        .expect("the background child must durably accept the original snapshot");
    assert_eq!(attachments.len(), 1);
    assert_eq!(
        attachments[0].path().as_str(),
        ".agents/skills/audit/SKILL.md"
    );
    assert_eq!(
        attachments[0].blob().digest().to_lower_hex(),
        format!("{:x}", Sha256::digest(ORIGINAL.as_bytes()))
    );
}

#[test]
fn research_skill_budget_failure_does_not_accept_an_empty_history_child_turn() {
    const TASK: &str = "Inspect one.txt with the supplied task.";
    for select_skill in [false, true] {
        let fixture = Fixture::new();
        let skill = fixture.0.join("workspace/.agents/skills/audit/SKILL.md");
        std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
        let body = format!(
            "---\nname: audit\ndescription: Audit.\n---\n{}\n",
            "x".repeat(16_384)
        );
        std::fs::write(skill, body).unwrap();
        let mut runtime = skill_transfer_runtime(&fixture, None);
        let observed = Arc::new(Mutex::new(Vec::new()));
        let child_observed = Arc::clone(&observed);
        let registry = Arc::new(ResearchRegistry::new(
            runtime.workspace_handle(),
            fixture.0.join("parent.research"),
            runtime.projection().session_id().clone(),
            fixture.descriptor(),
            WorkspaceInstructionPolicy::Agents,
            move |_, _, _, _| {
                Ok(Box::new(SkillTransferBudgetProvider(Script {
                    calls: VecDeque::new(),
                    observed: Arc::clone(&child_observed),
                })))
            },
        ));
        runtime.attach_research_registry(registry);
        skill_transfer_turn(
            &mut runtime,
            if select_skill {
                "/skill audit delegate the task"
            } else {
                "Delegate the task."
            },
            Some(json!({"task":TASK})),
        );
        if select_skill {
            let result = rejected_research_tool_result(&runtime);
            assert_eq!(result["model_requests"], 0);
            let summary = result["summary"].as_str().unwrap();
            assert!(summary.contains("compaction is unavailable"), "{summary}");
            assert!(observed.lock().unwrap().is_empty());
            let journal =
                skill_transfer_child_journal(&fixture, result["session_id"].as_str().unwrap());
            assert!(journal.projection().current_turn().is_none());
            assert!(!journal.ledger().iter().any(|entry| matches!(
                entry,
                codepursuit_core::SemanticLedgerEntry::UserInputAccepted { .. }
            )));
        } else {
            let result = research_tool_result(&runtime);
            assert_eq!(result["model_requests"], 1);
            let requests = observed.lock().unwrap();
            assert_eq!(
                research_request_user_inputs(&requests[0]),
                vec![(TASK.to_owned(), Vec::new())]
            );
        }
    }
}

#[test]
fn research_without_a_current_skill_does_not_inherit_or_discover_skill_bodies() {
    const PRIOR_PROMPT: &str = "/skill prior inspect the earlier task";
    const PRIOR_BODY: &str = "---\nname: prior\ndescription: Prior task.\n---\nPRIOR-SKILL-BODY\n";
    const OTHER_BODY: &str =
        "---\nname: other\ndescription: Other task.\n---\nUNSELECTED-SKILL-BODY\n";
    const TASK: &str = "Inspect one.txt without selecting a Skill.";

    let fixture = Fixture::new();
    for (name, body) in [("prior", PRIOR_BODY), ("other", OTHER_BODY)] {
        let path = fixture
            .0
            .join(format!("workspace/.agents/skills/{name}/SKILL.md"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    let mut runtime = skill_transfer_runtime(&fixture, None);
    let prior = skill_transfer_turn(&mut runtime, PRIOR_PROMPT, None);
    assert_eq!(
        research_request_user_inputs(&prior[0]),
        vec![(
            PRIOR_PROMPT.to_owned(),
            vec![(
                ".agents/skills/prior/SKILL.md".to_owned(),
                PRIOR_BODY.as_bytes().to_vec()
            )]
        )]
    );

    let children = Arc::new(Mutex::new(Vec::new()));
    runtime.attach_research_registry(scoped_research_registry(
        &fixture,
        &runtime,
        None,
        Arc::new(Vec::new()),
        Arc::clone(&children),
        Arc::new(Mutex::new(Vec::new())),
        VecDeque::new(),
    ));
    let parent = skill_transfer_turn(
        &mut runtime,
        "Delegate a new task without a Skill.",
        Some(json!({"task":TASK})),
    );
    assert!(
        research_request_user_inputs(&parent[0])
            .iter()
            .any(|(text, attachments)| text == PRIOR_PROMPT && !attachments.is_empty())
    );
    let result = research_tool_result(&runtime);
    let requests = children.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        research_request_user_inputs(&requests[0]),
        vec![(TASK.to_owned(), Vec::new())]
    );
    let ProviderRequest::Start { context, .. } = &requests[0] else {
        panic!("a new child must start with a fresh research request");
    };
    for fragment in context.fragments() {
        let text = match fragment.content() {
            ContextFragmentContent::Text(text)
            | ContextFragmentContent::AssistantMessage { text, .. }
            | ContextFragmentContent::UserInput { text, .. } => text.as_str(),
            _ => continue,
        };
        assert!(!text.contains("PRIOR-SKILL-BODY"));
        assert!(!text.contains("UNSELECTED-SKILL-BODY"));
    }
    let journal = skill_transfer_child_journal(&fixture, result["session_id"].as_str().unwrap());
    let inputs = journal
        .ledger()
        .iter()
        .filter_map(|entry| match entry {
            codepursuit_core::SemanticLedgerEntry::UserInputAccepted {
                input, attachments, ..
            } => Some((input.as_str(), attachments)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].0, TASK);
    assert!(inputs[0].1.is_empty());
}

#[test]
fn research_continuation_preserves_skill_history_and_distinguishes_equal_sources() {
    const BODY: &str =
        "---\nname: shared\ndescription: Shared audit.\n---\nSHARED-CAPTURED-CHECK\n";
    const PROJECT_PATH: &str = ".agents/skills/shared/SKILL.md";
    const PERSONAL_PATH: &str = "personal:skills/shared/SKILL.md";
    const FIRST_TASK: &str = "FIRST: inspect one.txt with the selected audit.";
    const SECOND_TASK: &str = "SECOND: continue the same investigation.";
    const THIRD_TASK: &str = "THIRD: continue with the newly selected audit.";
    const PRIVATE_CONTENT: &str = "PERSONAL-SUPPORT-FILE-MUST-STAY-PRIVATE";

    let fixture = Fixture::new();
    let project = fixture.0.join("workspace").join(PROJECT_PATH);
    let personal_root = fixture.0.join("personal");
    let personal = personal_root.join("skills/shared/SKILL.md");
    for path in [&project, &personal] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, BODY).unwrap();
    }
    std::fs::write(
        personal.parent().unwrap().join("private-notes.txt"),
        PRIVATE_CONTENT,
    )
    .unwrap();
    let mut runtime = skill_transfer_runtime(&fixture, Some(&personal_root));
    let children = Arc::new(Mutex::new(Vec::new()));
    runtime.attach_research_registry(scoped_research_registry(
        &fixture,
        &runtime,
        None,
        Arc::new(Vec::new()),
        Arc::clone(&children),
        Arc::new(Mutex::new(Vec::new())),
        VecDeque::from([
            (WORKSPACE_READ_OPERATION, json!({"path":"one.txt"})),
            (
                crate::tools::SKILL_READ_OPERATION,
                json!({"name":"shared", "relative_path":"private-notes.txt"}),
            ),
            (
                WORKSPACE_READ_OPERATION,
                json!({"path":"../personal/skills/shared/private-notes.txt"}),
            ),
        ]),
    ));
    let first_parent = skill_transfer_turn(
        &mut runtime,
        "/skill shared delegate the first audit",
        Some(json!({"task":FIRST_TASK})),
    );
    assert_eq!(
        research_request_user_inputs(&first_parent[0])[0].1,
        vec![(PROJECT_PATH.to_owned(), BODY.as_bytes().to_vec())]
    );
    let first_result = research_tool_result(&runtime);
    let child_id = first_result["session_id"].as_str().unwrap().to_owned();
    let first_count = children.lock().unwrap().len();
    assert!(first_count > 1, "the child must execute its read attempts");

    skill_transfer_turn(
        &mut runtime,
        "Continue the audit without selecting a Skill.",
        Some(json!({"task":SECOND_TASK, "child_session_id":child_id})),
    );
    let second_result = research_tool_result(&runtime);
    assert_eq!(
        second_result["session_id"].as_str(),
        Some(child_id.as_str())
    );
    let second_count = children.lock().unwrap().len();
    assert!(second_count > first_count);

    // Agents policy resolves project-first; removing the project source makes the
    // next explicit selection resolve to the identically named personal Skill.
    std::fs::remove_file(&project).unwrap();
    std::fs::remove_dir(project.parent().unwrap()).unwrap();
    let third_parent = skill_transfer_turn(
        &mut runtime,
        "/skill shared delegate the next audit",
        Some(json!({"task":THIRD_TASK, "child_session_id":child_id})),
    );
    let parent_inputs = research_request_user_inputs(&third_parent[0]);
    let selected = parent_inputs
        .iter()
        .find(|(text, _)| text == "/skill shared delegate the next audit")
        .unwrap();
    assert_eq!(
        selected.1,
        vec![(PERSONAL_PATH.to_owned(), BODY.as_bytes().to_vec())]
    );
    let third_result = research_tool_result(&runtime);
    assert_eq!(third_result["session_id"].as_str(), Some(child_id.as_str()));

    let expected_first = (
        FIRST_TASK.to_owned(),
        vec![(PROJECT_PATH.to_owned(), BODY.as_bytes().to_vec())],
    );
    let expected_second = (SECOND_TASK.to_owned(), Vec::new());
    let expected_third = (
        THIRD_TASK.to_owned(),
        vec![(PERSONAL_PATH.to_owned(), BODY.as_bytes().to_vec())],
    );
    let requests = children.lock().unwrap();
    assert!(requests.len() > second_count);
    assert_eq!(
        research_request_user_inputs(&requests[0]),
        vec![expected_first.clone()]
    );
    assert_eq!(
        research_request_user_inputs(&requests[first_count]),
        vec![expected_first.clone(), expected_second.clone()]
    );
    assert_eq!(
        research_request_user_inputs(&requests[second_count]),
        vec![expected_first, expected_second, expected_third]
    );
    assert!(requests.iter().any(|request| {
        research_outputs(request)
            .iter()
            .any(|output| output.contains("first file"))
    }));
    assert!(requests.iter().all(|request| {
        research_outputs(request)
            .iter()
            .all(|output| !output.contains(PRIVATE_CONTENT))
    }));

    let journal = skill_transfer_child_journal(&fixture, &child_id);
    let inputs = journal
        .ledger()
        .iter()
        .filter_map(|entry| match entry {
            codepursuit_core::SemanticLedgerEntry::UserInputAccepted {
                turn_id,
                input,
                attachments,
                ..
            } => Some((turn_id, input.as_str(), attachments)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(inputs.len(), 3);
    assert_ne!(inputs[0].0, inputs[1].0);
    assert_ne!(inputs[1].0, inputs[2].0);
    assert_eq!(inputs[0].1, FIRST_TASK);
    assert_eq!(inputs[1].1, SECOND_TASK);
    assert_eq!(inputs[2].1, THIRD_TASK);
    assert_eq!(inputs[0].2.len(), 1);
    assert!(inputs[1].2.is_empty());
    assert_eq!(inputs[2].2.len(), 1);
    let first = &inputs[0].2[0];
    let third = &inputs[2].2[0];
    assert_eq!(first.path().as_str(), PROJECT_PATH);
    assert!(first.path().workspace_path().is_some());
    assert_eq!(third.path().as_str(), PERSONAL_PATH);
    assert_eq!(third.path().personal_path(), Some("skills/shared/SKILL.md"));
    assert_eq!(first.blob().digest(), third.blob().digest());

    let parent_view = runtime.product_view();
    let parent_attachments = parent_view
        .items
        .iter()
        .filter_map(|item| match &item.content {
            crate::ProductViewContent::User {
                text, attachments, ..
            } if text == "/skill shared delegate the first audit"
                || text == "/skill shared delegate the next audit" =>
            {
                Some(attachments)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(parent_attachments.len(), 2);
    assert_eq!(parent_attachments[0].len(), 1);
    assert_eq!(parent_attachments[1].len(), 1);
    assert_eq!(parent_attachments[0][0].path, PROJECT_PATH);
    assert_eq!(parent_attachments[1][0].path, PERSONAL_PATH);
    assert_eq!(
        parent_attachments[0][0].digest_sha256,
        first.blob().digest().to_lower_hex()
    );
    assert_eq!(
        parent_attachments[1][0].digest_sha256,
        third.blob().digest().to_lower_hex()
    );
    let grants = parent_view
        .items
        .iter()
        .filter_map(|item| match &item.content {
            crate::ProductViewContent::Tool(tool) if tool.operation == RESEARCH_OPERATION => {
                Some(serde_json::from_str::<serde_json::Value>(&tool.arguments).unwrap())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(grants.len(), 3);
    assert_eq!(grants[0]["skill_input"]["name"], "shared");
    assert_eq!(grants[0]["skill_input"]["source"], "workspace");
    assert_eq!(grants[0]["skill_input"]["attachment"]["path"], PROJECT_PATH);
    assert!(grants[1].get("skill_input").is_none());
    assert_eq!(grants[2]["skill_input"]["name"], "shared");
    assert_eq!(grants[2]["skill_input"]["source"], "personal");
    assert_eq!(
        grants[2]["skill_input"]["attachment"]["path"],
        PERSONAL_PATH
    );
    assert_eq!(
        grants[0]["skill_input"]["attachment"]["blob"]["digest_sha256"],
        grants[2]["skill_input"]["attachment"]["blob"]["digest_sha256"]
    );
    assert_eq!(grants[0]["root_grant"], grants[1]["root_grant"]);
    assert_eq!(grants[0]["root_grant"], grants[2]["root_grant"]);

    let view = crate::ProductView::from_journal(&journal);
    let denied_skill_reads = view.items.iter().filter(|item| {
        matches!(&item.content, crate::ProductViewContent::Tool(tool)
            if tool.operation == crate::tools::SKILL_READ_OPERATION
                && matches!(&tool.outcome, Some(CanonicalToolOutcome::NotExecuted(outcome))
                    if outcome.reason == codepursuit_protocol::ToolNotExecutedReason::AuthorizationDenied))
    }).count();
    assert_eq!(denied_skill_reads, 3);
    let rejected_personal_paths = view.items.iter().filter(|item| {
        matches!(&item.content, crate::ProductViewContent::ToolRejected { operation, arguments, .. }
            if operation == WORKSPACE_READ_OPERATION && arguments.contains("../personal/skills/shared/private-notes.txt"))
    }).count();
    assert_eq!(rejected_personal_paths, 3);
}

#[test]
fn research_rejects_model_supplied_private_skill_input_without_dispatch() {
    const BODY: &str = "---\nname: allowed\ndescription: Allowed skill.\n---\nALLOWED-CAPTURE\n";
    let fixture = Fixture::new();
    let skill = fixture.0.join("workspace/.agents/skills/allowed/SKILL.md");
    std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
    std::fs::write(skill, BODY).unwrap();
    let mut runtime = skill_transfer_runtime(&fixture, None);
    let children = Arc::new(Mutex::new(Vec::new()));
    let factories = Arc::new(Mutex::new(Vec::new()));
    runtime.attach_research_registry(scoped_research_registry(
        &fixture,
        &runtime,
        None,
        Arc::new(Vec::new()),
        Arc::clone(&children),
        Arc::clone(&factories),
        VecDeque::new(),
    ));
    let parent = skill_transfer_turn(
        &mut runtime,
        "/skill allowed delegate with an explicitly selected Skill",
        Some(json!({
            "task":"Inspect one.txt",
            "skill_input":{"name":"forged", "source":"personal", "attachment":{}}
        })),
    );
    assert_eq!(
        research_request_user_inputs(&parent[0])[0].1[0].1,
        BODY.as_bytes()
    );
    let view = runtime.product_view();
    let rejection = view.items.iter().find_map(|item| match &item.content {
        crate::ProductViewContent::ToolRejected {
            operation, message, ..
        } if operation == RESEARCH_OPERATION => Some(message),
        _ => None,
    });
    let rejection = rejection.expect("the model's research proposal must be rejected");
    assert!(rejection.contains("unknown field"), "{rejection}");
    assert!(rejection.contains("skill_input"), "{rejection}");
    assert!(factories.lock().unwrap().is_empty());
    assert!(children.lock().unwrap().is_empty());
}

#[test]
fn research_grant_binds_actual_scope_and_rejects_changed_budgets() {
    let fixture = Fixture::new();
    let runtime = fixture.runtime();
    let registry = fixture.registry(&runtime, Arc::new(Mutex::new(Vec::new())));
    let intent = registry
        .intent(
            ToolCallId::new("call").unwrap(),
            "investigate",
            false,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    assert!(registry.authorizes(&intent));
    let mut arguments: serde_json::Value =
        serde_json::from_str(intent.normalized_arguments()).unwrap();
    arguments["max_model_requests"] = json!(100);
    let changed = ToolIntent::new(
        intent.tool_call_id().clone(),
        intent.principal().clone(),
        intent.normalized_operation(),
        arguments.to_string(),
        intent.resources().to_vec(),
        intent.egress_destinations().to_vec(),
        vec![intent.effect().clone()],
    )
    .unwrap();
    assert!(!registry.authorizes(&changed));
}

#[test]
fn research_schema_requires_a_task_and_accepts_background_continuation() {
    let schema = research_tool().input_schema().clone();
    assert_eq!(schema["type"], "object");
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["required"], json!(["task"]));
    assert!(schema.get("oneOf").is_none());
    assert_eq!(
        schema["properties"]["child_session_id"]["pattern"],
        "^research-[0-9a-f]{64}$"
    );
    assert_eq!(
        schema["properties"]["linked_workspace_id"]["type"],
        "string"
    );
    assert_eq!(schema["properties"]["reference_ids"]["type"], "array");
    assert_eq!(schema["properties"]["reference_ids"]["uniqueItems"], true);
    let id = format!("research-{}", "a".repeat(64));
    for request in [
        json!({"task":"inspect"}),
        json!({"task":"inspect", "background":true}),
        json!({"task":"continue", "background":false, "child_session_id":id}),
        json!({"task":"continue", "background":true, "child_session_id":id}),
    ] {
        assert!(serde_json::from_value::<ResearchTask>(request).is_ok());
    }
    for request in [
        json!({"child_session_id":id}),
        json!({"task":"continue", "child_session_id":null}),
        json!({"task":"continue", "background":null}),
        json!({"task":"continue", "unknown":true}),
    ] {
        assert!(serde_json::from_value::<ResearchTask>(request).is_err());
    }
    let fixture = Fixture::new();
    let runtime = fixture.runtime();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let registry = fixture.registry(&runtime, Arc::clone(&requests));
    assert!(
        registry
            .intent(
                ToolCallId::new("background-follow-up").unwrap(),
                "continue",
                true,
                Some(&id),
                None,
                None,
                None,
                None,
            )
            .is_err()
    );
    assert!(requests.lock().unwrap().is_empty());
}

#[test]
fn child_provider_budget_consumer_receives_selected_limits_through_boxed_route() {
    let fixture = Fixture::new();
    let runtime = fixture.runtime();
    let limits_seen = Arc::new(Mutex::new(None));
    let assessments = Arc::new(AtomicU64::new(0));
    let provider_limits = Arc::clone(&limits_seen);
    let provider_assessments = Arc::clone(&assessments);
    let selected_limits = ModelContextLimits::new(
        Some(128_000),
        Some(96_000),
        Some(32_000),
        ContextLimitSource::ExplicitConfiguration,
    )
    .unwrap();
    let registry = ResearchRegistry::new(
        runtime.workspace_handle(),
        fixture.0.join("parent.research"),
        runtime.projection().session_id().clone(),
        fixture.descriptor(),
        WorkspaceInstructionPolicy::Disabled,
        move |_, _, _, _| {
            Ok(Box::new(BudgetScript {
                inner: Script {
                    calls: VecDeque::from([(
                        WORKSPACE_READ_OPERATION,
                        json!({"schema_version":1,"path":"one.txt"}),
                    )]),
                    observed: Arc::new(Mutex::new(Vec::new())),
                },
                limits_seen: Arc::clone(&provider_limits),
                assessments: Arc::clone(&provider_assessments),
            }))
        },
    )
    .with_model_limits(BTreeMap::from([(
        "fixture-model".to_owned(),
        selected_limits.clone(),
    )]));
    let intent = registry
        .intent(
            ToolCallId::new("budget-forwarding").unwrap(),
            "inspect the file",
            false,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let result = registry
        .execute(
            &intent,
            &ModelAttemptId::new("budget-forwarding-attempt").unwrap(),
            ProcessCancellation::default(),
            Arc::new(|_| {}),
            None,
        )
        .unwrap();

    assert_eq!(result.outcome(), EffectOutcome::Applied);
    assert_eq!(*limits_seen.lock().unwrap(), Some(selected_limits));
    assert!(assessments.load(Ordering::Relaxed) > 0);
}

#[test]
fn settled_background_research_status_and_wait_keep_maximally_escaped_summary_under_tool_cap() {
    let fixture = Fixture::new();
    let runtime = fixture.runtime();
    let registry = fixture.registry(&runtime, Arc::new(Mutex::new(Vec::new())));
    let objective = format!("o{}", "\u{0001}".repeat(8 * 1024 - 1));
    let summary = format!("s{}", "\u{0001}".repeat(8 * 1024 - 1));
    let task = codepursuit_storage::BackgroundResearchTask {
        task_id: "research-task-escaped".to_owned(),
        child_session_id: "research-escaped".to_owned(),
        turn_id: "turn-escaped".to_owned(),
        attempt_id: "attempt-escaped".to_owned(),
        tool_call_id: "tool-escaped".to_owned(),
        effect_id: "effect-escaped".to_owned(),
        intent_digest: "intent-escaped".to_owned(),
        objective,
        model: "fixture-model".to_owned(),
        effort: Some("high".to_owned()),
        state: codepursuit_storage::BackgroundResearchTaskState::Completed,
        terminal_json: Some(
            json!({
                "state": "completed",
                "outcome": "Applied",
                "summary": summary,
                "model_requests": 8,
                "tool_calls": 0,
                "usage": []
            })
            .to_string(),
        ),
        created_at_milliseconds: 1,
        updated_at_milliseconds: 2,
    };
    registry.task_registry().cache_task(task);

    for (operation, call_id, arguments) in [
        (
            RESEARCH_STATUS_OPERATION,
            "escaped-status",
            json!({"task_id":"research-task-escaped"}),
        ),
        (
            RESEARCH_WAIT_OPERATION,
            "escaped-wait",
            json!({"task_id":"research-task-escaped","timeout_ms":1000}),
        ),
    ] {
        let principal = ToolPrincipal::new(
            ToolPrincipalKind::RuntimeSubagent,
            "research",
            runtime.workspace_handle().binding().workspace_id().clone(),
        )
        .unwrap();
        let intent = ToolIntent::new(
            ToolCallId::new(call_id).unwrap(),
            principal,
            operation,
            arguments.to_string(),
            vec!["research-task:research-task-escaped".to_owned()],
            Vec::new(),
            vec![PlannedEffect::new(
                EffectId::new(format!("research-control:{call_id}")).unwrap(),
                codepursuit_core::EffectRecovery::SafeRetry,
            )],
        )
        .unwrap();
        let result = registry
            .execute_control(&intent, ProcessCancellation::default())
            .unwrap();
        let payload = result.result().content().as_str();
        assert!(
            payload.len() <= MAX_TOOL_RESULT_BYTES,
            "{} bytes",
            payload.len()
        );
        let value: serde_json::Value = serde_json::from_str(payload).unwrap();
        assert_eq!(value["summary"], summary);
        assert!(value.get("objective").is_none());
    }
}

#[test]
fn direct_review_compaction_usage_includes_all_three_requests() {
    let fixture = Fixture::new();
    std::fs::write(fixture.0.join("workspace/note.txt"), "task facts\n").unwrap();
    let requests = Arc::new(AtomicU64::new(0));
    let compactions = Arc::new(AtomicU64::new(0));
    let runtime = fixture.runtime();
    let registry = compacting_registry(
        &fixture,
        &runtime,
        Arc::clone(&requests),
        Arc::clone(&compactions),
    );
    let turn_id = TurnId::new("parent:compacting-review:turn").unwrap();
    let task = "Read note.txt and report its contents.".to_owned();
    let review = ReviewStartedPayload {
        turn_id: turn_id.clone(),
        workspace_id: codepursuit_protocol::WorkspaceId::new("research-workspace").unwrap(),
        target: "worktree (unstaged + untracked)".to_owned(),
        task: task.clone(),
        scope: "worktree".to_owned(),
        resolved_base: None,
        resolved_head: None,
        branch: None,
        selected_paths: vec!["note.txt".to_owned()],
        child_session_id: registry.direct_child_id(&turn_id, &task),
        provider: "fixture".to_owned(),
        model: "fixture-model".to_owned(),
    };
    let outcome = registry
        .execute_direct(
            &review,
            &[],
            None,
            runtime.workspace_handle().as_ref(),
            ProcessCancellation::default(),
            Arc::new(|_| {}),
            None,
        )
        .unwrap()
        .child;

    assert_eq!(
        outcome.outcome,
        EffectOutcome::Applied,
        "{}",
        outcome.summary
    );
    assert_eq!(requests.load(Ordering::Relaxed), 3);
    assert_eq!(compactions.load(Ordering::Relaxed), 1);
    assert_compacting_result_usage(&json!({
        "model_requests": outcome.model_requests,
        "tool_calls": outcome.tool_calls,
        "usage": crate::view::provider_usage_views(&outcome.usage),
    }));
}

#[test]
fn split_summary_keeps_the_original_review_only_when_truncated() {
    let exact = "x".repeat(MAX_SUMMARY_BYTES);
    let (summary, full_answer) = split_summary(exact.clone());
    assert_eq!(summary, exact);
    assert!(full_answer.is_none());

    let tail = "\n\n[F1] [P1] billing.py:3 Refunds for 12 units return 262 cents instead of 3000.";
    let body_bytes = 12 * 1024 - tail.len();
    let mut answer = "查".repeat(body_bytes / 3);
    answer.push_str(&" ".repeat(body_bytes % 3));
    answer.push_str(tail);
    let original = answer.as_ptr();
    let (summary, full_answer) = split_summary(answer);
    let full_answer = full_answer.unwrap();
    assert_eq!(full_answer.as_ptr(), original);
    assert_eq!(full_answer.len(), 12 * 1024);
    assert!(full_answer.ends_with(tail));
    let notice = "\n[Subtask summary truncated; full evidence remains in the child Session.]";
    let prefix = summary.strip_suffix(notice).unwrap();
    assert!(full_answer.starts_with(prefix));
    assert!(summary.len() <= MAX_SUMMARY_BYTES);
    assert!(summary.len() + '查'.len_utf8() > MAX_SUMMARY_BYTES);
}

#[test]
fn direct_review_uses_only_the_research_child_factory_and_keeps_parent_history_empty() {
    let fixture = Fixture::new();
    let observed_child = Arc::new(Mutex::new(Vec::new()));
    let runtime = fixture.runtime();
    let registry = fixture.registry(&runtime, Arc::clone(&observed_child));
    let turn_id = TurnId::new("parent:review:turn").unwrap();
    let task = "Inspect the selected files and report read-only findings.".to_owned();
    let review = ReviewStartedPayload {
        turn_id: turn_id.clone(),
        workspace_id: codepursuit_protocol::WorkspaceId::new("research-workspace").unwrap(),
        target: "worktree (unstaged + untracked)".to_owned(),
        task: task.clone(),
        scope: "worktree".to_owned(),
        resolved_base: None,
        resolved_head: None,
        branch: None,
        selected_paths: vec!["one.txt".to_owned(), "two.txt".to_owned()],
        child_session_id: registry.direct_child_id(&turn_id, &task),
        provider: "fixture".to_owned(),
        model: "fixture-model".to_owned(),
    };
    let outcome = registry
        .execute_direct(
            &review,
            &[],
            None,
            runtime.workspace_handle().as_ref(),
            ProcessCancellation::default(),
            Arc::new(|_| {}),
            None,
        )
        .unwrap()
        .child;

    assert_eq!(outcome.outcome, EffectOutcome::Applied);
    assert_eq!(outcome.model_requests, 6);
    assert_eq!(outcome.tool_calls, 5);
    assert_eq!(observed_child.lock().unwrap().len(), 6);
    assert_eq!(runtime.records().len(), 0);
    let child_database = fixture.0.join("parent.research").join(format!(
        "{}.db",
        review
            .child_session_id
            .as_str()
            .strip_prefix("research-")
            .unwrap()
    ));
    let child_journal =
        SqliteRuntimeJournal::open_read_only(&child_database, review.child_session_id.clone())
            .unwrap();
    let child_view = crate::ProductView::from_journal(&child_journal);
    let child_json = serde_json::to_string(&child_view).unwrap();
    assert!(child_json.contains("denied"), "{child_json}");
    drop(child_journal);
    let requests_before = observed_child.lock().unwrap().len();
    let rejected = registry.intent(
        ToolCallId::new("review-follow-up").unwrap(),
        "continue",
        false,
        Some(review.child_session_id.as_str()),
        None,
        None,
        None,
        None,
    );
    assert!(rejected.is_err());
    assert_eq!(observed_child.lock().unwrap().len(), requests_before);
}

#[test]
fn research_child_descriptor_keeps_its_original_service_tier() {
    let fixture = Fixture::new();
    let old = fixture.descriptor();
    let parent = old
        .clone()
        .with_service_tier(Some(
            codepursuit_core::ProviderServiceTier::new("priority").unwrap(),
        ))
        .with_anthropic_speed(Some(codepursuit_core::ProviderSpeed::new("fast").unwrap()));
    let make_child = |descriptor: &SessionDescriptor| {
        child_descriptor(
            descriptor,
            &SessionId::new("research-tier-parent").unwrap(),
            &ModelAttemptId::new("research-tier-attempt").unwrap(),
            "intent",
            json!({}),
            None,
        )
        .unwrap()
    };
    let old_child = make_child(&old);
    let new_child = make_child(&parent);
    assert!(old_child.service_tier().is_none());
    assert!(old_child.anthropic_speed().is_none());
    assert_eq!(
        new_child.service_tier().map(|tier| tier.as_str()),
        Some("priority")
    );
    assert_eq!(
        new_child.anthropic_speed().map(|speed| speed.as_str()),
        Some("fast")
    );
    let direct_review = copy_child_settings(&parent, fixture.descriptor());
    assert_eq!(
        direct_review.service_tier().map(|tier| tier.as_str()),
        Some("priority")
    );
    assert_eq!(
        direct_review.anthropic_speed().map(|speed| speed.as_str()),
        Some("fast")
    );
    assert!(old_child.service_tier().is_none());
    assert!(old_child.anthropic_speed().is_none());
}

#[test]
fn rebound_registry_builds_children_from_selected_model_and_effort() {
    let fixture = Fixture::new();
    let runtime = fixture.runtime();
    let base_descriptor = fixture.descriptor();
    let selected_limits = ModelContextLimits::new(
        Some(128_000),
        Some(96_000),
        Some(32_000),
        ContextLimitSource::ExplicitConfiguration,
    )
    .unwrap();
    let selected_target = ProviderTargetV1::new(
        ProviderKind::new("anthropic").unwrap(),
        codepursuit_core::ProviderEndpointV1::new(
            "https://anthropic.fixture.invalid",
            "/v1/messages",
            "anthropic-research-target",
        )
        .unwrap(),
        AccountProfileIdentity::profile("anthropic-research-account").unwrap(),
        ProviderApiSurfaceV1::new("messages", "fixture").unwrap(),
        ProviderModelIdentity::new("selected-model").unwrap(),
        ProviderTransportOptionsFingerprint::new("anthropic-research-transport").unwrap(),
    );
    let selected_descriptor = SessionDescriptor::new(selected_target, "{}")
        .unwrap()
        .with_reasoning_effort(Some("high".to_owned()))
        .with_anthropic_thinking(Some(
            codepursuit_storage::AnthropicThinkingSelection::new("enabled", Some(4_096)).unwrap(),
        ))
        .with_model_limits(Some(selected_limits.clone()));
    let observed_settings = Arc::new(Mutex::new(None));
    let seen_settings = Arc::clone(&observed_settings);
    let registry = ResearchRegistry::new(
        runtime.workspace_handle(),
        fixture.0.join("parent.research"),
        runtime.projection().session_id().clone(),
        base_descriptor,
        WorkspaceInstructionPolicy::Disabled,
        move |descriptor, _, _, _| {
            *seen_settings.lock().unwrap() = Some((
                descriptor
                    .provider_target()
                    .provider_kind()
                    .as_str()
                    .to_owned(),
                descriptor.provider_target().model().as_str().to_owned(),
                descriptor.reasoning_effort().map(str::to_owned),
                descriptor
                    .anthropic_thinking()
                    .map(|selection| (selection.mode().to_owned(), selection.budget_tokens())),
            ));
            Ok(Box::new(Script {
                calls: VecDeque::from([(
                    WORKSPACE_READ_OPERATION,
                    json!({"schema_version":1,"path":"one.txt"}),
                )]),
                observed: Arc::new(Mutex::new(Vec::new())),
            }))
        },
    )
    .with_model_limits(BTreeMap::from([(
        "selected-model".to_owned(),
        selected_limits.clone(),
    )]));
    let registry = registry.for_model_settings(selected_descriptor);
    let intent = registry
        .intent(
            ToolCallId::new("selected-settings").unwrap(),
            "investigate",
            false,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let result = registry
        .execute(
            &intent,
            &ModelAttemptId::new("selected-settings-attempt").unwrap(),
            ProcessCancellation::default(),
            Arc::new(|_| {}),
            None,
        )
        .unwrap();

    assert_eq!(result.outcome(), EffectOutcome::Applied);
    assert_eq!(
        *observed_settings.lock().unwrap(),
        Some((
            "anthropic".to_owned(),
            "selected-model".to_owned(),
            Some("high".to_owned()),
            Some(("enabled".to_owned(), Some(4_096))),
        ))
    );
    let value: serde_json::Value =
        serde_json::from_str(result.result().content().as_str()).unwrap();
    let child_id = SessionId::new(value["session_id"].as_str().unwrap()).unwrap();
    let child_database = fixture.0.join("parent.research").join(format!(
        "{}.db",
        child_id.as_str().strip_prefix("research-").unwrap()
    ));
    let child_journal = SqliteRuntimeJournal::open_read_only(&child_database, child_id).unwrap();
    assert_eq!(
        child_journal
            .session_descriptor()
            .unwrap()
            .provider_target()
            .provider_kind()
            .as_str(),
        "anthropic"
    );
    assert_eq!(
        child_journal
            .session_descriptor()
            .unwrap()
            .reasoning_effort(),
        Some("high")
    );
    assert_eq!(
        child_journal
            .session_descriptor()
            .unwrap()
            .anthropic_thinking()
            .map(|selection| (selection.mode(), selection.budget_tokens())),
        Some(("enabled", Some(4_096)))
    );
    assert_eq!(
        child_journal.session_descriptor().unwrap().model_limits(),
        Some(&selected_limits)
    );
    let child_view = crate::ProductView::from_journal(&child_journal);
    assert!(child_view.items.iter().any(|item| {
        matches!(
            &item.content,
            crate::ProductViewContent::Tool(tool)
                if tool.operation == WORKSPACE_READ_OPERATION
        )
    }));
    assert!(!child_view.items.iter().any(|item| {
        matches!(
            &item.content,
            crate::ProductViewContent::Tool(tool) if tool.operation == RESEARCH_OPERATION
        )
    }));
}

#[test]
fn rebound_registry_copies_gemini_thinking_to_the_child_descriptor() {
    let fixture = Fixture::new();
    let runtime = fixture.runtime();
    let selected_target = ProviderTargetV1::new(
        ProviderKind::new("gemini").unwrap(),
        codepursuit_core::ProviderEndpointV1::new(
            "https://generativelanguage.fixture.invalid",
            "/v1beta",
            "gemini-research-target",
        )
        .unwrap(),
        AccountProfileIdentity::profile("gemini-research-account").unwrap(),
        ProviderApiSurfaceV1::new("generate_content", "fixture").unwrap(),
        ProviderModelIdentity::new("gemini-selected-model").unwrap(),
        ProviderTransportOptionsFingerprint::new("gemini-research-transport").unwrap(),
    );
    let selected_descriptor = SessionDescriptor::new(selected_target, "{}")
        .unwrap()
        .with_gemini_thinking(Some(
            codepursuit_storage::GeminiThinkingSelection::level("future_level").unwrap(),
        ));
    let observed_settings = Arc::new(Mutex::new(None));
    let seen_settings = Arc::clone(&observed_settings);
    let registry = ResearchRegistry::new(
        runtime.workspace_handle(),
        fixture.0.join("parent.research"),
        runtime.projection().session_id().clone(),
        fixture.descriptor(),
        WorkspaceInstructionPolicy::Disabled,
        move |descriptor, _, _, _| {
            *seen_settings.lock().unwrap() = Some((
                descriptor
                    .provider_target()
                    .provider_kind()
                    .as_str()
                    .to_owned(),
                descriptor
                    .gemini_thinking()
                    .and_then(|selection| selection.level_value().map(str::to_owned)),
            ));
            Ok(Box::new(Script {
                calls: VecDeque::from([(
                    WORKSPACE_READ_OPERATION,
                    json!({"schema_version":1,"path":"one.txt"}),
                )]),
                observed: Arc::new(Mutex::new(Vec::new())),
            }))
        },
    );
    let registry = registry.for_model_settings(selected_descriptor);
    let intent = registry
        .intent(
            ToolCallId::new("gemini-selected-settings").unwrap(),
            "investigate",
            false,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let result = registry
        .execute(
            &intent,
            &ModelAttemptId::new("gemini-selected-settings-attempt").unwrap(),
            ProcessCancellation::default(),
            Arc::new(|_| {}),
            None,
        )
        .unwrap();

    assert_eq!(result.outcome(), EffectOutcome::Applied);
    assert_eq!(
        *observed_settings.lock().unwrap(),
        Some(("gemini".to_owned(), Some("future_level".to_owned())))
    );
    let value: serde_json::Value =
        serde_json::from_str(result.result().content().as_str()).unwrap();
    let child_id = SessionId::new(value["session_id"].as_str().unwrap()).unwrap();
    let child_database = fixture.0.join("parent.research").join(format!(
        "{}.db",
        child_id.as_str().strip_prefix("research-").unwrap()
    ));
    let child_journal = SqliteRuntimeJournal::open_read_only(&child_database, child_id).unwrap();
    assert_eq!(
        child_journal
            .session_descriptor()
            .unwrap()
            .gemini_thinking()
            .and_then(|selection| selection.level_value().map(str::to_owned)),
        Some("future_level".to_owned())
    );
}

#[test]
fn oversized_parent_identity_is_a_known_failure_before_child_startup() {
    let fixture = Fixture::new();
    let runtime = fixture.runtime();
    let registry = ResearchRegistry::new(
        runtime.workspace_handle(),
        fixture.0.join("parent.research"),
        SessionId::new("p".repeat(64 * 1024)).unwrap(),
        fixture.descriptor(),
        WorkspaceInstructionPolicy::Disabled,
        |_, _, _, _| panic!("invalid child descriptor must not start a Provider"),
    );
    let intent = registry
        .intent(
            ToolCallId::new("large-parent").unwrap(),
            "investigate",
            false,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let result = registry
        .execute(
            &intent,
            &ModelAttemptId::new("attempt").unwrap(),
            ProcessCancellation::default(),
            Arc::new(|_| {}),
            None,
        )
        .unwrap();
    assert_eq!(result.outcome(), EffectOutcome::Failed);
    assert!(!fixture.0.join("parent.research").exists());
}

#[test]
fn child_budget_failure_can_continue_with_history_and_invocation_scoped_results() {
    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    runtime
        .set_goal("first research goal", Some(10_000))
        .unwrap();
    let original_limits = ModelContextLimits::new(
        Some(128_000),
        Some(96_000),
        Some(32_000),
        ContextLimitSource::ExplicitConfiguration,
    )
    .unwrap();
    let changed_limits = ModelContextLimits::new(
        Some(64_000),
        Some(48_000),
        Some(16_000),
        ContextLimitSource::ExplicitConfiguration,
    )
    .unwrap();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let seen = observed.clone();
    let invocations = Arc::new(AtomicU64::new(0));
    let invocations_seen = Arc::clone(&invocations);
    let descriptors = Arc::new(Mutex::new(Vec::new()));
    let descriptors_seen = Arc::clone(&descriptors);
    let limits_seen = Arc::new(Mutex::new(None));
    let provider_limits = Arc::clone(&limits_seen);
    let assessments = Arc::new(AtomicU64::new(0));
    let provider_assessments = Arc::clone(&assessments);
    let descriptor = fixture
        .descriptor()
        .with_reasoning_effort(Some("high".to_owned()));
    let registry = Arc::new(
        ResearchRegistry::new(
            runtime.workspace_handle(),
            fixture.0.join("parent.research"),
            runtime.projection().session_id().clone(),
            descriptor,
            WorkspaceInstructionPolicy::Disabled,
            move |descriptor, _, _, _| {
                descriptors_seen.lock().unwrap().push(descriptor.clone());
                let invocation = invocations_seen.fetch_add(1, Ordering::SeqCst);
                Ok(Box::new(BudgetScript {
                    inner: Script {
                        calls: std::iter::repeat_n(
                            (
                                WORKSPACE_READ_OPERATION,
                                json!({"schema_version":1,"path":"one.txt"}),
                            ),
                            if invocation == 0 { 9 } else { 1 },
                        )
                        .collect(),
                        observed: seen.clone(),
                    },
                    limits_seen: Arc::clone(&provider_limits),
                    assessments: Arc::clone(&provider_assessments),
                }))
            },
        )
        .with_model_limits(BTreeMap::from([(
            "fixture-model".to_owned(),
            original_limits.clone(),
        )])),
    );
    runtime.attach_research_registry(Arc::clone(&registry));
    let intent = registry
        .intent(
            ToolCallId::new("budget").unwrap(),
            "keep investigating",
            false,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let result = registry
        .execute(
            &intent,
            &ModelAttemptId::new("budget-attempt").unwrap(),
            ProcessCancellation::default(),
            Arc::new(|_| {}),
            runtime.goal_meter_binding().unwrap(),
        )
        .unwrap();
    assert_eq!(observed.lock().unwrap().len(), 8);
    assert_eq!(result.outcome(), EffectOutcome::Failed);
    let value: serde_json::Value =
        serde_json::from_str(result.result().content().as_str()).unwrap();
    assert_eq!(value["model_requests"], 8);
    assert_eq!(value["tool_calls"], 8);
    assert_eq!(value["usage"].as_array().unwrap().len(), 8);
    assert!(
        value["summary"].as_str().unwrap().contains("budget"),
        "{value}"
    );
    let child_id = value["session_id"].as_str().unwrap().to_owned();
    let child_database = fixture.0.join("parent.research").join(format!(
        "{}.db",
        child_id.strip_prefix("research-").unwrap()
    ));
    let child_session = SessionId::new(child_id.clone()).unwrap();
    let original_descriptor =
        SqliteRuntimeJournal::read_session_descriptor(&child_database, child_session.clone())
            .unwrap();
    assert_eq!(original_descriptor.model_limits(), Some(&original_limits));
    let old_turn_id = {
        let journal =
            SqliteRuntimeJournal::open_read_only(&child_database, child_session.clone()).unwrap();
        let turn = journal.projection().current_turn().unwrap();
        assert_eq!(
            turn.terminal(),
            Some(codepursuit_core::TurnTerminalState::Failed)
        );
        turn.id().clone()
    };
    assert_eq!(runtime.goal().unwrap().unwrap().known_tokens, 120);

    let busy = SessionRuntime::open_in_workspace(
        &child_database,
        runtime.workspace_handle(),
        child_session.clone(),
        &original_descriptor,
        BuiltinToolPolicy::Research,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let busy_intent = registry
        .intent(
            ToolCallId::new("busy-follow-up").unwrap(),
            "continue when idle",
            false,
            Some(&child_id),
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let rejected = registry
        .execute(
            &busy_intent,
            &ModelAttemptId::new("busy-follow-up-attempt").unwrap(),
            ProcessCancellation::default(),
            Arc::new(|_| {}),
            runtime.goal_meter_binding().unwrap(),
        )
        .unwrap();
    assert_eq!(rejected.outcome(), EffectOutcome::Failed);
    assert_eq!(invocations.load(Ordering::SeqCst), 1);
    assert_eq!(observed.lock().unwrap().len(), 8);
    drop(busy);

    let other_parent = registry.for_session(SessionId::new("different-parent").unwrap());
    assert!(
        other_parent
            .intent(
                ToolCallId::new("wrong-parent").unwrap(),
                "continue",
                false,
                Some(&child_id),
                None,
                None,
                None,
                None,
            )
            .is_err()
    );
    let other_endpoint = ProviderTargetV1::new(
        ProviderKind::new("fixture").unwrap(),
        codepursuit_core::ProviderEndpointV1::new("https://other.invalid", "/v1", "other-target")
            .unwrap(),
        AccountProfileIdentity::profile("other-account").unwrap(),
        ProviderApiSurfaceV1::new("fixture", "v1").unwrap(),
        ProviderModelIdentity::new("other-model").unwrap(),
        ProviderTransportOptionsFingerprint::new("other-transport").unwrap(),
    );
    let changed_endpoint_registry =
        registry.for_model_settings(SessionDescriptor::new(other_endpoint, "{}").unwrap());
    let endpoint_intent = changed_endpoint_registry
        .intent(
            ToolCallId::new("endpoint-follow-up").unwrap(),
            "continue",
            false,
            Some(&child_id),
            None,
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        endpoint_intent.egress_destinations(),
        &["https://fixture.invalid".to_owned()]
    );
    assert!(changed_endpoint_registry.authorizes(&endpoint_intent));
    for invalid in [
        "coding-0123456789abcdef01234567",
        "research-not-hex",
        "research-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
    ] {
        assert!(
            registry
                .intent(
                    ToolCallId::new("invalid-id").unwrap(),
                    "continue",
                    false,
                    Some(invalid),
                    None,
                    None,
                    None,
                    None,
                )
                .is_err()
        );
    }
    assert_eq!(invocations.load(Ordering::SeqCst), 1);

    let mut model_provider = Script {
        calls: VecDeque::new(),
        observed: Arc::new(Mutex::new(Vec::new())),
    };
    runtime
        .select_model_with_limits(
            &mut model_provider,
            ProviderModelIdentity::new("parent-next-model").unwrap(),
            Some(codepursuit_providers::NativeReasoningEffort::new("low").unwrap()),
            None,
            None,
            None,
            false,
        )
        .unwrap();
    assert_eq!(
        runtime
            .current_descriptor()
            .provider_target()
            .model()
            .as_str(),
        "parent-next-model"
    );
    runtime
        .set_goal("second research goal", Some(10_000))
        .unwrap();
    let current = runtime.research_registry_handle().unwrap();
    let mut rebound = current.for_model_settings(runtime.current_descriptor().clone());
    Arc::get_mut(&mut rebound)
        .unwrap()
        .model_limits
        .insert("fixture-model".to_owned(), changed_limits);
    runtime.attach_research_registry(Arc::clone(&rebound));
    let follow_up = rebound
        .intent(
            ToolCallId::new("budget-follow-up").unwrap(),
            "NEW_RESEARCH_TASK examine the earlier read and continue",
            false,
            Some(&child_id),
            None,
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        follow_up.egress_destinations(),
        &["https://fixture.invalid".to_owned()]
    );
    let result = rebound
        .execute(
            &follow_up,
            &ModelAttemptId::new("budget-follow-up-attempt").unwrap(),
            ProcessCancellation::default(),
            Arc::new(|_| {}),
            runtime.goal_meter_binding().unwrap(),
        )
        .unwrap();
    assert_eq!(result.outcome(), EffectOutcome::Applied);
    let value: serde_json::Value =
        serde_json::from_str(result.result().content().as_str()).unwrap();
    assert_eq!(value["session_id"].as_str(), Some(child_id.as_str()));
    assert_eq!(value["model_requests"], 2);
    assert_eq!(value["tool_calls"], 1);
    assert_eq!(value["usage"].as_array().unwrap().len(), 2);
    assert_eq!(runtime.goal().unwrap().unwrap().known_tokens, 30);
    assert_eq!(*limits_seen.lock().unwrap(), Some(original_limits.clone()));
    let descriptors = descriptors.lock().unwrap();
    assert_eq!(descriptors.len(), 2);
    assert_eq!(descriptors[1], original_descriptor);
    assert_eq!(
        descriptors[1].provider_target().model().as_str(),
        "fixture-model"
    );
    assert_eq!(descriptors[1].reasoning_effort(), Some("high"));
    let observed = observed.lock().unwrap();
    assert_eq!(observed.len(), 10);
    assert!(read_version_from_context(&observed[8], "one.txt").is_some());
    assert!(format!("{:?}", observed[8]).contains("NEW_RESEARCH_TASK"));
    drop(observed);
    let journal = SqliteRuntimeJournal::open_read_only(&child_database, child_session).unwrap();
    assert_eq!(journal.session_descriptor().unwrap(), &original_descriptor);
    let new_turn = journal.projection().current_turn().unwrap();
    assert_ne!(new_turn.id(), &old_turn_id);
    assert_eq!(
        new_turn.terminal(),
        Some(codepursuit_core::TurnTerminalState::Committed)
    );
    let child_view = crate::ProductView::from_journal(&journal);
    assert!(
        serde_json::to_string(&child_view)
            .unwrap()
            .contains("NEW_RESEARCH_TASK")
    );
    drop(journal);
    drop(descriptors);

    runtime.clear_goal().unwrap();
    let mut parent = Script {
        calls: VecDeque::from([(
            RESEARCH_OPERATION,
            json!({
                "task":"Continue this investigation through the parent tool entry.",
                "child_session_id":child_id,
            }),
        )]),
        observed: Arc::new(Mutex::new(Vec::new())),
    };
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut runtime,
        &mut parent,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        CliOptions {
            prompt: Some("Continue the existing research child.".to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(
        exit,
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(&diagnostics)
    );
    let cli_result = research_tool_result(&runtime);
    assert_eq!(cli_result["session_id"].as_str(), Some(child_id.as_str()));
    assert_eq!(cli_result["model_requests"], 2);
    assert_eq!(cli_result["tool_calls"], 1);
}

#[test]
fn completed_research_child_accepts_a_new_background_invocation() {
    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    runtime
        .set_goal("first research goal", Some(10_000))
        .unwrap();
    let original_limits = ModelContextLimits::new(
        Some(128_000),
        Some(96_000),
        Some(32_000),
        ContextLimitSource::ExplicitConfiguration,
    )
    .unwrap();
    let changed_limits = ModelContextLimits::new(
        Some(64_000),
        Some(48_000),
        Some(16_000),
        ContextLimitSource::ExplicitConfiguration,
    )
    .unwrap();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&observed);
    let descriptors = Arc::new(Mutex::new(Vec::new()));
    let descriptors_seen = Arc::clone(&descriptors);
    let limits_seen = Arc::new(Mutex::new(None));
    let provider_limits = Arc::clone(&limits_seen);
    let assessments = Arc::new(AtomicU64::new(0));
    let registry = Arc::new(
        ResearchRegistry::new(
            runtime.workspace_handle(),
            fixture.0.join("parent.research"),
            runtime.projection().session_id().clone(),
            fixture
                .descriptor()
                .with_reasoning_effort(Some("high".to_owned())),
            WorkspaceInstructionPolicy::Disabled,
            move |descriptor, _, _, _| {
                descriptors_seen.lock().unwrap().push(descriptor.clone());
                Ok(Box::new(BudgetScript {
                    inner: Script {
                        calls: VecDeque::from([(
                            WORKSPACE_READ_OPERATION,
                            json!({"schema_version":1,"path":"one.txt"}),
                        )]),
                        observed: Arc::clone(&seen),
                    },
                    limits_seen: Arc::clone(&provider_limits),
                    assessments: Arc::clone(&assessments),
                }))
            },
        )
        .with_model_limits(BTreeMap::from([(
            "fixture-model".to_owned(),
            original_limits.clone(),
        )])),
    );
    runtime.attach_research_registry(Arc::clone(&registry));
    let initial = registry
        .intent(
            ToolCallId::new("first-background-invocation").unwrap(),
            "Read the first file and retain the evidence",
            true,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let initial_attempt = ModelAttemptId::new("first-background-attempt").unwrap();
    let launch = registry
        .prepare_background_launch(
            &initial,
            &initial_attempt,
            runtime.goal_meter_binding().unwrap(),
        )
        .unwrap()
        .unwrap();
    let child = launch.child_session_id.clone();
    let first = runtime
        .prepare_background_research_task(
            &launch,
            &TurnId::new("first-parent-turn").unwrap(),
            &initial_attempt,
            &initial,
        )
        .unwrap();
    registry.start_background(launch, Arc::new(|| {})).unwrap();
    let completion = registry
        .task_registry()
        .wait(
            &first.task_id,
            Duration::from_secs(10),
            &ProcessCancellation::default(),
        )
        .expect("initial background child must settle");
    assert_eq!(completion.outcome, EffectOutcome::Applied);
    runtime.reconcile_background_research_tasks().unwrap();
    let original = runtime.background_research_task(&first.task_id).unwrap();
    assert_eq!(
        original.state,
        codepursuit_storage::BackgroundResearchTaskState::Completed
    );
    assert_eq!(observed.lock().unwrap().len(), 2);
    assert_eq!(runtime.goal().unwrap().unwrap().known_tokens, 30);
    let terminal = original.terminal_json.clone().unwrap();
    let child_database = fixture
        .0
        .join("parent.research")
        .join(format!("{}.db", research_child_identity_from_id(&child)));
    let original_descriptor =
        SqliteRuntimeJournal::read_session_descriptor(&child_database, child.clone()).unwrap();
    let old_turn = SqliteRuntimeJournal::open_read_only(&child_database, child.clone())
        .unwrap()
        .projection()
        .current_turn()
        .unwrap()
        .id()
        .clone();
    runtime.clear_goal().unwrap();
    runtime
        .set_goal("second research goal", Some(10_000))
        .unwrap();
    let mut model_provider = Script {
        calls: VecDeque::new(),
        observed: Arc::new(Mutex::new(Vec::new())),
    };
    runtime
        .select_model_with_limits(
            &mut model_provider,
            ProviderModelIdentity::new("parent-next-model").unwrap(),
            Some(codepursuit_providers::NativeReasoningEffort::new("low").unwrap()),
            None,
            None,
            None,
            false,
        )
        .unwrap();
    let current = runtime.research_registry_handle().unwrap();
    let mut registry = current.for_model_settings(runtime.current_descriptor().clone());
    Arc::get_mut(&mut registry)
        .unwrap()
        .model_limits
        .insert("fixture-model".to_owned(), changed_limits);
    runtime.attach_research_registry(Arc::clone(&registry));

    let continued = registry.intent(
        ToolCallId::new("second-background-invocation").unwrap(),
        "BACKGROUND_CONTINUATION inspect the earlier evidence while the parent works",
        true,
        Some(child.as_str()),
        None,
        None,
        None,
        None,
    );
    assert!(
        continued.is_ok(),
        "completed child {child:?} has one Completed task and 2 initial requests; \
         new background continuation must be accepted: {:?}",
        continued.err()
    );
    let continued = continued.unwrap();
    let attempt = ModelAttemptId::new("second-background-attempt").unwrap();
    let launch = registry
        .prepare_background_launch(&continued, &attempt, runtime.goal_meter_binding().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(launch.child_session_id, child);
    assert_ne!(launch.task_id, first.task_id);
    assert_eq!(launch.model, "fixture-model");
    assert_eq!(launch.effort.as_deref(), Some("high"));
    assert!(
        SessionRuntime::open_in_workspace(
            &child_database,
            runtime.workspace_handle(),
            child.clone(),
            &original_descriptor,
            BuiltinToolPolicy::Research,
            SessionApproval::AllowOnce,
            WorkspaceInstructionPolicy::Disabled,
        )
        .is_err(),
        "the prepared worker must retain the child owner"
    );
    assert_eq!(
        observed.lock().unwrap().len(),
        2,
        "admission must precede Provider dispatch"
    );
    let second = runtime
        .prepare_background_research_task(
            &launch,
            &TurnId::new("second-parent-turn").unwrap(),
            &attempt,
            &continued,
        )
        .unwrap();
    registry.start_background(launch, Arc::new(|| {})).unwrap();
    let completion = registry
        .task_registry()
        .wait(
            &second.task_id,
            Duration::from_secs(10),
            &ProcessCancellation::default(),
        )
        .expect("continued background child must settle");
    assert_eq!(completion.outcome, EffectOutcome::Applied);
    assert_eq!(completion.model_requests, Some(2));
    assert_eq!(completion.tool_calls, Some(1));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(completion.usage_json.as_deref().unwrap())
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );
    runtime.reconcile_background_research_tasks().unwrap();
    let old = runtime.background_research_task(&first.task_id).unwrap();
    assert_eq!(old.state, original.state);
    assert_eq!(old.terminal_json.as_deref(), Some(terminal.as_str()));
    assert_eq!(runtime.goal().unwrap().unwrap().known_tokens, 30);
    assert_eq!(*limits_seen.lock().unwrap(), Some(original_limits));
    assert_eq!(
        descriptors.lock().unwrap().as_slice(),
        &[original_descriptor.clone(), original_descriptor.clone()]
    );
    let journal = SqliteRuntimeJournal::open_read_only(&child_database, child.clone()).unwrap();
    let new_turn = journal.projection().current_turn().unwrap();
    assert_ne!(new_turn.id(), &old_turn);
    assert_eq!(
        new_turn.id().as_str(),
        format!(
            "{}:research-child:{}:turn",
            child.as_str(),
            registry.child_identity(&attempt, &continued)
        )
    );
    let completed_turn = new_turn.id().clone();
    drop(journal);
    {
        let observed = observed.lock().unwrap();
        assert_eq!(observed.len(), 4);
        assert!(read_version_from_context(&observed[2], "one.txt").is_some());
        assert!(format!("{:?}", observed[2]).contains("BACKGROUND_CONTINUATION"));
    }

    // The next durable invocation has not accepted a Turn when its owner disappears.
    let pending = registry
        .intent(
            ToolCallId::new("third-background-invocation").unwrap(),
            "Do not replay this work",
            true,
            Some(child.as_str()),
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let pending_attempt = ModelAttemptId::new("third-background-attempt").unwrap();
    let pending_launch = registry
        .prepare_background_launch(&pending, &pending_attempt, None)
        .unwrap()
        .unwrap();
    assert!(
        registry
            .prepare_background_launch(
                &pending,
                &ModelAttemptId::new("busy-background-attempt").unwrap(),
                None,
            )
            .is_err(),
        "an already held child owner must reject another launch"
    );
    let pending_task = runtime
        .prepare_background_research_task(
            &pending_launch,
            &TurnId::new("third-parent-turn").unwrap(),
            &pending_attempt,
            &pending,
        )
        .unwrap();
    assert_eq!(observed.lock().unwrap().len(), 4);
    drop(pending_launch);
    // Discarding the launch joins its prepared worker and releases the child owner.
    drop(
        SessionRuntime::open_in_workspace(
            &child_database,
            runtime.workspace_handle(),
            child.clone(),
            &original_descriptor,
            BuiltinToolPolicy::Research,
            SessionApproval::AllowOnce,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap(),
    );
    let parent_descriptor = runtime.current_descriptor().clone();
    let parent_workspace = runtime.workspace_handle();
    drop(runtime);
    let mut reopened = SessionRuntime::open_in_workspace(
        &fixture.0.join("parent.db"),
        parent_workspace,
        SessionId::new("parent").unwrap(),
        &parent_descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    reopened.attach_research_registry(Arc::clone(&registry));
    let unknown = reopened
        .background_research_task(&pending_task.task_id)
        .unwrap();
    assert_eq!(
        unknown.state,
        codepursuit_storage::BackgroundResearchTaskState::OutcomeUnknown
    );
    let status = research_status_payload(&unknown);
    assert_eq!(status["state"], "outcome_unknown");
    assert!(status.get("summary").is_none());
    assert!(status.get("usage").is_none());
    assert_eq!(
        reopened
            .background_research_task(&first.task_id)
            .unwrap()
            .terminal_json
            .as_deref(),
        Some(terminal.as_str())
    );
    let journal = SqliteRuntimeJournal::open_read_only(&child_database, child.clone()).unwrap();
    assert_eq!(
        journal.projection().current_turn().unwrap().id(),
        &completed_turn
    );
    drop(journal);

    let retry = registry
        .intent(
            ToolCallId::new("fourth-background-invocation").unwrap(),
            "Continue after unknown",
            true,
            Some(child.as_str()),
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let retry_attempt = ModelAttemptId::new("fourth-background-attempt").unwrap();
    let retry_launch = registry
        .prepare_background_launch(&retry, &retry_attempt, None)
        .unwrap()
        .unwrap();
    assert!(matches!(
        reopened.prepare_background_research_task(
            &retry_launch,
            &TurnId::new("fourth-parent-turn").unwrap(),
            &retry_attempt,
            &retry,
        ),
        Err(crate::session::SessionRuntimeError::Storage(
            codepursuit_storage::SqliteJournalError::BackgroundResearchTaskConflict { .. }
        ))
    ));
    drop(retry_launch);
    assert_eq!(
        observed.lock().unwrap().len(),
        4,
        "unknown task must block background dispatch"
    );

    let foreground = registry
        .intent(
            ToolCallId::new("foreground-after-unknown").unwrap(),
            "Explicitly continue",
            false,
            Some(child.as_str()),
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let result = registry
        .execute(
            &foreground,
            &ModelAttemptId::new("foreground-after-unknown-attempt").unwrap(),
            ProcessCancellation::default(),
            Arc::new(|_| {}),
            None,
        )
        .unwrap();
    assert_eq!(result.outcome(), EffectOutcome::Applied);
    assert_eq!(
        reopened
            .background_research_task(&pending_task.task_id)
            .unwrap()
            .state,
        codepursuit_storage::BackgroundResearchTaskState::OutcomeUnknown
    );
}

#[test]
fn completed_background_research_continues_without_changing_the_recorded_task() {
    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&observed);
    let registry = Arc::new(ResearchRegistry::new(
        runtime.workspace_handle(),
        fixture.0.join("parent.research"),
        runtime.projection().session_id().clone(),
        fixture.descriptor(),
        WorkspaceInstructionPolicy::Disabled,
        move |_, _, _, _| {
            Ok(Box::new(Script {
                calls: VecDeque::from([(
                    WORKSPACE_READ_OPERATION,
                    json!({"schema_version":1,"path":"one.txt"}),
                )]),
                observed: Arc::clone(&seen),
            }))
        },
    ));
    runtime.attach_research_registry(Arc::clone(&registry));
    let intent = registry
        .intent(
            ToolCallId::new("completed-background").unwrap(),
            "Read the first file",
            true,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let attempt = ModelAttemptId::new("completed-background-attempt").unwrap();
    let launch = registry
        .prepare_background_launch(&intent, &attempt, None)
        .unwrap()
        .unwrap();
    let child_id = launch.child_session_id.clone();
    let task = runtime
        .prepare_background_research_task(
            &launch,
            &TurnId::new("completed-background-parent-turn").unwrap(),
            &attempt,
            &intent,
        )
        .unwrap();
    registry.start_background(launch, Arc::new(|| {})).unwrap();
    let completion = registry
        .task_registry()
        .wait(
            &task.task_id,
            Duration::from_secs(10),
            &ProcessCancellation::default(),
        )
        .expect("background worker must settle");
    assert_eq!(completion.outcome, EffectOutcome::Applied);
    runtime.reconcile_background_research_tasks().unwrap();
    let before = runtime.background_research_task(&task.task_id).unwrap();
    assert_eq!(
        before.state,
        codepursuit_storage::BackgroundResearchTaskState::Completed
    );
    let terminal_json = before.terminal_json.clone().unwrap();
    let follow_up = registry
        .intent(
            ToolCallId::new("background-foreground-follow-up").unwrap(),
            "BACKGROUND_FOLLOW_UP use the earlier evidence",
            false,
            Some(child_id.as_str()),
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let result = registry
        .execute(
            &follow_up,
            &ModelAttemptId::new("background-foreground-attempt").unwrap(),
            ProcessCancellation::default(),
            Arc::new(|_| {}),
            None,
        )
        .unwrap();
    assert_eq!(result.outcome(), EffectOutcome::Applied);
    let value: serde_json::Value =
        serde_json::from_str(result.result().content().as_str()).unwrap();
    assert_eq!(value["session_id"], child_id.as_str());
    assert_eq!(value["model_requests"], 2);
    assert_eq!(value["tool_calls"], 1);
    let after = runtime.background_research_task(&task.task_id).unwrap();
    assert_eq!(after.state, before.state);
    assert_eq!(after.terminal_json.as_deref(), Some(terminal_json.as_str()));
    let observed = observed.lock().unwrap();
    assert_eq!(observed.len(), 4);
    assert!(read_version_from_context(&observed[2], "one.txt").is_some());
    assert!(format!("{:?}", observed[2]).contains("BACKGROUND_FOLLOW_UP"));
}

#[cfg(unix)]
#[test]
fn background_research_long_result_observation_survives_continuation() {
    use codepursuit_storage::SessionCollaborationMode;
    use std::io::Read;

    const NOTE: &str = "Synthetic note: verify the original observation.\n";
    const FIRST_TASK: &str = "Read note.txt and report the observation.";
    const SECOND_TASK: &str = "Recheck the observation and give a short follow-up.";
    const FOLLOW_UP: &str = "Short continuation B.";
    const NOTICE: &str =
        "\n[Subtask summary truncated; full evidence remains in the child Session.]";

    // Reuse the normal scripted tool loop while choosing the accepted final text.
    struct AnswerProvider {
        inner: Script,
        answer: String,
    }

    impl ProviderPort for AnswerProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let mut events = self.inner.send(request)?;
            for event in &mut events {
                if let ProviderEvent::AssistantTextDelta { fragment, .. } = event {
                    *fragment = self.answer.clone();
                }
            }
            Ok(events)
        }

        fn cancel(
            &mut self,
            attempt: &ModelAttemptId,
        ) -> Result<codepursuit_core::ProviderCancellationOutcome, RuntimePortError> {
            self.inner.cancel(attempt)
        }
    }

    impl CancellableProviderPort for AnswerProvider {
        type Cancellation = ProcessCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            self.inner.prepare_dispatch()
        }

        fn set_tool_directory(
            &mut self,
            tools: Vec<codepursuit_providers::ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            self.inner.set_tool_directory(tools)
        }
    }

    struct ParentProvider(Script);

    impl ProviderPort for ParentProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let operation = self.0.calls.front().map(|(operation, _)| *operation);
            if operation == Some(RESEARCH_WAIT_OPERATION)
                || operation == Some(RESEARCH_STATUS_OPERATION)
            {
                let task_id = research_outputs(&request)
                    .iter()
                    .rev()
                    .filter_map(|output| serde_json::from_str::<serde_json::Value>(output).ok())
                    .find_map(|value| value["task_id"].as_str().map(str::to_owned))
                    .expect("the Owner returned the background task ID");
                self.0.calls.front_mut().unwrap().1 = if operation == Some(RESEARCH_WAIT_OPERATION)
                {
                    json!({"task_id":task_id,"timeout_ms":10000})
                } else {
                    json!({"task_id":task_id})
                };
            }
            self.0.send(request)
        }

        fn cancel(
            &mut self,
            attempt: &ModelAttemptId,
        ) -> Result<codepursuit_core::ProviderCancellationOutcome, RuntimePortError> {
            self.0.cancel(attempt)
        }
    }

    impl CancellableProviderPort for ParentProvider {
        type Cancellation = ProcessCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            self.0.prepare_dispatch()
        }

        fn set_tool_directory(
            &mut self,
            tools: Vec<codepursuit_providers::ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            self.0.set_tool_directory(tools)
        }
    }

    fn owner_result(runtime: &SessionRuntime, operation: &str) -> serde_json::Value {
        let view = runtime.product_view();
        let tool = view
            .items
            .iter()
            .rev()
            .find_map(|item| match &item.content {
                crate::ProductViewContent::Tool(tool) if tool.operation == operation => Some(tool),
                _ => None,
            })
            .expect("the Owner recorded the requested tool");
        let Some(CanonicalToolOutcome::Effect(effect)) = &tool.outcome else {
            panic!("the Owner tool did not settle")
        };
        assert_eq!(effect.outcome, EffectOutcome::Applied);
        serde_json::from_str(effect.result.as_ref().unwrap().content().as_str()).unwrap()
    }

    fn owner_turn(
        runtime: &mut SessionRuntime,
        arguments: serde_json::Value,
        observed: Arc<Mutex<Vec<ProviderRequest>>>,
    ) -> (serde_json::Value, serde_json::Value, serde_json::Value) {
        let mut parent = ParentProvider(Script {
            calls: VecDeque::from([
                (RESEARCH_OPERATION, arguments),
                (RESEARCH_WAIT_OPERATION, json!({})),
                (RESEARCH_STATUS_OPERATION, json!({})),
            ]),
            observed,
        });
        let mut diagnostics = Vec::new();
        let exit = serve_cli(
            runtime,
            &mut parent,
            Cursor::new(Vec::<u8>::new()),
            &mut Vec::new(),
            &mut diagnostics,
            CliOptions {
                prompt: Some("Delegate the research and check its result.".to_owned()),
                attachments: Vec::new(),
                interactive: false,
                input_echoes_to_diagnostics: false,
                json: false,
                interactive_approval: true,
                local_config_display: None,
            },
        )
        .unwrap();
        assert_eq!(
            exit,
            RunExit::Success,
            "{}",
            String::from_utf8_lossy(&diagnostics)
        );
        (
            research_tool_result(runtime),
            owner_result(runtime, RESEARCH_WAIT_OPERATION),
            owner_result(runtime, RESEARCH_STATUS_OPERATION),
        )
    }

    fn control(registry: &ResearchRegistry, operation: &str, task_id: &str) -> serde_json::Value {
        let arguments = ResearchControl {
            task_id: task_id.to_owned(),
            timeout_ms: (operation == RESEARCH_WAIT_OPERATION).then_some(1000),
        };
        let intent = registry
            .control_intent(
                ToolCallId::new(format!("a04-observe-{operation}")).unwrap(),
                operation,
                &arguments,
            )
            .unwrap();
        assert!(registry.authorizes(&intent));
        let result = registry
            .execute_control(&intent, ProcessCancellation::default())
            .unwrap();
        assert_eq!(result.outcome(), EffectOutcome::Applied);
        serde_json::from_str(result.result().content().as_str()).unwrap()
    }

    fn assistant_identity(view: &crate::ProductView, answer: &str) -> (String, String, String) {
        view.items
            .iter()
            .find_map(|item| match &item.content {
                crate::ProductViewContent::Assistant {
                    turn_id,
                    attempt_id,
                    assistant_item_id,
                    text,
                } if text == answer => Some((
                    turn_id.as_str().to_owned(),
                    attempt_id.as_str().to_owned(),
                    assistant_item_id.as_str().to_owned(),
                )),
                _ => None,
            })
            .expect("the committed child answer is present")
    }

    fn snapshot(root: &Path, stage: &str, fixture: &Fixture, child: &SessionId) -> PathBuf {
        let directory = root.join(stage);
        let research = directory.join("parent.research");
        std::fs::create_dir(&directory).unwrap();
        std::fs::create_dir(&research).unwrap();
        let database_name = format!("{}.db", research_child_identity_from_id(child));
        codepursuit_storage::backup_database(
            &fixture.0.join("parent.research").join(&database_name),
            &research.join(database_name),
        )
        .unwrap();
        let config = json!({
            "schema_version": 2,
            "database_path": directory.join("parent.db"),
            "workspace_root": &directory,
            "session_id": "parent",
            "workspace_id": "research-workspace",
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
            "egress": {"expires_at_unix_ms": u64::MAX}
        });
        let path = directory.join("config.json");
        std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
        path
    }

    fn counts(
        parent: &Mutex<Vec<ProviderRequest>>,
        child: &Mutex<Vec<ProviderRequest>>,
    ) -> (usize, usize) {
        (parent.lock().unwrap().len(), child.lock().unwrap().len())
    }

    fn record(root: &Option<PathBuf>, receipt: &serde_json::Value) {
        if let Some(root) = root {
            let temporary = root.join("receipt.tmp");
            std::fs::write(&temporary, serde_json::to_vec(receipt).unwrap()).unwrap();
            std::fs::rename(temporary, root.join("receipt.json")).unwrap();
        }
    }

    fn summary_facts(value: &serde_json::Value, marker: &str) -> serde_json::Value {
        let summary = value.get("summary").and_then(serde_json::Value::as_str);
        json!({
            "state": value.get("state"),
            "bytes": summary.map(str::len),
            "sha256": summary.map(|text| format!("{:x}", Sha256::digest(text.as_bytes()))),
            "has_notice": summary.map(|text| text.contains(NOTICE)),
            "tail_present": summary.map(|text| text.contains(marker))
        })
    }

    fn task_summary(task: &codepursuit_storage::BackgroundResearchTask) -> serde_json::Value {
        serde_json::from_str(task.terminal_json.as_deref().expect("task is terminal"))
            .expect("the task terminal record is JSON")
    }

    fn parent_invocation(
        runtime: &SessionRuntime,
        task: &codepursuit_storage::BackgroundResearchTask,
    ) -> serde_json::Value {
        json!({
            "session_id": runtime.projection().session_id().as_str(),
            "turn_id": task.turn_id.as_str(),
            "attempt_id": task.attempt_id.as_str(),
            "tool_call_id": task.tool_call_id.as_str(),
            "effect_id": task.effect_id.as_str(),
            "intent_digest": task.intent_digest.as_str()
        })
    }

    fn check_parent_source(
        runtime: &SessionRuntime,
        task: &codepursuit_storage::BackgroundResearchTask,
        child_id: &str,
    ) {
        let view = runtime.product_view();
        let launch = view
            .items
            .iter()
            .rev()
            .find_map(|item| match &item.content {
                crate::ProductViewContent::Tool(tool) if tool.operation == RESEARCH_OPERATION => {
                    Some(tool)
                }
                _ => None,
            })
            .expect("the launch is recorded by the parent Owner");
        assert_eq!(task.child_session_id, child_id);
        assert_eq!(task.turn_id, launch.turn_id.as_str());
        assert_eq!(task.attempt_id, launch.attempt_id.as_str());
        assert_eq!(task.tool_call_id, launch.tool_call_id.as_str());
        assert_eq!(task.intent_digest, launch.intent_digest);
        assert_eq!(task.effect_id, launch.effects[0].effect_id.as_str());
    }

    let observation_root =
        std::env::var_os("CODEPURSUIT_RESEARCH_RESULT_OBSERVATION_DIR").map(PathBuf::from);
    if let Some(root) = &observation_root {
        assert!(
            root.is_absolute() && root.is_dir(),
            "observation root must be an existing absolute directory"
        );
    }
    let mut random = [0_u8; 16];
    std::fs::File::open("/dev/urandom")
        .unwrap()
        .read_exact(&mut random)
        .unwrap();
    let marker = format!(
        "A04_ORIGINAL_TAIL_{}",
        random
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    );
    let answer = format!("{}\n{marker}", "A".repeat(12 * 1024 - marker.len() - 1));
    assert_eq!(answer.len(), 12 * 1024);
    let expected_summary = format!("{}{NOTICE}", &answer[..MAX_SUMMARY_BYTES - NOTICE.len()]);
    let mut receipt = json!({
        "schema_version": 1,
        "child_session_id": null,
        "a": {
            "text_bytes": answer.len(),
            "text_sha256": format!("{:x}", Sha256::digest(answer.as_bytes())),
            "tail_marker": marker.as_str(),
            "summary_observations": {}
        },
        "b": {"text": FOLLOW_UP, "summary_observations": {}},
        "read_controls": {}
    });
    record(&observation_root, &receipt);

    let fixture = Fixture::new();
    std::fs::write(fixture.0.join("workspace/note.txt"), NOTE).unwrap();
    let mut runtime = fixture.runtime();
    runtime
        .set_collaboration_mode(SessionCollaborationMode::Plan, None)
        .unwrap();
    let parent_requests = Arc::new(Mutex::new(Vec::new()));
    let child_requests = Arc::new(Mutex::new(Vec::new()));
    let child_seen = Arc::clone(&child_requests);
    let factories = Arc::new(AtomicU64::new(0));
    let factory_calls = Arc::clone(&factories);
    let first_answer = answer.clone();
    let registry = Arc::new(ResearchRegistry::new(
        runtime.workspace_handle(),
        fixture.0.join("parent.research"),
        runtime.projection().session_id().clone(),
        runtime.current_descriptor().clone(),
        WorkspaceInstructionPolicy::Disabled,
        move |_, _, _, _| {
            let invocation = factory_calls.fetch_add(1, Ordering::SeqCst);
            assert!(invocation < 2, "unexpected child Provider creation");
            let calls = if invocation == 0 {
                VecDeque::from([(
                    WORKSPACE_READ_OPERATION,
                    json!({"schema_version":1,"path":"note.txt"}),
                )])
            } else {
                VecDeque::new()
            };
            Ok(Box::new(AnswerProvider {
                inner: Script {
                    calls,
                    observed: Arc::clone(&child_seen),
                },
                answer: if invocation == 0 {
                    first_answer.clone()
                } else {
                    FOLLOW_UP.to_owned()
                },
            }))
        },
    ));
    runtime.attach_research_registry(Arc::clone(&registry));

    let (first, owner_wait, owner_status) = owner_turn(
        &mut runtime,
        json!({"task":FIRST_TASK,"background":true}),
        Arc::clone(&parent_requests),
    );
    let owner_wait_a = summary_facts(&owner_wait, &marker);
    let owner_status_a = summary_facts(&owner_status, &marker);
    receipt["a"]["launch_state"] = first["state"].clone();
    receipt["a"]["task_id"] = first["task_id"].clone();
    receipt["child_session_id"] = first["session_id"].clone();
    receipt["a"]["summary_bytes"] = owner_status_a["bytes"].clone();
    receipt["a"]["summary_sha256"] = owner_status_a["sha256"].clone();
    receipt["a"]["summary_observations"]["owner_wait"] = owner_wait_a;
    receipt["a"]["summary_observations"]["owner_status"] = owner_status_a;
    record(&observation_root, &receipt);
    assert_eq!(first["state"], "accepted");
    let task_a = first["task_id"].as_str().unwrap().to_owned();
    let child_id = first["session_id"].as_str().unwrap().to_owned();
    let child = SessionId::new(child_id.clone()).unwrap();
    let before_a = counts(&parent_requests, &child_requests);
    let history_list_intent = crate::history::test_intent(
        crate::history::HISTORY_LIST_OPERATION,
        &json!({"kind":"research"}).to_string(),
        runtime.workspace_handle().binding().workspace_id(),
    );
    let listing = runtime
        .history_read_result(&history_list_intent)
        .unwrap()
        .unwrap();
    assert_eq!(listing.outcome(), EffectOutcome::Applied);
    let listing: serde_json::Value =
        serde_json::from_str(listing.result().content().as_str()).unwrap();
    let launch = listing["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| {
            entry["research_source"] == "background_launch" && entry["preview"] == FIRST_TASK
        })
        .expect("the committed Owner launch is discoverable");
    let history_read_intent = crate::history::test_intent(
        crate::history::HISTORY_READ_OPERATION,
        &json!({"ledger_index":launch["ledger_index"],"source_id":launch["source_id"],"max_bytes":8192}).to_string(),
        runtime.workspace_handle().binding().workspace_id(),
    );
    let page_result = runtime
        .history_read_result(&history_read_intent)
        .unwrap()
        .unwrap();
    assert_eq!(page_result.outcome(), EffectOutcome::Applied);
    let history_page: serde_json::Value =
        serde_json::from_str(page_result.result().content().as_str()).unwrap();
    assert_eq!(history_page["eof"], true);
    let launch_record: serde_json::Value =
        serde_json::from_str(history_page["text"].as_str().unwrap()).unwrap();
    assert_eq!(launch_record["task"], FIRST_TASK);
    assert_eq!(launch_record["launch_state"], "accepted");
    assert!(launch_record.get("summary").is_none() && launch_record.get("result_source").is_none());
    let original_history_record = launch_record.clone();
    let discovered_task = launch_record["task_id"].as_str().unwrap();
    assert_eq!(discovered_task, task_a);
    let discovered_status = control(&registry, RESEARCH_STATUS_OPERATION, discovered_task);
    assert_eq!(discovered_status["state"], "completed");
    let mut recovered = String::new();
    let mut offset = 0;
    loop {
        let result = direct_read(&runtime, &discovered_status["result_source"], offset);
        assert_eq!(result.outcome(), EffectOutcome::Applied);
        let (header, text) = page(result.result().content().as_str());
        recovered.push_str(text);
        if header["eof"] == true {
            break;
        }
        offset = header["next_byte"].as_u64().unwrap();
    }
    assert_eq!(recovered, answer);
    assert_eq!(counts(&parent_requests, &child_requests), before_a);
    assert_eq!(factories.load(Ordering::SeqCst), 1);
    receipt["read_controls"]["after_a"] = json!({
        "before": {"parent": before_a.0, "child": before_a.1}
    });
    if owner_wait["state"] == "completed"
        && let Some(root) = &observation_root
    {
        receipt["a"]["config_path"] = json!(snapshot(root, "a", &fixture, &child));
    }
    record(&observation_root, &receipt);
    let old_task = runtime.background_research_task(&task_a).unwrap();
    receipt["a"]["parent_invocation"] = parent_invocation(&runtime, &old_task);
    receipt["a"]["summary_observations"]["task_before_b"] =
        summary_facts(&task_summary(&old_task), &marker);
    record(&observation_root, &receipt);
    for result in [&owner_wait, &owner_status] {
        assert_eq!(result["state"], "completed");
        assert!(
            result["summary"].as_str() == Some(expected_summary.as_str()),
            "the Owner returned a different bounded A summary"
        );
        assert!(!result["summary"].as_str().unwrap().contains(&marker));
    }
    {
        let requests = child_requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            requests
                .iter()
                .all(|request| !format!("{request:?}").contains(&marker))
        );
        assert!(
            research_outputs(&requests[1])
                .iter()
                .any(|output| output.contains(NOTE))
        );
    }
    assert!(
        parent_requests
            .lock()
            .unwrap()
            .iter()
            .all(|request| !format!("{request:?}").contains(&marker))
    );

    assert_eq!(before_a, (4, 2));
    check_parent_source(&runtime, &old_task, &child_id);
    for operation in [RESEARCH_STATUS_OPERATION, RESEARCH_WAIT_OPERATION] {
        let result = control(&registry, operation, &task_a);
        let key = if operation == RESEARCH_STATUS_OPERATION {
            "direct_status_after_a"
        } else {
            "direct_wait_after_a"
        };
        receipt["a"]["summary_observations"][key] = summary_facts(&result, &marker);
        record(&observation_root, &receipt);
        assert_eq!(result["state"], "completed");
        assert!(
            result["summary"].as_str() == Some(expected_summary.as_str()),
            "the terminal A control returned a different bounded summary"
        );
    }
    let original = {
        let journal = skill_transfer_child_journal(&fixture, &child_id);
        let view = crate::ProductView::from_journal(&journal);
        let identity = assistant_identity(&view, &answer);
        assert_eq!(
            journal.projection().current_turn().unwrap().id().as_str(),
            identity.0
        );
        assert_eq!(
            journal
                .projection()
                .current_turn()
                .unwrap()
                .attempts()
                .last()
                .unwrap()
                .id()
                .as_str(),
            identity.1
        );
        identity
    };
    receipt["a"]["turn_id"] = json!(original.0.as_str());
    receipt["a"]["attempt_id"] = json!(original.1.as_str());
    receipt["a"]["assistant_item_id"] = json!(original.2.as_str());
    let after_a = counts(&parent_requests, &child_requests);
    receipt["read_controls"]["after_a"]["after"] = json!({"parent": after_a.0, "child": after_a.1});
    record(&observation_root, &receipt);
    assert_eq!(
        before_a, after_a,
        "terminal A reads must not dispatch a Provider"
    );

    let (second, wait_b, status_b) = owner_turn(
        &mut runtime,
        json!({"task":SECOND_TASK,"background":true,"child_session_id":child_id.as_str()}),
        Arc::clone(&parent_requests),
    );
    receipt["b"]["launch_state"] = second["state"].clone();
    receipt["b"]["task_id"] = second["task_id"].clone();
    receipt["b"]["summary_observations"]["owner_wait"] = summary_facts(&wait_b, &marker);
    receipt["b"]["summary_observations"]["owner_status"] = summary_facts(&status_b, &marker);
    record(&observation_root, &receipt);
    assert_eq!(second["state"], "accepted");
    let task_b = second["task_id"].as_str().unwrap().to_owned();
    let before_b = counts(&parent_requests, &child_requests);
    receipt["read_controls"]["after_b"] = json!({
        "before": {"parent": before_b.0, "child": before_b.1}
    });
    if wait_b["state"] == "completed"
        && let Some(root) = &observation_root
    {
        receipt["b"]["config_path"] = json!(snapshot(root, "b", &fixture, &child));
    }
    record(&observation_root, &receipt);
    let new_task = runtime.background_research_task(&task_b).unwrap();
    receipt["b"]["parent_invocation"] = parent_invocation(&runtime, &new_task);
    receipt["b"]["summary_observations"]["task_after_b"] =
        summary_facts(&task_summary(&new_task), &marker);
    record(&observation_root, &receipt);
    assert_eq!(second["session_id"].as_str(), Some(child_id.as_str()));
    assert_ne!(task_a, task_b);
    for result in [&wait_b, &status_b] {
        assert_eq!(result["state"], "completed");
        assert_eq!(result["summary"], FOLLOW_UP);
    }
    assert_eq!(factories.load(Ordering::SeqCst), 2);

    assert_eq!(before_b, (8, 3));
    check_parent_source(&runtime, &new_task, &child_id);
    let old_after = runtime.background_research_task(&task_a).unwrap();
    receipt["a"]["summary_observations"]["task_after_b"] =
        summary_facts(&task_summary(&old_after), &marker);
    record(&observation_root, &receipt);
    assert_eq!(old_after.state, old_task.state);
    assert!(
        old_after.terminal_json == old_task.terminal_json,
        "the original task terminal record changed after continuation"
    );
    for operation in [RESEARCH_STATUS_OPERATION, RESEARCH_WAIT_OPERATION] {
        let result = control(&registry, operation, &task_a);
        let key = if operation == RESEARCH_STATUS_OPERATION {
            "direct_status_after_b"
        } else {
            "direct_wait_after_b"
        };
        receipt["a"]["summary_observations"][key] = summary_facts(&result, &marker);
        record(&observation_root, &receipt);
        assert_eq!(result["state"], "completed");
        assert!(
            result["summary"].as_str() == Some(expected_summary.as_str()),
            "the old task control returned a different bounded summary after B"
        );
    }
    let continued = {
        let journal = skill_transfer_child_journal(&fixture, &child_id);
        let view = crate::ProductView::from_journal(&journal);
        assert_eq!(assistant_identity(&view, &answer), original);
        let identity = assistant_identity(&view, FOLLOW_UP);
        assert_ne!(identity.0, original.0);
        assert_eq!(
            journal.projection().current_turn().unwrap().id().as_str(),
            identity.0
        );
        assert_eq!(
            journal
                .projection()
                .current_turn()
                .unwrap()
                .attempts()
                .last()
                .unwrap()
                .id()
                .as_str(),
            identity.1
        );
        identity
    };
    receipt["b"]["turn_id"] = json!(continued.0.as_str());
    receipt["b"]["attempt_id"] = json!(continued.1.as_str());
    receipt["b"]["assistant_item_id"] = json!(continued.2.as_str());
    let after_b = counts(&parent_requests, &child_requests);
    receipt["read_controls"]["after_b"]["after"] = json!({"parent": after_b.0, "child": after_b.1});
    record(&observation_root, &receipt);
    assert_eq!(
        before_b, after_b,
        "old-result reads after B must not dispatch a Provider"
    );

    // A history lookup still sees the committed launch before a task registry is attached.
    drop(runtime);
    let reopened = fixture.runtime();
    let listing = reopened
        .history_read_result(&history_list_intent)
        .unwrap()
        .unwrap();
    let listing: serde_json::Value =
        serde_json::from_str(listing.result().content().as_str()).unwrap();
    assert!(listing["entries"].as_array().unwrap().iter().any(|entry| {
        entry["research_source"] == "background_launch" && entry["task_id"] == task_a
    }));
    let page_result = reopened
        .history_read_result(&history_read_intent)
        .unwrap()
        .unwrap();
    let history_page: serde_json::Value =
        serde_json::from_str(page_result.result().content().as_str()).unwrap();
    let launch_record: serde_json::Value =
        serde_json::from_str(history_page["text"].as_str().unwrap()).unwrap();
    assert_eq!(launch_record, original_history_record);
    assert_eq!(launch_record["task_id"], task_a);
    let unavailable_registry = registry.for_session(reopened.projection().session_id().clone());
    let unavailable_intent = unavailable_registry
        .control_intent(
            ToolCallId::new("missing-history-task-status").unwrap(),
            RESEARCH_STATUS_OPERATION,
            &ResearchControl {
                task_id: task_a,
                timeout_ms: None,
            },
        )
        .unwrap();
    let unavailable = unavailable_registry
        .execute_control(&unavailable_intent, ProcessCancellation::default())
        .unwrap();
    assert_eq!(unavailable.outcome(), EffectOutcome::Failed);
    let unavailable: serde_json::Value =
        serde_json::from_str(unavailable.result().content().as_str()).unwrap();
    assert_eq!(unavailable["state"], "unavailable");
    assert_eq!(unavailable["error"], "task_not_found");
    assert_eq!(counts(&parent_requests, &child_requests), after_b);
}

const SEPARATOR: &str = "\n\n--- original untrusted research answer ---\n";

struct ManyItems {
    items: Vec<String>,
    requests: Arc<AtomicU64>,
}

impl ProviderPort for ManyItems {
    fn send(&mut self, request: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        let attempt = request.attempt_id().clone();
        let mut events = Vec::new();
        let mut ids = Vec::new();
        for (index, text) in self.items.iter().enumerate() {
            let id = AssistantItemId::new(format!("answer-item-{index}")).unwrap();
            events.extend([
                ProviderEvent::AssistantItemStarted {
                    attempt_id: attempt.clone(),
                    assistant_item_id: id.clone(),
                },
                ProviderEvent::AssistantTextDelta {
                    attempt_id: attempt.clone(),
                    assistant_item_id: id.clone(),
                    fragment: text.clone(),
                },
                ProviderEvent::AssistantItemFinalized {
                    attempt_id: attempt.clone(),
                    assistant_item_id: id.clone(),
                },
            ]);
            ids.push(id);
        }
        events.extend([
            ProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt.clone(),
                assistant_item_ids: ids,
                tool_call_ids: Vec::new(),
            },
            ProviderEvent::TransportEnded {
                attempt_id: attempt.clone(),
            },
            ProviderEvent::Terminal {
                attempt_id: attempt,
                terminal: ProviderTerminal::completed(),
            },
        ]);
        Ok(events)
    }

    fn cancel(
        &mut self,
        _: &ModelAttemptId,
    ) -> Result<codepursuit_core::ProviderCancellationOutcome, RuntimePortError> {
        Ok(codepursuit_core::ProviderCancellationOutcome::LocalTransportAborted)
    }
}

impl CancellableProviderPort for ManyItems {
    type Cancellation = ProcessCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        ProcessCancellation::default()
    }
}

struct Parent {
    inner: SkillTransferParent,
    directory: Vec<codepursuit_providers::ProviderToolDefinition>,
    observed_directories: Arc<Mutex<Vec<Vec<codepursuit_providers::ProviderToolDefinition>>>>,
    requests: Arc<AtomicU64>,
}

impl ProviderPort for Parent {
    fn send(&mut self, request: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        self.observed_directories
            .lock()
            .unwrap()
            .push(self.directory.clone());
        self.inner.send(request)
    }

    fn cancel(
        &mut self,
        attempt: &ModelAttemptId,
    ) -> Result<codepursuit_core::ProviderCancellationOutcome, RuntimePortError> {
        self.inner.cancel(attempt)
    }
}

impl CancellableProviderPort for Parent {
    type Cancellation = ProcessCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        self.inner.prepare_dispatch()
    }

    fn set_tool_directory(
        &mut self,
        tools: Vec<codepursuit_providers::ProviderToolDefinition>,
    ) -> Result<(), RuntimePortError> {
        self.directory = tools;
        Ok(())
    }
}

fn run_owner(
    runtime: &mut SessionRuntime,
    calls: Vec<(&'static str, serde_json::Value)>,
) -> Vec<Vec<codepursuit_providers::ProviderToolDefinition>> {
    run_owner_recorded(
        runtime,
        calls,
        "Read the research result.",
        Arc::new(AtomicU64::new(0)),
    )
}

fn run_owner_recorded(
    runtime: &mut SessionRuntime,
    calls: Vec<(&'static str, serde_json::Value)>,
    prompt: &str,
    requests: Arc<AtomicU64>,
) -> Vec<Vec<codepursuit_providers::ProviderToolDefinition>> {
    let observed_directories = Arc::new(Mutex::new(Vec::new()));
    let mut parent = Parent {
        inner: SkillTransferParent {
            inner: Script {
                calls: calls.into(),
                observed: Arc::new(Mutex::new(Vec::new())),
            },
            mutation: None,
        },
        directory: Vec::new(),
        observed_directories: Arc::clone(&observed_directories),
        requests,
    };
    run_fixture_owner(runtime, &mut parent, prompt);
    let captured = observed_directories.lock().unwrap().clone();
    assert!(!captured.is_empty());
    assert!(captured.iter().all(|directory| {
        directory
            .iter()
            .any(|tool| tool.name() == RESEARCH_RESULT_READ_OPERATION)
    }));
    captured
}

fn run_fixture_owner<P: CancellableProviderPort>(
    runtime: &mut SessionRuntime,
    parent: &mut P,
    prompt: &str,
) {
    let initial =
        crate::product::session_tool_directory(runtime, runtime.collaboration_mode()).unwrap();
    parent.set_tool_directory(initial).unwrap();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        runtime,
        parent,
        Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &mut diagnostics,
        CliOptions {
            prompt: Some(prompt.to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(
        exit,
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(&diagnostics)
    );
}

fn outputs(runtime: &SessionRuntime, operation: &str) -> Vec<String> {
    runtime
        .product_view()
        .items
        .iter()
        .filter_map(|item| match &item.content {
            crate::ProductViewContent::Tool(tool) if tool.operation == operation => {
                match &tool.outcome {
                    Some(CanonicalToolOutcome::Effect(effect)) => {
                        assert_eq!(effect.outcome, EffectOutcome::Applied);
                        Some(
                            effect
                                .result
                                .as_ref()
                                .unwrap()
                                .content()
                                .as_str()
                                .to_owned(),
                        )
                    }
                    _ => panic!("tool did not settle"),
                }
            }
            _ => None,
        })
        .collect()
}

fn page(output: &str) -> (serde_json::Value, &str) {
    let (header, text) = output.split_once(SEPARATOR).unwrap();
    (serde_json::from_str(header).unwrap(), text)
}

fn direct_read(
    runtime: &SessionRuntime,
    reference: &serde_json::Value,
    offset: u64,
) -> ToolHandlerReturn {
    let registry = runtime.research_registry_handle().unwrap();
    let arguments: ResearchResultRead = serde_json::from_value(json!({
        "attempt_id":reference["attempt_id"],
        "effect_id":reference["effect_id"],
        "byte_offset":offset,
        "byte_count":4096
    }))
    .unwrap();
    let intent = registry
        .result_read_intent(ToolCallId::new("direct-result-read").unwrap(), &arguments)
        .unwrap();
    assert!(registry.authorizes(&intent));
    registry.execute_result_read(&intent).unwrap()
}

#[test]
fn history_discovers_original_research_after_compaction_and_reopen() {
    use codepursuit_core::{RuntimeProgress, RuntimeStep, SemanticLedgerEntry};

    const A_TAIL: &str = "A_ORIGINAL_TAIL_7401";
    const B_TAIL: &str = "B_ORIGINAL_TAIL_8402";
    const SUMMARY: &str = "A concluded north. B concluded south.";

    // Each continuation uses only the cursor returned by the preceding Tool result.
    struct ScanningParent {
        parent: Parent,
        pages: Vec<serde_json::Value>,
    }

    impl ProviderPort for ScanningParent {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            if !self.parent.inner.inner.observed.lock().unwrap().is_empty() {
                let page = research_outputs(&request)
                    .into_iter()
                    .rev()
                    .filter_map(|output| serde_json::from_str::<serde_json::Value>(&output).ok())
                    .find(|value| {
                        value.get("entries").is_some() && value.get("next_before").is_some()
                    })
                    .expect("the next request must contain the previous history.list result");
                assert!(self.pages.len() < 32, "history pagination must terminate");
                if let Some(previous) = self.pages.last() {
                    let previous_cursor = previous["next_before"].as_u64().unwrap();
                    if let Some(next_cursor) = page["next_before"].as_u64() {
                        assert!(next_cursor < previous_cursor);
                    }
                }
                if let Some(before) = page["next_before"].as_u64() {
                    self.parent.inner.inner.calls.push_back((
                        crate::history::HISTORY_LIST_OPERATION,
                        json!({"before":before,"limit":1,"kind":"research"}),
                    ));
                } else {
                    assert!(page["next_before"].is_null());
                }
                self.pages.push(page);
            }
            self.parent.send(request)
        }

        fn cancel(
            &mut self,
            attempt: &ModelAttemptId,
        ) -> Result<codepursuit_core::ProviderCancellationOutcome, RuntimePortError> {
            self.parent.cancel(attempt)
        }
    }

    impl CancellableProviderPort for ScanningParent {
        type Cancellation = ProcessCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            self.parent.prepare_dispatch()
        }

        fn set_tool_directory(
            &mut self,
            tools: Vec<codepursuit_providers::ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            self.parent.set_tool_directory(tools)
        }
    }

    fn compact(runtime: &mut SessionRuntime, label: &str, requests: &Arc<AtomicU64>) -> String {
        let RuntimeStep::ProviderDispatch {
            attempt_id,
            request,
        } = runtime
            .compact_context_step(
                CommandId::new(format!("a06-{label}-compact")).unwrap(),
                None,
            )
            .unwrap()
        else {
            panic!("explicit compaction must dispatch");
        };
        let context = format!("{request:?}");
        assert!(context.contains("Create a compact continuation summary"));
        let mut provider = ManyItems {
            items: vec![SUMMARY.to_owned()],
            requests: Arc::clone(requests),
        };
        let events = provider.send(request).unwrap();
        assert!(matches!(
            runtime
                .complete_provider_step(attempt_id, Ok(events))
                .unwrap(),
            RuntimeStep::Blocked(RuntimeProgress::Terminal(_))
        ));
        context
    }

    fn short_turn(runtime: &mut SessionRuntime, label: &str, requests: &Arc<AtomicU64>) {
        let RuntimeStep::ProviderDispatch {
            attempt_id,
            request,
        } = runtime
            .start_turn_step(
                CommandId::new(format!("a06-{label}-short-turn-start")).unwrap(),
                TurnId::new(format!("a06-{label}-short-turn")).unwrap(),
                "Continue briefly.".to_owned(),
                Vec::new(),
            )
            .unwrap()
        else {
            panic!("the short turn must dispatch");
        };
        let mut short_provider = ManyItems {
            items: vec!["Acknowledged.".to_owned()],
            requests: Arc::clone(requests),
        };
        let events = short_provider.send(request).unwrap();
        assert!(matches!(
            runtime
                .complete_provider_step(attempt_id, Ok(events))
                .unwrap(),
            RuntimeStep::Blocked(RuntimeProgress::Terminal(_))
        ));
    }

    fn parent_ledger(fixture: &Fixture) -> Vec<SemanticLedgerEntry> {
        SqliteRuntimeJournal::open_read_only(
            fixture.0.join("parent.db"),
            SessionId::new("parent").unwrap(),
        )
        .unwrap()
        .ledger()
        .to_vec()
    }

    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    runtime.set_permission_mode(SessionApproval::Full).unwrap();
    let parent_requests = Arc::new(AtomicU64::new(0));
    let child_requests = Arc::new(AtomicU64::new(0));
    let child_factories = Arc::new(AtomicU64::new(0));
    let factory_counter = Arc::clone(&child_factories);
    let child_counter = Arc::clone(&child_requests);
    let registry = Arc::new(ResearchRegistry::new(
        runtime.workspace_handle(),
        fixture.0.join("parent.research"),
        runtime.projection().session_id().clone(),
        fixture.descriptor(),
        WorkspaceInstructionPolicy::Disabled,
        move |_, _, _, _| {
            let invocation = factory_counter.fetch_add(1, Ordering::SeqCst);
            let answer = match invocation {
                0 => format!("A concluded north. {A_TAIL}"),
                1 => format!("B concluded south. {B_TAIL}"),
                _ => panic!("source reads must not create a child Provider"),
            };
            Ok(Box::new(ManyItems {
                items: vec![answer],
                requests: Arc::clone(&child_counter),
            }))
        },
    ));
    runtime.attach_research_registry(Arc::clone(&registry));

    run_owner_recorded(
        &mut runtime,
        vec![(RESEARCH_OPERATION, json!({"task":"Investigate A"}))],
        "Investigate the first question.",
        Arc::clone(&parent_requests),
    );
    let result_a = research_tool_result(&runtime);
    let source_a = result_a["result_source"].clone();
    let child_id = result_a["session_id"].as_str().unwrap().to_owned();
    run_owner_recorded(
        &mut runtime,
        vec![(
            RESEARCH_OPERATION,
            json!({"task":"Investigate B", "child_session_id":child_id}),
        )],
        "Continue with the second question.",
        Arc::clone(&parent_requests),
    );
    let result_b = research_tool_result(&runtime);
    let source_b = result_b["result_source"].clone();
    assert_eq!(result_b["session_id"], child_id);
    assert!(result_a["summary"].as_str().unwrap().contains(A_TAIL));
    assert!(result_b["summary"].as_str().unwrap().contains(B_TAIL));
    assert!(runtime.background_research_tasks().unwrap().is_empty());
    assert_eq!(source_a["effect_id"], source_b["effect_id"]);
    assert_ne!(source_a["attempt_id"], source_b["attempt_id"]);
    assert_eq!(child_requests.load(Ordering::SeqCst), 2);
    assert_eq!(child_factories.load(Ordering::SeqCst), 2);

    let view = runtime.product_view();
    let calls: Vec<_> = view
        .items
        .iter()
        .filter_map(|item| match &item.content {
            crate::ProductViewContent::Tool(tool) if tool.operation == RESEARCH_OPERATION => {
                Some(tool)
            }
            _ => None,
        })
        .collect();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].tool_call_id, calls[1].tool_call_id);
    assert_ne!(calls[0].turn_id, calls[1].turn_id);
    let call_id = calls[0].tool_call_id.as_str().to_owned();
    for (call, source) in calls.iter().zip([&source_a, &source_b]) {
        assert_eq!(json!(call.attempt_id), source["attempt_id"]);
        assert_eq!(json!(call.effects[0].effect_id), source["effect_id"]);
        assert!(matches!(
            &call.outcome,
            Some(CanonicalToolOutcome::Effect(effect)) if effect.outcome == EffectOutcome::Applied
        ));
    }
    let identities = calls
        .iter()
        .map(|call| {
            json!({
                "turn_id":call.turn_id,
                "attempt_id":call.attempt_id,
                "call_id":call.tool_call_id,
                "effect_id":call.effects[0].effect_id,
            })
        })
        .collect::<Vec<_>>();
    let original_ledger = parent_ledger(&fixture);
    let outcome_positions = [&source_a, &source_b].map(|source| {
        original_ledger
            .iter()
            .position(|entry| {
                matches!(entry,
                    SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                        attempt_id,
                        outcome: CanonicalToolOutcome::Effect(effect),
                        ..
                    } if attempt_id.as_str() == source["attempt_id"].as_str().unwrap()
                        && effect.effect_id.as_str() == source["effect_id"].as_str().unwrap()
                        && effect.outcome == EffectOutcome::Applied
                )
            })
            .unwrap()
    });
    let child_before = skill_transfer_child_journal(&fixture, &child_id)
        .ledger()
        .to_vec();
    assert_eq!(
        child_before
            .iter()
            .filter(|entry| matches!(entry, SemanticLedgerEntry::UserInputAccepted { .. }))
            .count(),
        2
    );
    for tail in [A_TAIL, B_TAIL] {
        assert!(child_before.iter().any(|entry| matches!(
            entry,
            SemanticLedgerEntry::FinalAssistantItemCommitted { text, .. } if text.contains(tail)
        )));
    }

    // Compaction retains the current completed Turn; move both research Turns into its prefix.
    short_turn(&mut runtime, "before", &parent_requests);
    let first_context = compact(&mut runtime, "first", &parent_requests);
    assert!(first_context.contains(A_TAIL) && first_context.contains(B_TAIL));
    let first_coverage = runtime.projection().compacted_ledger_entries();
    assert!(
        outcome_positions
            .iter()
            .all(|position| (*position as u64) < first_coverage)
    );
    short_turn(&mut runtime, "between", &parent_requests);
    compact(&mut runtime, "second", &parent_requests);
    let second_coverage = runtime.projection().compacted_ledger_entries();
    assert!(second_coverage > first_coverage);
    let summaries: Vec<_> = parent_ledger(&fixture)
        .into_iter()
        .filter_map(|entry| match entry {
            SemanticLedgerEntry::ContextSummaryCommitted { summary } => Some(summary),
            _ => None,
        })
        .collect();
    assert_eq!(summaries.len(), 2);
    for summary in &summaries {
        assert_eq!(summary.text(), SUMMARY);
        for omitted in [
            A_TAIL,
            B_TAIL,
            child_id.as_str(),
            call_id.as_str(),
            source_a["attempt_id"].as_str().unwrap(),
            source_b["attempt_id"].as_str().unwrap(),
            source_a["effect_id"].as_str().unwrap(),
        ] {
            assert!(!summary.text().contains(omitted));
        }
    }
    assert_eq!(summaries[0].covered_ledger_entries(), first_coverage);
    assert_eq!(summaries[1].covered_ledger_entries(), second_coverage);

    let counts_before_reopen = (
        parent_requests.load(Ordering::SeqCst),
        child_requests.load(Ordering::SeqCst),
        child_factories.load(Ordering::SeqCst),
    );
    drop(runtime);
    let mut runtime = fixture.runtime();
    runtime.set_permission_mode(SessionApproval::Full).unwrap();
    runtime.attach_research_registry(registry);
    assert_eq!(
        counts_before_reopen,
        (
            parent_requests.load(Ordering::SeqCst),
            child_requests.load(Ordering::SeqCst),
            child_factories.load(Ordering::SeqCst),
        )
    );
    assert_eq!(
        runtime.projection().compacted_ledger_entries(),
        second_coverage
    );

    let observed = Arc::new(Mutex::new(Vec::new()));
    let directories = Arc::new(Mutex::new(Vec::new()));
    let mut scan = ScanningParent {
        parent: Parent {
            inner: SkillTransferParent {
                inner: Script {
                    calls: VecDeque::from([(
                        crate::history::HISTORY_LIST_OPERATION,
                        json!({"limit":1,"kind":"research"}),
                    )]),
                    observed: Arc::clone(&observed),
                },
                mutation: None,
            },
            directory: Vec::new(),
            observed_directories: Arc::clone(&directories),
            requests: Arc::clone(&parent_requests),
        },
        pages: Vec::new(),
    };
    run_fixture_owner(
        &mut runtime,
        &mut scan,
        "Find the original source for the first conclusion.",
    );
    let requests = observed.lock().unwrap();
    let context = match &requests[0] {
        ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
            context
        }
        ProviderRequest::NativeContinuation { .. } => {
            panic!("this fixture expects compiled context")
        }
    };
    let context_text = format!("{:?}", context.fragments());
    assert!(
        context_text.contains("A concluded north") && context_text.contains("B concluded south")
    );
    assert!(!context_text.contains("result_source"));
    for omitted in [
        A_TAIL,
        B_TAIL,
        child_id.as_str(),
        call_id.as_str(),
        source_a["attempt_id"].as_str().unwrap(),
        source_b["attempt_id"].as_str().unwrap(),
        source_a["effect_id"].as_str().unwrap(),
    ] {
        assert!(
            !context_text.contains(omitted),
            "ordinary request exposed {omitted}"
        );
    }
    drop(requests);
    for directory in directories.lock().unwrap().iter() {
        let tool = directory
            .iter()
            .find(|tool| tool.name() == crate::history::HISTORY_LIST_OPERATION)
            .unwrap();
        assert_eq!(
            tool.input_schema()["properties"]["kind"]["enum"],
            json!([
                "user",
                "assistant",
                "approval",
                "verification",
                "process",
                "research",
                "question",
                "coding",
                "mcp",
                "file",
                "web"
            ])
        );
    }
    assert!(scan.pages.len() >= 2);
    assert!(scan.pages.last().unwrap()["next_before"].is_null());
    let output_pages = outputs(&runtime, crate::history::HISTORY_LIST_OPERATION);
    assert_eq!(output_pages.len(), scan.pages.len());
    for (output, page) in output_pages.iter().zip(&scan.pages) {
        assert_eq!(
            &serde_json::from_str::<serde_json::Value>(output).unwrap(),
            page
        );
        assert!(
            page["entries"]
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| entry["kind"] == "research")
        );
    }
    let entries: Vec<_> = scan
        .pages
        .iter()
        .flat_map(|page| page["entries"].as_array().unwrap())
        .collect();
    assert_eq!(entries.len(), 2);
    let discovered_a = entries
        .iter()
        .find(|entry| entry["preview"] == "Investigate A")
        .unwrap();
    let discovered_b = entries
        .iter()
        .find(|entry| entry["preview"] == "Investigate B")
        .unwrap();
    assert_ne!(discovered_a["source_id"], discovered_b["source_id"]);
    for (entry, original) in [(discovered_a, &source_a), (discovered_b, &source_b)] {
        assert_eq!(entry["attempt_id"], original["attempt_id"]);
        assert_eq!(entry["effect_id"], original["effect_id"]);
    }

    let before_read_ledger = parent_ledger(&fixture);
    assert!(before_read_ledger.starts_with(&original_ledger));
    let before_read_child = skill_transfer_child_journal(&fixture, &child_id)
        .ledger()
        .to_vec();
    assert_eq!(before_read_child, child_before);
    let counts_before_read = (
        parent_requests.load(Ordering::SeqCst),
        child_requests.load(Ordering::SeqCst),
        child_factories.load(Ordering::SeqCst),
    );
    assert_eq!(counts_before_read.1, 2);
    assert_eq!(counts_before_read.2, 2);
    // The locator comes only from the actual list result, not the fixture's private source.
    let history_intent = crate::history::test_intent(
        crate::history::HISTORY_READ_OPERATION,
        &json!({"ledger_index":discovered_a["ledger_index"],"source_id":discovered_a["source_id"],"max_bytes":8192}).to_string(),
        runtime.workspace_handle().binding().workspace_id(),
    );
    let record_page = runtime
        .history_read_result(&history_intent)
        .unwrap()
        .unwrap();
    assert_eq!(record_page.outcome(), EffectOutcome::Applied);
    let record_page: serde_json::Value =
        serde_json::from_str(record_page.result().content().as_str()).unwrap();
    assert_eq!(record_page["eof"], true);
    let record: serde_json::Value =
        serde_json::from_str(record_page["text"].as_str().unwrap()).unwrap();
    assert_eq!(record["task"], "Investigate A");
    assert_eq!(record["attempt_id"], discovered_a["attempt_id"]);
    assert_eq!(record["effect_id"], discovered_a["effect_id"]);
    assert!(record.get("result").is_none() && record.get("root_grant").is_none());
    let read = direct_read(&runtime, &record, 0);
    assert_eq!(read.outcome(), EffectOutcome::Applied);
    let (header, answer) = page(read.result().content().as_str());
    assert_eq!(header["source_attempt_id"], source_a["attempt_id"]);
    assert_eq!(header["source_effect_id"], source_a["effect_id"]);
    assert_eq!(header["child_session_id"], child_id);
    assert!(header["eof"].as_bool().unwrap());
    assert!(answer.contains(A_TAIL) && !answer.contains(B_TAIL));
    assert_eq!(parent_ledger(&fixture), before_read_ledger);
    assert_eq!(
        skill_transfer_child_journal(&fixture, &child_id).ledger(),
        before_read_child.as_slice()
    );
    assert_eq!(
        counts_before_read,
        (
            parent_requests.load(Ordering::SeqCst),
            child_requests.load(Ordering::SeqCst),
            child_factories.load(Ordering::SeqCst),
        )
    );
    println!(
        "{}",
        json!({
            "control":"a06_2_history_research_discovery",
            "child_session_id":child_id,
            "calls":identities,
            "outcome_positions":outcome_positions,
            "compaction_coverage":[first_coverage,second_coverage],
            "summary_retained_conclusions":true,
            "summary_omitted_sources":true,
            "list_discovered_original_research":true,
            "list_pages":scan.pages.len(),
            "original_a_available":true,
            "reopen_new_requests":0,
            "requests":{"parent":counts_before_read.0,"child":counts_before_read.1},
            "child_provider_factories":counts_before_read.2,
            "child_turns":2,
            "read_new_requests":0,
            "parent_ledger_unchanged_by_read":true
        })
    );
}

#[test]
fn research_original_answer_pages_survive_continuation_and_reopen() {
    use codepursuit_storage::SessionCollaborationMode;

    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    runtime
        .set_collaboration_mode(SessionCollaborationMode::Plan, None)
        .unwrap();
    let first = format!("{}原文甲", "界😀".repeat(1700));
    let last = "第二条消息🌍ORIGINAL_TAIL".to_owned();
    let original = format!("{first}\n\n{last}");
    let factories = Arc::new(AtomicU64::new(0));
    let child_requests = Arc::new(AtomicU64::new(0));
    let factory_counter = Arc::clone(&factories);
    let child_counter = Arc::clone(&child_requests);
    let first_item = first.clone();
    let last_item = last.clone();
    let registry = Arc::new(ResearchRegistry::new(
        runtime.workspace_handle(),
        fixture.0.join("parent.db.research-data"),
        runtime.projection().session_id().clone(),
        fixture.descriptor(),
        WorkspaceInstructionPolicy::Disabled,
        move |_, _, _, _| {
            let invocation = factory_counter.fetch_add(1, Ordering::SeqCst);
            assert!(invocation < 2, "reading must not create a child Provider");
            Ok(Box::new(ManyItems {
                items: if invocation == 0 {
                    vec![first_item.clone(), "  \n".to_owned(), last_item.clone()]
                } else {
                    vec!["续作B🌱".to_owned()]
                },
                requests: Arc::clone(&child_counter),
            }))
        },
    ));
    runtime.attach_research_registry(Arc::clone(&registry));
    let directories = run_owner(
        &mut runtime,
        vec![(RESEARCH_OPERATION, json!({"task":"original"}))],
    );
    let tool = directories[0]
        .iter()
        .find(|tool| tool.name() == RESEARCH_RESULT_READ_OPERATION)
        .unwrap();
    assert_eq!(
        tool.input_schema()["properties"]["byte_count"]["minimum"],
        4
    );
    assert_eq!(
        tool.input_schema()["properties"]["byte_count"]["maximum"],
        49152
    );
    assert_eq!(
        tool.input_schema()["properties"]["byte_count"]["default"],
        49152
    );
    let source_a = research_tool_result(&runtime)["result_source"].clone();
    let child_id = research_tool_result(&runtime)["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(source_a["attempt_id"].is_string());
    assert!(source_a["effect_id"].is_string());
    // A first foreground launch has no child ID in its input. Deletion must
    // already see the child before a continuation supplies that ID.
    let children =
        SqliteRuntimeJournal::current_child_references(fixture.0.join("parent.db")).unwrap();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].child_session_id.as_str(), child_id);

    let mut offsets = Vec::new();
    let mut offset = 0;
    while offset < original.len() {
        offsets.push(offset);
        offset = original.floor_char_boundary((offset + 4096).min(original.len()));
    }
    assert!(offsets.len() > 2);
    let calls = offsets
        .iter()
        .map(|offset| {
            (
                RESEARCH_RESULT_READ_OPERATION,
                json!({
                    "attempt_id":source_a["attempt_id"],"effect_id":source_a["effect_id"],
                    "byte_offset":offset,"byte_count":4096
                }),
            )
        })
        .collect();
    run_owner(&mut runtime, calls);
    let pages = outputs(&runtime, RESEARCH_RESULT_READ_OPERATION);
    assert_eq!(pages.len(), offsets.len());
    let mut combined = String::new();
    for (index, output) in pages.iter().enumerate() {
        let (header, text) = page(output);
        assert_eq!(header["source_parent_session_id"], "parent");
        assert_eq!(header["source_attempt_id"], source_a["attempt_id"]);
        assert_eq!(header["source_effect_id"], source_a["effect_id"]);
        assert_eq!(header["child_session_id"], child_id);
        assert_eq!(header["byte_offset"], offsets[index]);
        assert_eq!(header["returned_bytes"], text.len());
        assert_eq!(header["size_bytes"], original.len());
        assert_eq!(header["eof"], index + 1 == pages.len());
        if index + 1 < pages.len() {
            assert_eq!(header["next_byte"], offsets[index + 1]);
        } else {
            assert!(header["next_byte"].is_null());
        }
        combined.push_str(text);
    }
    assert_eq!(combined, original);
    assert_eq!(child_requests.load(Ordering::SeqCst), 1);
    let wrong_operation = {
        let view = runtime.product_view();
        let read = view
            .items
            .iter()
            .find_map(|item| match &item.content {
                crate::ProductViewContent::Tool(tool)
                    if tool.operation == RESEARCH_RESULT_READ_OPERATION =>
                {
                    Some(tool)
                }
                _ => None,
            })
            .unwrap();
        json!({"attempt_id":read.attempt_id,"effect_id":read.effects[0].effect_id})
    };
    assert_eq!(
        direct_read(&runtime, &wrong_operation, 0).outcome(),
        EffectOutcome::Failed
    );

    run_owner(
        &mut runtime,
        vec![
            (
                RESEARCH_OPERATION,
                json!({"task":"follow up", "child_session_id":child_id, "background":true}),
            ),
            (RESEARCH_WAIT_OPERATION, json!({})),
        ],
    );
    let launch: serde_json::Value =
        serde_json::from_str(outputs(&runtime, RESEARCH_OPERATION).last().unwrap()).unwrap();
    let wait: serde_json::Value =
        serde_json::from_str(outputs(&runtime, RESEARCH_WAIT_OPERATION).last().unwrap()).unwrap();
    assert_eq!(wait["state"], "completed");
    let source_b = wait["result_source"].clone();
    let task = runtime
        .background_research_task(launch["task_id"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        source_b,
        json!({"attempt_id":task.attempt_id,"effect_id":task.effect_id})
    );
    for state in [
        codepursuit_storage::BackgroundResearchTaskState::Running,
        codepursuit_storage::BackgroundResearchTaskState::Failed,
        codepursuit_storage::BackgroundResearchTaskState::Cancelled,
        codepursuit_storage::BackgroundResearchTaskState::TimedOut,
        codepursuit_storage::BackgroundResearchTaskState::OutcomeUnknown,
    ] {
        let mut unavailable = task.clone();
        unavailable.state = state;
        assert!(
            research_status_payload(&unavailable)
                .get("result_source")
                .is_none()
        );
    }
    assert_eq!(source_a["effect_id"], source_b["effect_id"]);
    assert_ne!(source_a["attempt_id"], source_b["attempt_id"]);
    let previous_count = pages.len();
    run_owner(
        &mut runtime,
        vec![
            (
                RESEARCH_RESULT_READ_OPERATION,
                json!({"attempt_id":source_a["attempt_id"],"effect_id":source_a["effect_id"],"byte_offset":offsets.last().unwrap(),"byte_count":4096}),
            ),
            (
                RESEARCH_RESULT_READ_OPERATION,
                json!({"attempt_id":source_b["attempt_id"],"effect_id":source_b["effect_id"]}),
            ),
            (
                RESEARCH_STATUS_OPERATION,
                json!({"task_id":launch["task_id"]}),
            ),
        ],
    );
    let after = outputs(&runtime, RESEARCH_RESULT_READ_OPERATION);
    assert_eq!(
        page(&after[previous_count]).1,
        &original[*offsets.last().unwrap()..]
    );
    assert_eq!(page(&after[previous_count + 1]).1, "续作B🌱");
    let status: serde_json::Value =
        serde_json::from_str(outputs(&runtime, RESEARCH_STATUS_OPERATION).last().unwrap()).unwrap();
    assert_eq!(status["state"], "completed");
    assert_eq!(status["result_source"], source_b);
    assert_eq!(factories.load(Ordering::SeqCst), 2);
    assert_eq!(child_requests.load(Ordering::SeqCst), 2);

    let original_session = runtime.projection().session_id().clone();
    let descriptor = runtime.current_descriptor().clone();
    let workspace = runtime.workspace_handle();
    drop(runtime);

    let config_path = fixture.0.join("research-backup-config.json");
    let config = json!({
        "schema_version": 2,
        "database_path": fixture.0.join("parent.db"),
        "workspace_root": fixture.0.join("workspace"),
        "session_id": original_session,
        "workspace_id": "research-workspace",
        "provider": {
            "kind": "openai",
            "origin": "https://provider.invalid",
            "base_path": "/v1",
            "destination_fingerprint": "research-reader-backup",
            "api_revision": "2026-08-24",
            "model": "research-reader-backup",
            "transport_options_fingerprint": "research-reader-backup",
            "credential_env": "CODEPURSUIT_RESEARCH_BACKUP_CREDENTIAL_MUST_NOT_BE_READ"
        },
        "builtin_policy": "coding",
        "approval_policy": "deny",
        "instruction_policy": "disabled",
        "egress": {"expires_at_unix_ms": u64::MAX}
    });
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let backup = fixture.0.join("native-backup");
    let backup_report = crate::backup_data(&config_path, &backup).unwrap();
    assert_eq!(backup_report.databases, 2);
    let restored = fixture.0.join("native-restore");
    let restore_report = crate::restore_data(&backup, &restored).unwrap();
    assert_eq!(restore_report.databases, 2);
    let restored_database = restored.join("data/parent.db");
    let child = SessionId::new(child_id.clone()).unwrap();
    let restored_child_database = restored
        .join("data/parent.db.research-data")
        .join(format!("{}.db", research_child_identity_from_id(&child)));
    assert!(restored_child_database.is_file());
    let mut restored_runtime = SessionRuntime::open_in_workspace(
        &restored_database,
        Arc::clone(&workspace),
        original_session.clone(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    restored_runtime.attach_research_registry(Arc::new(ResearchRegistry::new(
        Arc::clone(&workspace),
        restored.join("data/parent.db.research-data"),
        original_session.clone(),
        descriptor.clone(),
        WorkspaceInstructionPolicy::Disabled,
        |_, _, _, _| panic!("restored answer reads must not create a child Provider"),
    )));
    let mut reopened = SessionRuntime::open_in_workspace(
        &fixture.0.join("parent.db"),
        workspace,
        original_session.clone(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    reopened.attach_research_registry(registry);
    let read = direct_read(&reopened, &source_a, 0);
    assert_eq!(read.outcome(), EffectOutcome::Applied);
    assert_eq!(
        page(read.result().content().as_str()).1,
        &original[..offsets[1]]
    );
    assert_eq!(factories.load(Ordering::SeqCst), 2);
    assert_eq!(child_requests.load(Ordering::SeqCst), 2);
    assert_eq!(
        direct_read(&reopened, &source_a, 1).outcome(),
        EffectOutcome::Failed
    );
    assert_eq!(
        direct_read(&reopened, &source_a, original.len() as u64 + 1).outcome(),
        EffectOutcome::Failed
    );
    let wrong = json!({"attempt_id":"wrong-attempt", "effect_id":source_a["effect_id"]});
    assert_eq!(
        direct_read(&reopened, &wrong, 0).outcome(),
        EffectOutcome::Failed
    );
    reopened.fork_current().unwrap();
    let fork_session = reopened.projection().session_id().clone();
    assert_eq!(
        direct_read(&reopened, &source_a, 0).outcome(),
        EffectOutcome::Failed
    );
    reopened.new_session().unwrap();
    let independent_session = reopened.projection().session_id().clone();
    assert_eq!(
        direct_read(&reopened, &source_a, 0).outcome(),
        EffectOutcome::Failed
    );
    reopened = reopened.prepare_session(original_session.clone()).unwrap();
    assert_eq!(
        direct_read(&reopened, &source_a, 0).outcome(),
        EffectOutcome::Applied
    );
    let child_database = fixture
        .0
        .join("parent.db.research-data")
        .join(format!("{}.db", research_child_identity_from_id(&child)));
    let unavailable_child = child_database.with_extension("temporarily-unavailable");
    std::fs::rename(&child_database, &unavailable_child).unwrap();
    let missing = direct_read(&reopened, &source_a, 0);
    assert_eq!(missing.outcome(), EffectOutcome::Failed);
    assert!(missing.result().content().as_str().contains("unavailable"));
    assert!(!child_database.exists());
    std::fs::rename(&unavailable_child, &child_database).unwrap();

    let stale_registry = reopened.research_registry_handle().unwrap();
    let stale_arguments: ResearchResultRead = serde_json::from_value(json!({
        "attempt_id":source_a["attempt_id"], "effect_id":source_a["effect_id"]
    }))
    .unwrap();
    let stale_intent = stale_registry
        .result_read_intent(
            ToolCallId::new("deleted-original-read").unwrap(),
            &stale_arguments,
        )
        .unwrap();
    drop(reopened);
    let preview = crate::delete_sessions(
        &config_path,
        crate::SessionDeleteRequest::Preview {
            session_id: original_session.clone(),
        },
    )
    .unwrap();
    assert_eq!(preview.status, crate::SessionDeleteStatus::Preview);
    assert!(
        preview
            .selected_session_ids
            .contains(&original_session.as_str().to_owned())
    );
    assert!(
        preview
            .selected_session_ids
            .contains(&fork_session.as_str().to_owned())
    );
    assert!(
        !preview
            .selected_session_ids
            .contains(&independent_session.as_str().to_owned())
    );
    assert!(preview.child_research_ids.contains(&child_id));
    let deleted = crate::delete_sessions(
        &config_path,
        crate::SessionDeleteRequest::Apply {
            session_id: original_session,
            confirm_scope: preview.scope_token.unwrap(),
            discard_unresolved: false,
        },
    )
    .unwrap();
    assert_eq!(deleted.status, crate::SessionDeleteStatus::Deleted);
    assert!(deleted.child_research_ids.contains(&child_id));
    assert!(!child_database.exists());
    let deleted_read = stale_registry.execute_result_read(&stale_intent).unwrap();
    assert_eq!(deleted_read.outcome(), EffectOutcome::Failed);
    assert!(
        deleted_read
            .result()
            .content()
            .as_str()
            .contains("unavailable")
    );

    let mut restored_answer = String::new();
    for offset in &offsets {
        let read = direct_read(&restored_runtime, &source_a, *offset as u64);
        assert_eq!(read.outcome(), EffectOutcome::Applied);
        let (header, text) = page(read.result().content().as_str());
        assert_eq!(header["source_attempt_id"], source_a["attempt_id"]);
        assert_eq!(header["source_effect_id"], source_a["effect_id"]);
        assert_eq!(header["child_session_id"], child_id);
        restored_answer.push_str(text);
    }
    assert_eq!(restored_answer, original);
    let restored_b = direct_read(&restored_runtime, &source_b, 0);
    assert_eq!(restored_b.outcome(), EffectOutcome::Applied);
    assert_eq!(page(restored_b.result().content().as_str()).1, "续作B🌱");
    assert_eq!(factories.load(Ordering::SeqCst), 2);
    assert_eq!(child_requests.load(Ordering::SeqCst), 2);
}

#[test]
fn research_result_page_boundaries_and_budget() {
    let arguments: ResearchResultRead = serde_json::from_value(json!({
        "attempt_id":"attempt", "effect_id":"effect", "byte_count":4
    }))
    .unwrap();
    let parent = SessionId::new("parent").unwrap();
    let turn = TurnId::new("turn").unwrap();
    let child = SessionId::new("child").unwrap();
    let attempt = ModelAttemptId::new("final").unwrap();
    let render = |arguments: &ResearchResultRead, text: &str, digest: &str| {
        render_research_result_page(
            &parent,
            &turn,
            arguments,
            digest,
            "invocation",
            &child,
            &turn,
            &attempt,
            text,
        )
    };
    let text = "😀界Z";
    let output = render(&arguments, text, "sha256:fixture").unwrap();
    let (header, first) = output
        .split_once("\n\n--- original untrusted research answer ---\n")
        .unwrap();
    let header: serde_json::Value = serde_json::from_str(header).unwrap();
    assert_eq!(first, "😀");
    assert_eq!(header["next_byte"], 4);
    assert_eq!(header["returned_bytes"], 4);
    let next = ResearchResultRead {
        byte_offset: 4,
        ..arguments
    };
    let output = render(&next, text, "sha256:fixture").unwrap();
    let (header, rest) = output
        .split_once("\n\n--- original untrusted research answer ---\n")
        .unwrap();
    assert_eq!(rest, "界Z");
    assert!(serde_json::from_str::<serde_json::Value>(header).unwrap()["next_byte"].is_null());
    let middle = ResearchResultRead {
        byte_offset: 1,
        ..next
    };
    assert!(
        render(&middle, text, "sha256:fixture")
            .unwrap_err()
            .contains("UTF-8")
    );
    let beyond = ResearchResultRead {
        byte_offset: 99,
        ..middle
    };
    assert!(
        render(&beyond, text, "sha256:fixture")
            .unwrap_err()
            .contains("exceeds")
    );
    let large = ResearchResultRead {
        byte_offset: 0,
        byte_count: MAX_RESEARCH_RESULT_READ_BYTES,
        ..beyond
    };
    let output = render(&large, &"界".repeat(20_000), &"a".repeat(30_000)).unwrap();
    assert!(output.len() <= MAX_TOOL_RESULT_BYTES);
    let (header, body) = output
        .split_once("\n\n--- original untrusted research answer ---\n")
        .unwrap();
    let header: serde_json::Value = serde_json::from_str(header).unwrap();
    assert_eq!(header["returned_bytes"], body.len());
    assert_eq!(header["next_byte"], body.len());
}

#[test]
fn research_result_pending_and_failed_are_unavailable() {
    struct GatedChild {
        inner: Script,
        gate: Arc<(Mutex<bool>, Condvar)>,
    }

    impl ProviderPort for GatedChild {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let (lock, signal) = &*self.gate;
            let ready = lock.lock().unwrap();
            let (ready, timeout) = signal
                .wait_timeout_while(ready, Duration::from_secs(10), |ready| !*ready)
                .unwrap();
            assert!(
                *ready && !timeout.timed_out(),
                "parent did not release the child"
            );
            self.inner.send(request)
        }

        fn cancel(
            &mut self,
            attempt: &ModelAttemptId,
        ) -> Result<codepursuit_core::ProviderCancellationOutcome, RuntimePortError> {
            self.inner.cancel(attempt)
        }
    }

    impl CancellableProviderPort for GatedChild {
        type Cancellation = ProcessCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            self.inner.prepare_dispatch()
        }
    }

    struct PendingParent {
        inner: Script,
        original_attempt: Option<ModelAttemptId>,
        gate: Arc<(Mutex<bool>, Condvar)>,
        directory: Vec<codepursuit_providers::ProviderToolDefinition>,
        observed_directories: Vec<Vec<codepursuit_providers::ProviderToolDefinition>>,
    }

    impl ProviderPort for PendingParent {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            self.observed_directories.push(self.directory.clone());
            let operation = self.inner.calls.front().map(|(operation, _)| *operation);
            if operation == Some(RESEARCH_OPERATION) {
                self.original_attempt = Some(request.attempt_id().clone());
            }
            if matches!(
                operation,
                Some(RESEARCH_STATUS_OPERATION | RESEARCH_WAIT_OPERATION)
            ) {
                let task_id = research_outputs(&request)
                    .iter()
                    .rev()
                    .filter_map(|output| serde_json::from_str::<serde_json::Value>(output).ok())
                    .find_map(|value| value["task_id"].as_str().map(str::to_owned))
                    .expect("the original background launch was accepted");
                self.inner.calls.front_mut().unwrap().1 =
                    if operation == Some(RESEARCH_WAIT_OPERATION) {
                        let (lock, signal) = &*self.gate;
                        *lock.lock().unwrap() = true;
                        signal.notify_all();
                        json!({"task_id":task_id,"timeout_ms":10000})
                    } else {
                        json!({"task_id":task_id})
                    };
            }
            if operation == Some(RESEARCH_RESULT_READ_OPERATION) {
                self.inner.calls.front_mut().unwrap().1 = json!({
                    "attempt_id":self.original_attempt.as_ref().unwrap(),
                    "effect_id":"research-effect:same-provider-call"
                });
            }
            self.inner.send(request)
        }

        fn cancel(
            &mut self,
            attempt: &ModelAttemptId,
        ) -> Result<codepursuit_core::ProviderCancellationOutcome, RuntimePortError> {
            self.inner.cancel(attempt)
        }
    }

    impl CancellableProviderPort for PendingParent {
        type Cancellation = ProcessCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            self.inner.prepare_dispatch()
        }

        fn set_tool_directory(
            &mut self,
            tools: Vec<codepursuit_providers::ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            self.directory = tools;
            Ok(())
        }
    }

    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let child_gate = Arc::clone(&gate);
    let factories = Arc::new(AtomicU64::new(0));
    let factory_calls = Arc::clone(&factories);
    let child_requests = Arc::new(Mutex::new(Vec::new()));
    let child_seen = Arc::clone(&child_requests);
    runtime.attach_research_registry(Arc::new(ResearchRegistry::new(
        runtime.workspace_handle(),
        fixture.0.join("parent.research"),
        runtime.projection().session_id().clone(),
        fixture.descriptor(),
        WorkspaceInstructionPolicy::Disabled,
        move |_, _, _, _| {
            factory_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(GatedChild {
                inner: Script {
                    calls: VecDeque::new(),
                    observed: Arc::clone(&child_seen),
                },
                gate: Arc::clone(&child_gate),
            }))
        },
    )));
    let mut parent = PendingParent {
        inner: Script {
            calls: VecDeque::from([
                (
                    RESEARCH_OPERATION,
                    json!({"task":"pending", "background":true}),
                ),
                (RESEARCH_STATUS_OPERATION, json!({})),
                (RESEARCH_RESULT_READ_OPERATION, json!({})),
                (RESEARCH_WAIT_OPERATION, json!({})),
            ]),
            observed: Arc::new(Mutex::new(Vec::new())),
        },
        original_attempt: None,
        gate: Arc::clone(&gate),
        directory: Vec::new(),
        observed_directories: Vec::new(),
    };
    parent
        .set_tool_directory(
            crate::product::session_tool_directory(&runtime, runtime.collaboration_mode()).unwrap(),
        )
        .unwrap();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut runtime,
        &mut parent,
        Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &mut diagnostics,
        CliOptions {
            prompt: Some("Inspect the pending research result.".to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(
        exit,
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(&diagnostics)
    );
    let view = runtime.product_view();
    let tool = |operation: &str| {
        view.items
            .iter()
            .find_map(|item| match &item.content {
                crate::ProductViewContent::Tool(tool) if tool.operation == operation => Some(tool),
                _ => None,
            })
            .expect("the parent recorded the tool")
    };
    let effect = |operation: &str| match &tool(operation).outcome {
        Some(CanonicalToolOutcome::Effect(effect)) => effect,
        _ => panic!("the parent tool did not settle"),
    };
    let launch: serde_json::Value = serde_json::from_str(
        effect(RESEARCH_OPERATION)
            .result
            .as_ref()
            .unwrap()
            .content()
            .as_str(),
    )
    .unwrap();
    assert_eq!(launch["state"], "accepted");
    assert!(launch.get("result_source").is_none());
    let status: serde_json::Value = serde_json::from_str(
        effect(RESEARCH_STATUS_OPERATION)
            .result
            .as_ref()
            .unwrap()
            .content()
            .as_str(),
    )
    .unwrap();
    assert_eq!(status["state"], "running");
    assert!(status.get("result_source").is_none());
    let read = effect(RESEARCH_RESULT_READ_OPERATION);
    assert_eq!(read.outcome, EffectOutcome::Failed);
    assert!(
        read.result
            .as_ref()
            .unwrap()
            .content()
            .as_str()
            .contains("background research task")
    );
    let wait: serde_json::Value = serde_json::from_str(
        effect(RESEARCH_WAIT_OPERATION)
            .result
            .as_ref()
            .unwrap()
            .content()
            .as_str(),
    )
    .unwrap();
    assert_eq!(wait["state"], "completed");
    assert_eq!(
        wait["result_source"]["attempt_id"],
        parent.original_attempt.as_ref().unwrap().as_str()
    );
    assert_eq!(
        wait["result_source"]["effect_id"],
        "research-effect:same-provider-call"
    );
    assert_eq!(factories.load(Ordering::SeqCst), 1);
    assert_eq!(child_requests.lock().unwrap().len(), 1);
    assert!(!parent.observed_directories.is_empty());
    assert!(parent.observed_directories.iter().all(|directory| {
        directory
            .iter()
            .any(|tool| tool.name() == RESEARCH_RESULT_READ_OPERATION)
    }));

    let failed_fixture = Fixture::new();
    let mut failed_runtime = failed_fixture.runtime();
    let failed_factories = Arc::new(AtomicU64::new(0));
    let failed_seen = Arc::clone(&failed_factories);
    failed_runtime.attach_research_registry(Arc::new(ResearchRegistry::new(
        failed_runtime.workspace_handle(),
        failed_fixture.0.join("parent.research"),
        failed_runtime.projection().session_id().clone(),
        failed_fixture.descriptor(),
        WorkspaceInstructionPolicy::Disabled,
        move |_, _, _, _| {
            failed_seen.fetch_add(1, Ordering::SeqCst);
            Err(RuntimePortError::new("intentional provider setup failure"))
        },
    )));
    skill_transfer_turn(
        &mut failed_runtime,
        "Trigger a failed investigation.",
        Some(json!({"task":"fail"})),
    );
    let failed_view = failed_runtime.product_view();
    let failed_tool = failed_view
        .items
        .iter()
        .find_map(|item| match &item.content {
            crate::ProductViewContent::Tool(tool) if tool.operation == RESEARCH_OPERATION => {
                Some(tool)
            }
            _ => None,
        })
        .unwrap();
    let Some(CanonicalToolOutcome::Effect(failed_effect)) = &failed_tool.outcome else {
        panic!("failed research did not settle")
    };
    assert_eq!(failed_effect.outcome, EffectOutcome::Failed);
    assert!(
        !failed_effect
            .result
            .as_ref()
            .unwrap()
            .content()
            .as_str()
            .contains("result_source")
    );
    let read_args = ResearchResultRead {
        attempt_id: failed_tool.attempt_id.clone(),
        effect_id: failed_effect.effect_id.clone(),
        byte_offset: 0,
        byte_count: MAX_RESEARCH_RESULT_READ_BYTES,
    };
    let registry = failed_runtime.research_registry_handle().unwrap();
    let intent = registry
        .result_read_intent(ToolCallId::new("read-failed-source").unwrap(), &read_args)
        .unwrap();
    let result = registry.execute_result_read(&intent).unwrap();
    assert_eq!(result.outcome(), EffectOutcome::Failed);
    assert!(result.result().content().as_str().contains("Failed"));
    assert_eq!(failed_factories.load(Ordering::SeqCst), 1);
}

struct BackgroundParent {
    child_started: std::sync::mpsc::Receiver<()>,
    observed: Arc<Mutex<Vec<ProviderRequest>>>,
    launched: bool,
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
enum BackgroundOwnerInput {
    Start,
    Interrupt,
}

#[cfg(target_os = "linux")]
struct BackgroundOwnerAdapter {
    problems: Vec<String>,
    interrupt_handled: bool,
    sender: std::sync::mpsc::SyncSender<crate::owner::OwnerEvent<BackgroundOwnerInput>>,
    event_when_started: Option<crate::owner::OwnerEvent<BackgroundOwnerInput>>,
    unexpected_start: Option<std::sync::mpsc::Receiver<()>>,
    block_terminal_path: Option<PathBuf>,
    terminal_write_lock: Option<rusqlite::Connection>,
}

#[cfg(target_os = "linux")]
impl crate::owner::OwnerAdapter for BackgroundOwnerAdapter {
    type Input = BackgroundOwnerInput;
    type Metadata = ();

    fn initial_state(
        &mut self,
        _runtime: &SessionRuntime,
    ) -> std::io::Result<crate::owner::OwnerControl> {
        Ok(crate::owner::OwnerControl::Continue)
    }

    fn input_closed(&mut self, _runtime: &SessionRuntime) -> std::io::Result<()> {
        Ok(())
    }

    fn action(
        &mut self,
        input: Self::Input,
        runtime: &mut SessionRuntime,
    ) -> std::io::Result<crate::owner::OwnerAction<Self::Metadata>> {
        let revision = runtime.projection().revision();
        let command = match input {
            BackgroundOwnerInput::Start => crate::interface::RuntimeCommand::StartTurn {
                command_id: codepursuit_protocol::CommandId::new("owner-gated-start").unwrap(),
                expected_revision: revision,
                turn_id: TurnId::new("owner-gated-turn").unwrap(),
                input: "Continue the earlier investigation in the background".to_owned(),
                attachments: Vec::new(),
            },
            BackgroundOwnerInput::Interrupt => {
                self.interrupt_handled = true;
                crate::interface::RuntimeCommand::Interrupt {
                    command_id: codepursuit_protocol::CommandId::new("owner-gated-interrupt")
                        .unwrap(),
                    expected_revision: revision,
                }
            }
        };
        Ok(crate::owner::OwnerAction::Command {
            command,
            cursor: runtime.cursor(),
            metadata: (),
        })
    }

    fn accepted(&mut self, _: &Self::Metadata) -> std::io::Result<()> {
        Ok(())
    }

    fn state_changed(
        &mut self,
        runtime: &SessionRuntime,
        _: codepursuit_protocol::EventSequence,
    ) -> std::io::Result<crate::owner::OwnerControl> {
        if runtime
            .projection()
            .current_turn()
            .filter(|turn| turn.id().as_str() == "owner-gated-turn")
            .and_then(|turn| turn.attempts().last())
            .and_then(|attempt| {
                attempt
                    .tool_calls()
                    .iter()
                    .find(|call| call.tool_call_id().as_str() == "same-provider-call")
            })
            .is_some_and(|call| {
                call.intent()
                    .is_some_and(|intent| intent.normalized_operation() == RESEARCH_OPERATION)
                    && call.effect().is_some_and(|effect| {
                        effect.phase() == codepursuit_core::ToolEffectPhase::Started
                    })
            })
            && let Some(event) = self.event_when_started.take()
        {
            self.sender
                .send(event)
                .map_err(|_| std::io::Error::other("test owner channel closed"))?;
        }
        if !self.interrupt_handled
            && self.unexpected_start.is_some()
            && runtime.research_registry_handle().is_some_and(|registry| {
                registry.task_registry().durable_tasks().iter().any(|task| {
                    task.state == codepursuit_storage::BackgroundResearchTaskState::Running
                })
            })
        {
            self.unexpected_start
                .take()
                .unwrap()
                .recv_timeout(Duration::from_secs(3))
                .map_err(|error| std::io::Error::other(error.to_string()))?;
        }
        if self.interrupt_handled
            && runtime.projection().current_turn().is_some_and(|turn| {
                turn.lifecycle() == codepursuit_core::TurnLifecycle::Interrupting
            })
            && let Some(path) = self.block_terminal_path.take()
        {
            let connection = rusqlite::Connection::open(path).map_err(std::io::Error::other)?;
            connection
                .execute_batch("BEGIN IMMEDIATE")
                .map_err(std::io::Error::other)?;
            self.terminal_write_lock = Some(connection);
        }
        Ok(
            if runtime
                .projection()
                .current_turn()
                .and_then(|turn| turn.terminal())
                .is_some()
            {
                crate::owner::OwnerControl::Exit
            } else {
                crate::owner::OwnerControl::Continue
            },
        )
    }

    fn problem(
        &mut self,
        _: &mut SessionRuntime,
        problem: &crate::interface::InterfaceProblem,
    ) -> std::io::Result<()> {
        self.problems.push(problem.message.clone());
        Ok(())
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
enum BackgroundOwnerGateScenario {
    Interrupt,
    TerminalBusy,
    PreparationFailed,
    InputErrorPreparation,
    InputErrorAdmission,
    InputErrorPrepared,
}

#[cfg(target_os = "linux")]
fn owner_event_while_preparing(scenario: BackgroundOwnerGateScenario) {
    let block_terminal = matches!(scenario, BackgroundOwnerGateScenario::TerminalBusy);
    let fail_prepare = matches!(
        scenario,
        BackgroundOwnerGateScenario::PreparationFailed
            | BackgroundOwnerGateScenario::InputErrorPreparation
    );
    let fail_admission = matches!(scenario, BackgroundOwnerGateScenario::InputErrorAdmission);
    let input_error = matches!(
        scenario,
        BackgroundOwnerGateScenario::InputErrorPreparation
            | BackgroundOwnerGateScenario::InputErrorAdmission
            | BackgroundOwnerGateScenario::InputErrorPrepared
    );
    use std::os::unix::fs::MetadataExt;
    use std::sync::mpsc;

    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let child_observed = Arc::clone(&observed);
    let factories = Arc::new(AtomicU64::new(0));
    let child_factories = Arc::clone(&factories);
    let (unexpected_sender, unexpected_receiver) = mpsc::channel();
    let registry = Arc::new(ResearchRegistry::new(
        runtime.workspace_handle(),
        fixture.0.join("parent.research"),
        runtime.projection().session_id().clone(),
        fixture.descriptor(),
        WorkspaceInstructionPolicy::Disabled,
        move |_, _, _, _| {
            if child_factories.fetch_add(1, Ordering::SeqCst) > 0 {
                let _ = unexpected_sender.send(());
            }
            Ok(Box::new(Script {
                calls: VecDeque::new(),
                observed: Arc::clone(&child_observed),
            }))
        },
    ));
    runtime.attach_research_registry(Arc::clone(&registry));
    let first = registry
        .intent(
            ToolCallId::new("owner-gate-first").unwrap(),
            "Complete the original investigation",
            false,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let result = registry
        .execute(
            &first,
            &ModelAttemptId::new("owner-gate-first-attempt").unwrap(),
            ProcessCancellation::default(),
            Arc::new(|_| {}),
            None,
        )
        .unwrap();
    assert_eq!(result.outcome(), EffectOutcome::Applied);
    assert_eq!(observed.lock().unwrap().len(), 1);
    let payload: serde_json::Value =
        serde_json::from_str(result.result().content().as_str()).unwrap();
    let child = SessionId::new(payload["session_id"].as_str().unwrap()).unwrap();
    let child_db = fixture
        .0
        .join("parent.research")
        .join(format!("{}.db", research_child_identity_from_id(&child)));
    let descriptor =
        SqliteRuntimeJournal::read_session_descriptor(&child_db, child.clone()).unwrap();
    let old_turn = SqliteRuntimeJournal::open_read_only(&child_db, child.clone())
        .unwrap()
        .projection()
        .current_turn()
        .unwrap()
        .id()
        .clone();
    let held_child = fail_prepare.then(|| {
        SessionRuntime::open_in_workspace(
            &child_db,
            runtime.workspace_handle(),
            child.clone(),
            &descriptor,
            BuiltinToolPolicy::Research,
            SessionApproval::AllowOnce,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap()
    });

    let (sender, receiver) = mpsc::sync_channel(4);
    let (owner_done_sender, owner_done_receiver) = mpsc::channel();
    let event = if input_error {
        crate::owner::OwnerEvent::InputError(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "gated input failure",
        ))
    } else {
        crate::owner::OwnerEvent::Input(BackgroundOwnerInput::Interrupt)
    };
    let mut event_when_started = None;
    let gate = if fail_prepare {
        event_when_started = Some(event);
        None
    } else {
        let owner_file = child_db.with_file_name(format!(
            "{}.db.owner.lock",
            research_child_identity_from_id(&child)
        ));
        let inode = std::fs::metadata(owner_file).unwrap().ino().to_string();
        let interrupt_sender = sender.clone();
        let (locked_sender, locked_receiver) = mpsc::sync_channel(1);
        let gate_db = child_db.clone();
        let gate_parent_db = fixture.0.join("parent.db");
        let gate = std::thread::spawn(move || {
            let connection = rusqlite::Connection::open(gate_db).unwrap();
            connection.execute_batch("BEGIN IMMEDIATE").unwrap();
            locked_sender.send(()).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let child_owner_locked = || {
                let locks = std::fs::read_to_string("/proc/locks").unwrap();
                locks.lines().any(|line| {
                    line.split_whitespace().any(|part| {
                        part.rsplit_once(':')
                            .is_some_and(|(_, value)| value == inode.as_str())
                    })
                })
            };
            loop {
                if child_owner_locked() {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "prepared child owner was not acquired"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            let parent_write_lock = fail_admission.then(|| {
                let parent = rusqlite::Connection::open(gate_parent_db).unwrap();
                parent.execute_batch("BEGIN IMMEDIATE").unwrap();
                parent
            });
            interrupt_sender.send(event).unwrap();
            connection.execute_batch("ROLLBACK").unwrap();
            if let Some(parent) = parent_write_lock {
                owner_done_receiver
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
                parent.execute_batch("ROLLBACK").unwrap();
            }
        });
        locked_receiver
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        Some(gate)
    };
    sender
        .send(crate::owner::OwnerEvent::Input(BackgroundOwnerInput::Start))
        .unwrap();
    let parent_observed = Arc::new(Mutex::new(Vec::new()));
    let mut parent = Script {
        calls: VecDeque::from([(
            RESEARCH_OPERATION,
            json!({"task":"Continue in the background", "background":true,
                "child_session_id":child.as_str()}),
        )]),
        observed: Arc::clone(&parent_observed),
    };
    let mut adapter = BackgroundOwnerAdapter {
        problems: Vec::new(),
        interrupt_handled: false,
        sender: sender.clone(),
        event_when_started,
        unexpected_start: (!input_error).then_some(unexpected_receiver),
        block_terminal_path: block_terminal.then(|| fixture.0.join("parent.db")),
        terminal_write_lock: None,
    };
    let result =
        crate::owner::serve_owner(&mut runtime, &mut parent, &mut adapter, &sender, &receiver);
    owner_done_sender.send(()).ok();
    if let Some(gate) = gate {
        gate.join().unwrap();
    }
    assert!(adapter.event_when_started.is_none());
    if input_error {
        let error = result.expect_err("input failure must stop Owner");
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
        assert_eq!(error.to_string(), "gated input failure");
    } else if block_terminal {
        let error = result.expect_err("terminal write must report the SQLite lock");
        assert!(error.to_string().contains("busy"), "{error}");
        adapter
            .terminal_write_lock
            .take()
            .unwrap()
            .execute_batch("ROLLBACK")
            .unwrap();
    } else {
        result.unwrap();
    }
    assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
    assert_eq!(adapter.interrupt_handled, !input_error);
    assert_eq!(
        parent_observed.lock().unwrap().len(),
        1,
        "the parent must not send another request after the queued stop or input failure"
    );
    assert_eq!(
        factories.load(Ordering::SeqCst),
        1,
        "the continued child factory must not start"
    );
    assert_eq!(
        observed.lock().unwrap().len(),
        1,
        "the continued child must not dispatch"
    );
    let tasks = runtime.background_research_tasks().unwrap();
    if input_error && (fail_prepare || fail_admission) {
        assert!(
            tasks.is_empty(),
            "failed preparation/admission must not admit a task"
        );
    } else if fail_prepare {
        assert!(
            tasks.is_empty(),
            "a failed preparation must not admit a task"
        );
        let view = runtime.product_view();
        let effect = view
            .items
            .iter()
            .rev()
            .find_map(|item| match &item.content {
                crate::ProductViewContent::Tool(tool) if tool.operation == RESEARCH_OPERATION => {
                    match &tool.outcome {
                        Some(CanonicalToolOutcome::Effect(effect)) => Some(effect),
                        _ => None,
                    }
                }
                _ => None,
            })
            .expect("the failed preparation must settle its effect");
        assert_eq!(effect.outcome, EffectOutcome::Failed);
        let detail = effect.result.as_ref().unwrap().content().as_str();
        assert!(
            detail.contains("Session already has a writer holding"),
            "{detail}"
        );
    } else if block_terminal || input_error {
        assert_eq!(tasks.len(), 1);
        assert_eq!(
            tasks[0].state,
            codepursuit_storage::BackgroundResearchTaskState::Running
        );
        assert!(tasks[0].terminal_json.is_none());
    } else {
        assert_eq!(tasks.len(), 1);
        assert_eq!(
            tasks[0].state,
            codepursuit_storage::BackgroundResearchTaskState::Cancelled
        );
        let terminal: serde_json::Value =
            serde_json::from_str(tasks[0].terminal_json.as_ref().unwrap()).unwrap();
        assert_eq!(terminal["model_requests"], 0);
    }
    drop(held_child);
    let child_runtime = SessionRuntime::open_in_workspace(
        &child_db,
        runtime.workspace_handle(),
        child,
        &descriptor,
        BuiltinToolPolicy::Research,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    assert_eq!(
        child_runtime.projection().current_turn().unwrap().id(),
        &old_turn
    );
    if block_terminal || (input_error && !fail_prepare && !fail_admission) {
        let task_id = tasks[0].task_id.clone();
        drop(child_runtime);
        drop(runtime);
        let mut reopened = fixture.runtime();
        assert_eq!(
            reopened.background_research_task(&task_id).unwrap().state,
            codepursuit_storage::BackgroundResearchTaskState::OutcomeUnknown
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn background_research_owner_interrupt_while_preparing_never_dispatches_child() {
    owner_event_while_preparing(BackgroundOwnerGateScenario::Interrupt);
}

#[cfg(target_os = "linux")]
#[test]
fn background_research_owner_cancel_terminal_busy_stops_with_storage_error() {
    owner_event_while_preparing(BackgroundOwnerGateScenario::TerminalBusy);
}

#[cfg(target_os = "linux")]
#[test]
fn background_research_owner_interrupt_survives_failed_preparation() {
    owner_event_while_preparing(BackgroundOwnerGateScenario::PreparationFailed);
}

#[cfg(target_os = "linux")]
#[test]
fn background_research_owner_input_error_preserves_failure_without_dispatch() {
    for scenario in [
        BackgroundOwnerGateScenario::InputErrorPreparation,
        BackgroundOwnerGateScenario::InputErrorAdmission,
        BackgroundOwnerGateScenario::InputErrorPrepared,
    ] {
        owner_event_while_preparing(scenario);
    }
}

impl ProviderPort for BackgroundParent {
    fn send(&mut self, request: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        let attempt_id = request.attempt_id().clone();
        self.observed.lock().unwrap().push(request);
        let mut events = if !self.launched {
            self.launched = true;
            let call = ToolCallId::new("background-launch-call").unwrap();
            vec![
                ProviderEvent::ToolCallStarted {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: call.clone(),
                    name: RESEARCH_OPERATION.to_owned(),
                },
                ProviderEvent::ToolCallFinalized {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: call.clone(),
                    arguments: json!({"task":"Inspect the workspace read-only.","background":true})
                        .to_string(),
                },
                ProviderEvent::AssistantProposalAccepted {
                    attempt_id: attempt_id.clone(),
                    assistant_item_ids: vec![],
                    tool_call_ids: vec![call],
                },
            ]
        } else {
            self.child_started
                .recv_timeout(Duration::from_secs(3))
                .map_err(|error| {
                    RuntimePortError::new(format!(
                        "child Provider did not start after its durable launch barrier: {error}"
                    ))
                })?;
            let item = AssistantItemId::new("parent-summary").unwrap();
            vec![
                ProviderEvent::AssistantItemStarted {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: item.clone(),
                },
                ProviderEvent::AssistantTextDelta {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: item.clone(),
                    fragment: "The background task was accepted.".to_owned(),
                },
                ProviderEvent::AssistantItemFinalized {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: item.clone(),
                },
                ProviderEvent::AssistantProposalAccepted {
                    attempt_id: attempt_id.clone(),
                    assistant_item_ids: vec![item],
                    tool_call_ids: vec![],
                },
            ]
        };
        events.extend([
            ProviderEvent::UsageObserved {
                attempt_id: attempt_id.clone(),
                usage: ProviderUsage::new(
                    UsageSource::ProviderReported,
                    UsageFinality::Final,
                    Some(3),
                    Some(1),
                    None,
                    None,
                    Some(4),
                )
                .unwrap(),
            },
            ProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            ProviderEvent::Terminal {
                attempt_id,
                terminal: ProviderTerminal::completed(),
            },
        ]);
        Ok(events)
    }

    fn cancel(
        &mut self,
        _: &ModelAttemptId,
    ) -> Result<codepursuit_core::ProviderCancellationOutcome, RuntimePortError> {
        Ok(codepursuit_core::ProviderCancellationOutcome::LocalTransportAborted)
    }
}

impl CancellableProviderPort for BackgroundParent {
    type Cancellation = ProcessCancellation;
    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        ProcessCancellation::default()
    }
}

struct BlockedProvider {
    entered: std::sync::mpsc::Sender<()>,
    cancellation: ProcessCancellation,
    terminal: ProviderTerminal,
}

impl ProviderPort for BlockedProvider {
    fn send(&mut self, request: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        let attempt_id = request.attempt_id().clone();
        self.entered.send(()).unwrap();
        let started = std::time::Instant::now();
        while !self.cancellation.is_cancelled() {
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "the parent did not cancel the child Provider"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(vec![
            ProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            ProviderEvent::Terminal {
                attempt_id,
                terminal: self.terminal.clone(),
            },
        ])
    }
    fn cancel(
        &mut self,
        _: &ModelAttemptId,
    ) -> Result<codepursuit_core::ProviderCancellationOutcome, RuntimePortError> {
        self.cancellation.cancel();
        Ok(codepursuit_core::ProviderCancellationOutcome::LocalTransportAborted)
    }
}

impl CancellableProviderPort for BlockedProvider {
    type Cancellation = ProcessCancellation;
    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        self.cancellation.clone()
    }
}

#[test]
fn background_launch_commits_parent_task_before_child_request_and_close_joins_it() {
    let fixture = Fixture::new();
    let root = fixture.0.clone();
    let mut runtime = fixture.runtime();
    let session_id = runtime.projection().session_id().clone();
    let (entered, child_started) = std::sync::mpsc::channel();
    let child_cancellation = ProcessCancellation::default();
    let child_token = child_cancellation.clone();
    let parent_database = root.join("parent.db");
    let parent_id = session_id.clone();
    let registry = Arc::new(ResearchRegistry::new(
        runtime.workspace_handle(),
        root.join("parent.research"),
        session_id.clone(),
        runtime.current_descriptor().clone(),
        WorkspaceInstructionPolicy::Disabled,
        move |_, _, _, _| {
            let journal =
                SqliteRuntimeJournal::open_read_only(&parent_database, parent_id.clone()).unwrap();
            let tasks = journal.list_background_research_tasks().unwrap();
            assert_eq!(
                tasks.len(),
                1,
                "the durable task fact must precede child Provider creation"
            );
            let task = &tasks[0];
            assert_eq!(
                task.state,
                codepursuit_storage::BackgroundResearchTaskState::Running
            );
            assert!(task.child_session_id.starts_with("research-"));
            assert!(!task.turn_id.is_empty() && !task.attempt_id.is_empty());
            assert!(!task.tool_call_id.is_empty() && !task.effect_id.is_empty());
            assert!(!task.intent_digest.is_empty());
            Ok(Box::new(BlockedProvider {
                entered: entered.clone(),
                cancellation: child_token.clone(),
                terminal: ProviderTerminal::local_transport_abort(),
            }))
        },
    ));
    let expected = registry
        .intent(
            ToolCallId::new("background-launch-call").unwrap(),
            "Inspect the workspace read-only.",
            true,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    assert!(registry.authorizes(&expected));
    runtime.attach_research_registry(registry);
    let mut parent = BackgroundParent {
        child_started,
        observed: Arc::new(Mutex::new(Vec::new())),
        launched: false,
    };
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let result = serve_cli(
        &mut runtime,
        &mut parent,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        CliOptions {
            prompt: Some("Start a background read-only investigation.".to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,

            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(
        result,
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(&diagnostics)
    );
    assert!(
        child_cancellation.is_cancelled(),
        "closing the owner must cancel the child"
    );

    let task = runtime.background_research_tasks().unwrap().remove(0);
    assert!(task.state.is_terminal());
    let effect = runtime
        .product_view()
        .items
        .into_iter()
        .rev()
        .find_map(|item| match item.content {
            crate::ProductViewContent::Tool(tool) if tool.operation == RESEARCH_OPERATION => {
                tool.outcome
            }
            _ => None,
        })
        .unwrap();
    let CanonicalToolOutcome::Effect(effect) = effect else {
        panic!("launch effect should settle")
    };
    assert_eq!(effect.outcome, EffectOutcome::Applied);
    let result: serde_json::Value =
        serde_json::from_str(effect.result.as_ref().unwrap().content().as_str()).unwrap();
    assert_eq!(result["state"], "accepted");
    assert!(
        result.get("summary").is_none(),
        "launch acceptance is not task completion"
    );
    assert!(
        result.get("model_requests").is_none(),
        "usage is available only through an explicit query"
    );

    drop(runtime);
}

#[test]
fn reopened_unsettled_background_research_is_unknown_and_never_restarted() {
    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    let provider_calls = Arc::new(AtomicU64::new(0));
    let calls = Arc::clone(&provider_calls);
    let registry = Arc::new(ResearchRegistry::new(
        runtime.workspace_handle(),
        fixture.0.join("parent.research"),
        runtime.projection().session_id().clone(),
        fixture.descriptor(),
        WorkspaceInstructionPolicy::Disabled,
        move |_, _, _, _| {
            calls.fetch_add(1, Ordering::Relaxed);
            Ok(Box::new(Script {
                calls: VecDeque::new(),
                observed: Arc::new(Mutex::new(Vec::new())),
            }))
        },
    ));
    runtime.attach_research_registry(Arc::clone(&registry));
    let intent = registry
        .intent(
            ToolCallId::new("unsettled-launch").unwrap(),
            "investigate",
            true,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let attempt_id = ModelAttemptId::new("unsettled-attempt").unwrap();
    let launch = registry
        .prepare_background_launch(&intent, &attempt_id, None)
        .unwrap()
        .unwrap();
    let turn_id = TurnId::new("unsettled-turn").unwrap();
    let task = runtime
        .prepare_background_research_task(&launch, &turn_id, &attempt_id, &intent)
        .unwrap();
    drop(runtime);

    let mut reopened = fixture.runtime();
    let reopened_registry = Arc::new(ResearchRegistry::new(
        reopened.workspace_handle(),
        fixture.0.join("parent.research"),
        reopened.projection().session_id().clone(),
        fixture.descriptor(),
        WorkspaceInstructionPolicy::Disabled,
        {
            let calls = Arc::clone(&provider_calls);
            move |_, _, _, _| {
                calls.fetch_add(1, Ordering::Relaxed);
                Ok(Box::new(Script {
                    calls: VecDeque::new(),
                    observed: Arc::new(Mutex::new(Vec::new())),
                }))
            }
        },
    ));
    reopened.attach_research_registry(reopened_registry);
    let recovered = reopened.background_research_task(&task.task_id).unwrap();
    assert_eq!(
        recovered.state,
        codepursuit_storage::BackgroundResearchTaskState::OutcomeUnknown
    );
    assert!(!reopened.has_live_background_research_tasks());
    assert!(!reopened.has_live_background_supervisors());
    assert_eq!(
        provider_calls.load(Ordering::Relaxed),
        0,
        "reopen must not resend the child request"
    );
    assert!(
        !fixture
            .0
            .join("parent.research")
            .join(format!(
                "{}.db",
                launch
                    .child_session_id
                    .as_str()
                    .strip_prefix("research-")
                    .unwrap()
            ))
            .exists()
    );

    drop(reopened);
}

#[test]
fn parent_owner_interrupt_reaches_the_nested_child_and_settles_without_continuation() {
    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    let (entered, receiver) = std::sync::mpsc::channel();
    let child_cancellation = ProcessCancellation::default();
    let child_token = child_cancellation.clone();
    runtime.attach_research_registry(Arc::new(ResearchRegistry::new(
        runtime.workspace_handle(),
        fixture.0.join("parent.research"),
        runtime.projection().session_id().clone(),
        fixture.descriptor(),
        WorkspaceInstructionPolicy::Disabled,
        move |_, _, _, _| {
            Ok(Box::new(BlockedProvider {
                entered: entered.clone(),
                cancellation: child_token.clone(),
                terminal: ProviderTerminal::local_transport_abort(),
            }))
        },
    )));
    let observed = Arc::new(Mutex::new(Vec::new()));
    let mut parent = Script {
        calls: VecDeque::from([(RESEARCH_OPERATION, json!({"task":"investigate"}))]),
        observed: observed.clone(),
    };
    let parent_cancellation = ProcessCancellation::default();
    let token = parent_cancellation.clone();
    let controller = std::thread::spawn(move || {
        receiver.recv_timeout(Duration::from_secs(3)).unwrap();
        token.cancel();
    });
    let result = run_child(
        &mut runtime,
        &mut parent,
        "investigate then continue".to_owned(),
        "interrupt-test",
        parent_cancellation,
        Duration::from_secs(5),
        Arc::new(|_| {}),
        None,
    )
    .unwrap();
    controller.join().unwrap();
    assert!(child_cancellation.is_cancelled());
    assert_eq!(result.outcome, EffectOutcome::Cancelled);
    assert_eq!(
        observed.lock().unwrap().len(),
        1,
        "interrupted parent must not issue a continuation"
    );
    assert!(format!("{:?}", runtime.product_view()).contains("Provider request is unconfirmed"));
}

#[test]
fn child_deadline_cancels_active_transport_and_reports_timeout() {
    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    let (entered, _receiver) = std::sync::mpsc::channel();
    let cancellation = ProcessCancellation::default();
    let mut provider = BlockedProvider {
        entered,
        cancellation: cancellation.clone(),
        terminal: ProviderTerminal::provider_confirmed_cancelled(),
    };
    let result = run_child(
        &mut runtime,
        &mut provider,
        "investigate".to_owned(),
        "deadline-test",
        ProcessCancellation::default(),
        Duration::from_millis(50),
        Arc::new(|_| {}),
        None,
    )
    .unwrap();
    assert!(cancellation.is_cancelled());
    assert_eq!(result.outcome, EffectOutcome::TimedOut);
    assert!(result.summary.contains("deadline"));
}

fn scoped_research_registry(
    fixture: &Fixture,
    runtime: &SessionRuntime,
    linked: Option<Arc<ManagedWorkspace>>,
    references: Arc<Vec<ReferenceDirectory>>,
    observed: Arc<Mutex<Vec<ProviderRequest>>>,
    factory_roots: Arc<Mutex<Vec<Vec<String>>>>,
    calls: VecDeque<(&'static str, serde_json::Value)>,
) -> Arc<ResearchRegistry> {
    Arc::new(
        ResearchRegistry::new(
            runtime.workspace_handle(),
            fixture.0.join("parent.research"),
            runtime.projection().session_id().clone(),
            fixture.descriptor(),
            WorkspaceInstructionPolicy::Agents,
            move |_, ids, _, _| {
                factory_roots.lock().unwrap().push(ids.to_vec());
                Ok(Box::new(Script {
                    calls: calls.clone(),
                    observed: Arc::clone(&observed),
                }))
            },
        )
        .with_roots(linked, references),
    )
}

fn scoped_research_roots(
    fixture: &Fixture,
) -> (Arc<ManagedWorkspace>, Arc<Vec<ReferenceDirectory>>) {
    for name in ["linked", "library", "extra"] {
        std::fs::create_dir(fixture.0.join(name)).unwrap();
        std::fs::create_dir(fixture.0.join(name).join("nested")).unwrap();
    }
    std::fs::create_dir(fixture.0.join("workspace/nested")).unwrap();
    for (name, value) in [
        ("workspace", "PRIMARY_CONTENT"),
        ("linked", "LINKED_CONTENT"),
        ("library", "REFERENCE_CONTENT"),
        ("extra", "EXTRA_SECRET_CONTENT"),
    ] {
        std::fs::write(fixture.0.join(name).join("nested/shared.txt"), value).unwrap();
    }
    for (name, marker) in [
        ("workspace", "PRIMARY_NESTED_RULE"),
        ("linked", "LINKED_NESTED_RULE"),
        ("library", "REFERENCE_NESTED_RULE"),
    ] {
        std::fs::write(fixture.0.join(name).join("nested/AGENTS.md"), marker).unwrap();
    }
    std::fs::write(fixture.0.join("workspace/AGENTS.md"), "PRIMARY_ROOT_RULE").unwrap();
    let linked = Arc::new(
        ManagedWorkspace::open(
            fixture.0.join("linked"),
            WorkspaceId::new("research-linked").unwrap(),
        )
        .unwrap(),
    );
    let references = Arc::new(vec![
        ReferenceDirectory::open("library", fixture.0.join("library")).unwrap(),
        ReferenceDirectory::open("extra", fixture.0.join("extra")).unwrap(),
    ]);
    (linked, references)
}

fn scoped_read_calls() -> VecDeque<(&'static str, serde_json::Value)> {
    VecDeque::from([
        (
            WORKSPACE_READ_OPERATION,
            json!({"workspace_id":"research-linked", "path":"nested/shared.txt"}),
        ),
        (
            WORKSPACE_READ_OPERATION,
            json!({"workspace_id":"research-linked", "path":"nested/AGENTS.md"}),
        ),
        (
            REFERENCE_READ_OPERATION,
            json!({"reference":"library", "path":"nested/shared.txt"}),
        ),
        (
            WORKSPACE_READ_OPERATION,
            json!({"path":"nested/shared.txt"}),
        ),
    ])
}

fn research_outputs(request: &ProviderRequest) -> Vec<String> {
    let context = match request {
        ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
            context
        }
        ProviderRequest::NativeContinuation { .. } => {
            panic!("this fixture expects a compiled context request")
        }
    };
    context
        .fragments()
        .iter()
        .filter_map(|fragment| {
            let ContextFragmentContent::ToolOutcome {
                outcome: CanonicalToolOutcome::Effect(effect),
                ..
            } = fragment.content()
            else {
                return None;
            };
            effect
                .result
                .as_ref()
                .map(|result| result.content().as_str().to_owned())
        })
        .collect()
}

fn research_project_instructions(request: &ProviderRequest) -> String {
    let context = match request {
        ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
            context
        }
        ProviderRequest::NativeContinuation { .. } => {
            panic!("this fixture expects a compiled context request")
        }
    };
    context
        .fragments()
        .iter()
        .filter_map(|fragment| {
            if fragment.kind() != codepursuit_core::ContextFragmentKind::ProjectInstruction {
                return None;
            }
            match fragment.content() {
                ContextFragmentContent::Text(text) => Some(text.as_str()),
                _ => None,
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn execute_scoped(
    registry: &ResearchRegistry,
    intent: &ToolIntent,
    attempt: &str,
) -> ToolHandlerReturn {
    registry
        .execute(
            intent,
            &ModelAttemptId::new(attempt).unwrap(),
            ProcessCancellation::default(),
            Arc::new(|_| {}),
            None,
        )
        .unwrap()
}

#[test]
fn selected_roots_read_actual_content_and_survive_reopen_without_new_references() {
    let fixture = Fixture::new();
    let runtime = fixture.runtime();
    let (linked, references) = scoped_research_roots(&fixture);
    let observed = Arc::new(Mutex::new(Vec::new()));
    let factory_roots = Arc::new(Mutex::new(Vec::new()));
    let registry = scoped_research_registry(
        &fixture,
        &runtime,
        Some(Arc::clone(&linked)),
        Arc::new(vec![references[0].clone()]),
        Arc::clone(&observed),
        Arc::clone(&factory_roots),
        scoped_read_calls(),
    );
    let selected = vec!["library".to_owned()];
    let intent = registry
        .intent(
            ToolCallId::new("selected-roots").unwrap(),
            "read each root",
            false,
            None,
            Some("research-linked"),
            Some(&selected),
            None,
            None,
        )
        .unwrap();
    assert!(registry.authorizes(&intent));
    assert_eq!(
        intent.principal().workspace_id().as_str(),
        "research-workspace"
    );
    assert_eq!(
        intent.resources(),
        &[
            "workspace:research-workspace:.:read".to_owned(),
            "workspace:research-linked:.:read".to_owned(),
            crate::tools::reference_resource(&references[0], None, "read"),
        ]
    );
    let normalized: serde_json::Value =
        serde_json::from_str(intent.normalized_arguments()).unwrap();
    assert_eq!(
        normalized["root_grant"]["linked_workspace"]["root_identity"],
        json!(linked.binding().root_identity().as_bytes())
    );
    assert_eq!(
        normalized["root_grant"]["references"][0]["root_identity"],
        json!(references[0].root_identity().as_bytes())
    );
    let result = execute_scoped(&registry, &intent, "selected-roots-attempt");
    assert_eq!(result.outcome(), EffectOutcome::Applied);
    let child: serde_json::Value =
        serde_json::from_str(result.result().content().as_str()).unwrap();
    let child_id = child["session_id"].as_str().unwrap().to_owned();
    {
        let requests = observed.lock().unwrap();
        assert_eq!(requests.len(), 5);
        for request in &requests[..4] {
            let instructions = research_project_instructions(request);
            assert!(!instructions.contains("PRIMARY_NESTED_RULE"));
            assert!(!instructions.contains("LINKED_NESTED_RULE"));
            assert!(!instructions.contains("REFERENCE_NESTED_RULE"));
        }
        let context = format!("{:?}", requests[4]);
        let instructions = research_project_instructions(&requests[4]);
        assert!(instructions.contains("PRIMARY_ROOT_RULE"));
        assert!(instructions.contains("PRIMARY_NESTED_RULE"));
        assert!(!instructions.contains("LINKED_NESTED_RULE"));
        assert!(!instructions.contains("REFERENCE_NESTED_RULE"));
        assert!(context.contains("read-only") || context.contains("Read-only"));
        assert!(!context.contains("Configured writable Workspace"));
        assert!(!context.contains(fixture.0.to_str().unwrap()));
        let outputs = research_outputs(&requests[4]).join("\n");
        for expected in [
            "workspace_id: research-workspace",
            "workspace_id: research-linked",
            "reference: library",
            "PRIMARY_CONTENT",
            "LINKED_CONTENT",
            "REFERENCE_CONTENT",
            "LINKED_NESTED_RULE",
        ] {
            assert!(outputs.contains(expected), "missing {expected}: {outputs}");
        }
    }
    std::fs::write(fixture.0.join("linked/nested/shared.txt"), "LINKED_UPDATED").unwrap();
    std::fs::write(
        fixture.0.join("library/nested/shared.txt"),
        "REFERENCE_UPDATED",
    )
    .unwrap();
    let reopened_linked = Arc::new(
        ManagedWorkspace::open(
            fixture.0.join("linked"),
            WorkspaceId::new("research-linked").unwrap(),
        )
        .unwrap(),
    );
    let reopened_references = Arc::new(vec![
        ReferenceDirectory::open("library", fixture.0.join("library")).unwrap(),
        ReferenceDirectory::open("extra", fixture.0.join("extra")).unwrap(),
    ]);
    let reopened = scoped_research_registry(
        &fixture,
        &runtime,
        Some(reopened_linked),
        reopened_references,
        Arc::clone(&observed),
        Arc::clone(&factory_roots),
        scoped_read_calls(),
    );
    let continuation = reopened
        .intent(
            ToolCallId::new("reopened-roots").unwrap(),
            "read updates",
            false,
            Some(&child_id),
            None,
            None,
            None,
            None,
        )
        .unwrap();
    assert!(reopened.authorizes(&continuation));
    let continued = execute_scoped(&reopened, &continuation, "reopened-roots-attempt");
    assert_eq!(continued.outcome(), EffectOutcome::Applied);
    let requests = observed.lock().unwrap();
    let outputs = research_outputs(requests.last().unwrap()).join("\n");
    assert!(outputs.contains("LINKED_UPDATED"), "{outputs}");
    assert!(outputs.contains("REFERENCE_UPDATED"), "{outputs}");
    assert!(!format!("{:?}", requests.last().unwrap()).contains("EXTRA_SECRET_CONTENT"));
    assert_eq!(
        *factory_roots.lock().unwrap(),
        vec![vec!["library".to_owned()], vec!["library".to_owned()]]
    );
}

#[test]
fn continuation_rejects_missing_rebound_and_physically_removed_roots_before_factory() {
    let fixture = Fixture::new();
    let runtime = fixture.runtime();
    let (linked, references) = scoped_research_roots(&fixture);
    let observed = Arc::new(Mutex::new(Vec::new()));
    let factories = Arc::new(Mutex::new(Vec::new()));
    let registry = scoped_research_registry(
        &fixture,
        &runtime,
        Some(Arc::clone(&linked)),
        Arc::clone(&references),
        Arc::clone(&observed),
        Arc::clone(&factories),
        VecDeque::new(),
    );
    let legacy_scope = registry
        .scope_for_grant(&json!({"schema_version": 1, "task": "old grant"}))
        .unwrap();
    assert!(legacy_scope.linked_workspace.is_none());
    assert!(legacy_scope.references.is_empty());
    let selected = vec!["library".to_owned()];
    let intent = registry
        .intent(
            ToolCallId::new("roots-create").unwrap(),
            "inspect",
            false,
            None,
            Some("research-linked"),
            Some(&selected),
            None,
            None,
        )
        .unwrap();
    let result = execute_scoped(&registry, &intent, "roots-create-attempt");
    let child: serde_json::Value =
        serde_json::from_str(result.result().content().as_str()).unwrap();
    let child_id = child["session_id"].as_str().unwrap();
    let baseline_factories = factories.lock().unwrap().len();
    let baseline_requests = observed.lock().unwrap().len();
    std::fs::create_dir(fixture.0.join("rebound")).unwrap();
    let rebound_linked = Arc::new(
        ManagedWorkspace::open(
            fixture.0.join("rebound"),
            WorkspaceId::new("research-linked").unwrap(),
        )
        .unwrap(),
    );
    let rebound_reference = ReferenceDirectory::open("library", fixture.0.join("rebound")).unwrap();
    for (candidate_linked, candidate_refs) in [
        (None, Arc::clone(&references)),
        (
            Some(Arc::clone(&linked)),
            Arc::new(vec![references[1].clone()]),
        ),
        (Some(rebound_linked), Arc::clone(&references)),
        (Some(Arc::clone(&linked)), Arc::new(vec![rebound_reference])),
    ] {
        let candidate = scoped_research_registry(
            &fixture,
            &runtime,
            candidate_linked,
            candidate_refs,
            Arc::clone(&observed),
            Arc::clone(&factories),
            VecDeque::new(),
        );
        assert!(
            candidate
                .intent(
                    ToolCallId::new("missing-rebound").unwrap(),
                    "continue",
                    false,
                    Some(child_id),
                    None,
                    None,
                    None,
                    None,
                )
                .is_err()
        );
    }
    let pending = registry
        .intent(
            ToolCallId::new("physically-removed").unwrap(),
            "continue",
            false,
            Some(child_id),
            None,
            None,
            None,
            None,
        )
        .unwrap();
    std::fs::rename(fixture.0.join("library"), fixture.0.join("moved-library")).unwrap();
    let rejected = execute_scoped(&registry, &pending, "physically-removed-attempt");
    assert_eq!(rejected.outcome(), EffectOutcome::Failed);
    assert_eq!(factories.lock().unwrap().len(), baseline_factories);
    assert_eq!(observed.lock().unwrap().len(), baseline_requests);
}

#[test]
fn background_and_continued_research_keep_full_selected_root_grant() {
    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    let (linked, references) = scoped_research_roots(&fixture);
    let observed = Arc::new(Mutex::new(Vec::new()));
    let factories = Arc::new(Mutex::new(Vec::new()));
    let registry = scoped_research_registry(
        &fixture,
        &runtime,
        Some(linked),
        references,
        Arc::clone(&observed),
        Arc::clone(&factories),
        scoped_read_calls(),
    );
    let ids = vec!["library".to_owned()];
    let intent = registry
        .intent(
            ToolCallId::new("background-roots").unwrap(),
            "read background",
            true,
            None,
            Some("research-linked"),
            Some(&ids),
            None,
            None,
        )
        .unwrap();
    let launch = registry
        .prepare_background_launch(
            &intent,
            &ModelAttemptId::new("background-roots-attempt").unwrap(),
            None,
        )
        .unwrap()
        .unwrap();
    let persisted: serde_json::Value = serde_json::from_str(
        launch
            .run
            .as_ref()
            .unwrap()
            .descriptor
            .configuration_snapshot(),
    )
    .unwrap();
    let normalized: serde_json::Value =
        serde_json::from_str(intent.normalized_arguments()).unwrap();
    assert_eq!(persisted["grant"], normalized);
    let child_id = launch.child_session_id.clone();
    let completion = launch
        .run
        .unwrap()
        .run_background(ProcessCancellation::default(), None);
    assert_eq!(completion.outcome, EffectOutcome::Applied);
    let continuation = registry
        .intent(
            ToolCallId::new("background-roots-follow-up").unwrap(),
            "continue",
            false,
            Some(child_id.as_str()),
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let result = execute_scoped(
        &registry,
        &continuation,
        "background-roots-follow-up-attempt",
    );
    assert_eq!(result.outcome(), EffectOutcome::Applied);
    runtime.attach_research_registry(Arc::clone(&registry));
    let background = registry
        .intent(
            ToolCallId::new("background-roots-second-follow-up").unwrap(),
            "continue in the background",
            true,
            Some(child_id.as_str()),
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let attempt = ModelAttemptId::new("background-roots-second-attempt").unwrap();
    let launch = registry
        .prepare_background_launch(&background, &attempt, None)
        .unwrap()
        .unwrap();
    let task = runtime
        .prepare_background_research_task(
            &launch,
            &TurnId::new("background-roots-parent").unwrap(),
            &attempt,
            &background,
        )
        .unwrap();
    registry.start_background(launch, Arc::new(|| {})).unwrap();
    let completion = registry
        .task_registry()
        .wait(
            &task.task_id,
            Duration::from_secs(10),
            &ProcessCancellation::default(),
        )
        .unwrap();
    assert_eq!(completion.outcome, EffectOutcome::Applied);
    runtime.reconcile_background_research_tasks().unwrap();
    assert_eq!(
        *factories.lock().unwrap(),
        vec![ids.clone(), ids.clone(), ids]
    );
    let requests = observed.lock().unwrap();
    let outputs = research_outputs(requests.last().unwrap()).join("\n");
    assert!(
        outputs.contains("LINKED_CONTENT") && outputs.contains("REFERENCE_CONTENT"),
        "{outputs}"
    );
}

#[test]
fn root_selection_rejects_null_wrong_types_unknown_duplicates_and_continuation_fields() {
    for input in [
        json!({"task":"inspect", "linked_workspace_id":null}),
        json!({"task":"inspect", "linked_workspace_id":17}),
        json!({"task":"inspect", "reference_ids":null}),
        json!({"task":"inspect", "reference_ids":"library"}),
        json!({"task":"inspect", "reference_ids":["library", 7]}),
    ] {
        assert!(serde_json::from_value::<ResearchTask>(input).is_err());
    }
    let fixture = Fixture::new();
    let runtime = fixture.runtime();
    let (linked, references) = scoped_research_roots(&fixture);
    let observed = Arc::new(Mutex::new(Vec::new()));
    let factories = Arc::new(Mutex::new(Vec::new()));
    let registry = scoped_research_registry(
        &fixture,
        &runtime,
        Some(linked),
        references,
        Arc::clone(&observed),
        Arc::clone(&factories),
        VecDeque::new(),
    );
    let no_roots = registry
        .intent(
            ToolCallId::new("default-roots").unwrap(),
            "inspect",
            false,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let empty_roots = registry
        .intent(
            ToolCallId::new("default-roots").unwrap(),
            "inspect",
            false,
            None,
            None,
            Some(&[]),
            None,
            None,
        )
        .unwrap();
    assert_eq!(no_roots, empty_roots);
    for (linked_id, ids) in [
        (Some("unknown"), vec![]),
        (Some(""), vec![]),
        (None, vec!["unknown".to_owned()]),
        (None, vec!["library".to_owned(), "library".to_owned()]),
    ] {
        assert!(
            registry
                .intent(
                    ToolCallId::new("invalid-roots").unwrap(),
                    "inspect",
                    false,
                    None,
                    linked_id,
                    Some(&ids),
                    None,
                    None,
                )
                .is_err()
        );
    }
    let child_id = format!("research-{}", "a".repeat(64));
    assert!(
        registry
            .intent(
                ToolCallId::new("continue-empty-roots").unwrap(),
                "continue",
                false,
                Some(&child_id),
                None,
                Some(&[]),
                None,
                None,
            )
            .unwrap_err()
            .detail()
            .contains("root selection")
    );
    assert!(
        registry
            .intent(
                ToolCallId::new("continue-linked-root").unwrap(),
                "continue",
                false,
                Some(&child_id),
                Some("research-linked"),
                None,
                None,
                None,
            )
            .unwrap_err()
            .detail()
            .contains("root selection")
    );
    assert!(factories.lock().unwrap().is_empty());
    assert!(observed.lock().unwrap().is_empty());
}

#[test]
fn default_research_cannot_read_ungranted_roots_or_invoke_mutation_process_and_mcp() {
    let fixture = Fixture::new();
    let runtime = fixture.runtime();
    let (linked, references) = scoped_research_roots(&fixture);
    let observed = Arc::new(Mutex::new(Vec::new()));
    let factories = Arc::new(Mutex::new(Vec::new()));
    let registry = scoped_research_registry(
        &fixture,
        &runtime,
        Some(linked),
        references,
        Arc::clone(&observed),
        Arc::clone(&factories),
        VecDeque::from([
            (WORKSPACE_READ_OPERATION, json!({"path":"one.txt"})),
            (
                WORKSPACE_READ_OPERATION,
                json!({"workspace_id":"research-linked", "path":"nested/shared.txt"}),
            ),
            (
                REFERENCE_READ_OPERATION,
                json!({"reference":"library", "path":"nested/shared.txt"}),
            ),
            (
                crate::WORKSPACE_WRITE_OPERATION,
                json!({"path":"one.txt", "content":"FORBIDDEN_EDIT"}),
            ),
            (
                crate::PROCESS_RUN_OPERATION,
                json!({"argv":["/bin/true"], "timeout_ms":1000}),
            ),
            ("mcp__example__read", json!({})),
        ]),
    );
    let intent = registry
        .intent(
            ToolCallId::new("default-scope").unwrap(),
            "inspect",
            false,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let result = execute_scoped(&registry, &intent, "default-scope-attempt");
    assert_eq!(result.outcome(), EffectOutcome::Applied);
    let child: serde_json::Value =
        serde_json::from_str(result.result().content().as_str()).unwrap();
    let child_id = SessionId::new(child["session_id"].as_str().unwrap()).unwrap();
    let db = fixture
        .0
        .join("parent.research")
        .join(format!("{}.db", research_child_identity_from_id(&child_id)));
    let journal = SqliteRuntimeJournal::open_read_only(db, child_id).unwrap();
    let view = serde_json::to_string(&crate::ProductView::from_journal(&journal)).unwrap();
    assert!(view.contains("first file"));
    assert!(
        view.contains("denied") || view.contains("rejected"),
        "{view}"
    );
    assert!(!view.contains("LINKED_CONTENT"));
    assert!(!view.contains("REFERENCE_CONTENT"));
    assert_eq!(
        std::fs::read_to_string(fixture.0.join("workspace/one.txt")).unwrap(),
        "first file"
    );
    assert_eq!(*factories.lock().unwrap(), vec![Vec::<String>::new()]);
    for operation in [
        crate::WORKSPACE_WRITE_OPERATION,
        crate::PROCESS_RUN_OPERATION,
        "mcp__example__read",
        crate::tools::SKILL_READ_OPERATION,
        crate::tools::WEB_FETCH_OPERATION,
        RESEARCH_OPERATION,
    ] {
        assert!(!is_research_read(operation));
    }
}

struct DirectReviewOwner {
    input: String,
    problems: Vec<String>,
    started: bool,
    branch_status: Option<(bool, Vec<String>)>,
    remove_on_start: Option<PathBuf>,
    stop_after_start: bool,
}

impl crate::owner::OwnerAdapter for DirectReviewOwner {
    type Input = ();
    type Metadata = ();

    fn initial_state(&mut self, _: &SessionRuntime) -> std::io::Result<crate::owner::OwnerControl> {
        Ok(crate::owner::OwnerControl::Continue)
    }

    fn input_closed(&mut self, _: &SessionRuntime) -> std::io::Result<()> {
        unreachable!("the test keeps the owner sender open")
    }

    fn action(
        &mut self,
        _: (),
        runtime: &mut SessionRuntime,
    ) -> std::io::Result<crate::owner::OwnerAction<()>> {
        let selection = crate::review::parse_review_selection(&self.input).unwrap();
        let revision = runtime.projection().revision().0;
        Ok(crate::owner::OwnerAction::DirectReview {
            request: crate::owner::DirectReviewRequest {
                command_id: codepursuit_protocol::CommandId::new(format!(
                    "review-command-{revision}"
                ))
                .unwrap(),
                turn_id: TurnId::new(format!("review-turn-{revision}")).unwrap(),
                selection,
            },
            metadata: (),
        })
    }

    fn accepted(&mut self, _: &()) -> std::io::Result<()> {
        Ok(())
    }

    fn review_started(
        &mut self,
        _: &SessionRuntime,
        _: &ReviewStartedPayload,
    ) -> std::io::Result<()> {
        self.started = true;
        if let Some(path) = self.remove_on_start.take() {
            std::fs::rename(&path, path.with_file_name("linked-moved"))?;
        }
        Ok(())
    }

    fn review_branch_status(
        &mut self,
        _: &SessionRuntime,
        status: &crate::review::BranchReviewStatus,
    ) -> std::io::Result<()> {
        self.branch_status = Some((status.available, status.lines.clone()));
        Ok(())
    }

    fn review_finished_without_child(
        &mut self,
        _: &SessionRuntime,
    ) -> std::io::Result<crate::owner::OwnerControl> {
        Ok(crate::owner::OwnerControl::Exit)
    }

    fn state_changed(
        &mut self,
        runtime: &SessionRuntime,
        _: codepursuit_protocol::EventSequence,
    ) -> std::io::Result<crate::owner::OwnerControl> {
        Ok(
            if self.started
                && (self.stop_after_start
                    || runtime
                        .current_review()
                        .is_some_and(|review| review.outcome().is_some()))
            {
                crate::owner::OwnerControl::Exit
            } else {
                crate::owner::OwnerControl::Continue
            },
        )
    }

    fn problem(
        &mut self,
        _: &mut SessionRuntime,
        problem: &crate::interface::InterfaceProblem,
    ) -> std::io::Result<()> {
        self.problems.push(problem.message.clone());
        Ok(())
    }
}

fn run_direct_review_owner(
    runtime: &mut SessionRuntime,
    input: &str,
    remove_on_start: Option<PathBuf>,
    parent_requests: Arc<Mutex<Vec<ProviderRequest>>>,
) -> DirectReviewOwner {
    let mut adapter = DirectReviewOwner {
        input: input.to_owned(),
        problems: Vec::new(),
        started: false,
        branch_status: None,
        remove_on_start,
        stop_after_start: false,
    };
    let mut parent = Script {
        calls: VecDeque::new(),
        observed: parent_requests,
    };
    let (sender, receiver) = std::sync::mpsc::sync_channel(4);
    sender.send(crate::owner::OwnerEvent::Input(())).unwrap();
    crate::owner::serve_owner(runtime, &mut parent, &mut adapter, &sender, &receiver).unwrap();
    adapter
}

fn direct_review_roots() -> (
    Fixture,
    SessionRuntime,
    Arc<ManagedWorkspace>,
    Arc<Vec<ReferenceDirectory>>,
) {
    let fixture = Fixture::new();
    let (linked, references) = scoped_research_roots(&fixture);
    for (root, marker, extra) in [
        ("workspace", "PRIMARY_REVIEW_CONTENT", "primary-only.txt"),
        ("linked", "LINKED_REVIEW_CONTENT", "linked-only.txt"),
    ] {
        let directory = fixture.0.join(root);
        for arguments in [&["init", "-q"][..], &["add", "--", "nested/shared.txt"][..]] {
            let output = std::process::Command::new("/usr/bin/git")
                .args(arguments)
                .current_dir(&directory)
                .env_clear()
                .env("PATH", "/usr/local/bin:/usr/bin:/bin")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::fs::write(directory.join("nested/shared.txt"), marker).unwrap();
        std::fs::write(directory.join("nested").join(extra), marker).unwrap();
    }
    let primary = Arc::new(
        ManagedWorkspace::open(
            fixture.0.join("workspace"),
            WorkspaceId::new("research-workspace").unwrap(),
        )
        .unwrap(),
    );
    let runtime = SessionRuntime::create_in_workspaces(
        &fixture.0.join("parent.db"),
        WorkspaceHandles::new(primary, Some(Arc::clone(&linked))),
        SessionId::new("parent").unwrap(),
        &fixture.descriptor(),
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Agents,
    )
    .unwrap();
    (fixture, runtime, linked, references)
}

#[test]
fn research_git_read_file_respects_the_saved_linked_root_grant() {
    let (fixture, runtime, linked, references) = direct_review_roots();
    let root = fixture.0.join("linked");
    let git = |arguments: &[&str]| {
        let output = std::process::Command::new("/usr/bin/git")
            .args(arguments)
            .current_dir(&root)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&["add", "--", "nested/shared.txt"]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.test",
        "commit",
        "-qm",
        "head",
    ]);
    let commit = git(&["rev-parse", "HEAD"]);
    std::fs::write(root.join("nested/shared.txt"), "LINKED_DIRTY_CONTENT").unwrap();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let registry = scoped_research_registry(
        &fixture,
        &runtime,
        Some(linked),
        references,
        Arc::clone(&observed),
        Arc::new(Mutex::new(Vec::new())),
        VecDeque::from([
            (
                GIT_GLOB_OPERATION,
                json!({"workspace_id":"research-linked", "commit":commit, "pattern":"nested/*.txt"}),
            ),
            (
                GIT_READ_FILE_OPERATION,
                json!({"workspace_id":"research-linked", "commit":commit, "path":"nested/shared.txt"}),
            ),
        ]),
    );

    let denied = registry
        .intent(
            ToolCallId::new("git-read-default").unwrap(),
            "inspect",
            false,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        denied.resources(),
        &["workspace:research-workspace:.:read".to_owned()]
    );
    assert_eq!(
        execute_scoped(&registry, &denied, "git-read-default-attempt").outcome(),
        EffectOutcome::Applied
    );
    {
        let requests = observed.lock().unwrap();
        let context = format!("{:?}", requests.last().unwrap());
        for operation in [GIT_GLOB_OPERATION, GIT_READ_FILE_OPERATION] {
            assert!(
                context.contains(&format!(
                    "{operation} workspace_id is unavailable. Omit workspace_id to use the primary Workspace."
                )),
                "{context}"
            );
        }
        assert!(!context.contains("LINKED_REVIEW_CONTENT"), "{context}");
    }

    let allowed = registry
        .intent(
            ToolCallId::new("git-read-linked").unwrap(),
            "inspect",
            false,
            None,
            Some("research-linked"),
            None,
            None,
            None,
        )
        .unwrap();
    let result = execute_scoped(&registry, &allowed, "git-read-linked-attempt");
    assert_eq!(result.outcome(), EffectOutcome::Applied);
    let saved: serde_json::Value =
        serde_json::from_str(result.result().content().as_str()).unwrap();
    let child_id = SessionId::new(saved["session_id"].as_str().unwrap()).unwrap();
    let child_db = fixture
        .0
        .join("parent.research")
        .join(format!("{}.db", research_child_identity_from_id(&child_id)));
    let expected = {
        let requests = observed.lock().unwrap();
        let outputs = research_outputs(requests.last().unwrap()).join("\n");
        assert!(
            outputs.contains("workspace_id: research-linked"),
            "{outputs}"
        );
        assert!(outputs.contains(&format!("commit: {commit}")), "{outputs}");
        assert!(outputs.contains("LINKED_REVIEW_CONTENT"), "{outputs}");
        assert!(!outputs.contains("LINKED_DIRTY_CONTENT"), "{outputs}");
        let pages = research_outputs(requests.last().unwrap());
        let page = pages
            .iter()
            .filter_map(|text| serde_json::from_str::<serde_json::Value>(text).ok())
            .find(|value| value.get("paths").is_some())
            .expect("linked git.glob returned a page");
        assert_eq!(page["workspace_id"], "research-linked");
        assert_eq!(page["commit"], commit);
        assert_eq!(page["paths"], json!(["nested/shared.txt"]));
        assert_eq!(page["eof"], true);
        outputs
    };
    let journal = SqliteRuntimeJournal::open_read_only(&child_db, child_id.clone()).unwrap();
    let before = serde_json::to_string(&crate::ProductView::from_journal(&journal)).unwrap();
    assert!(before.contains("LINKED_REVIEW_CONTENT"));
    assert!(expected.contains("eof: true"));
    drop(journal);
    let requests_before_reopen = observed.lock().unwrap().len();
    let journal = SqliteRuntimeJournal::open_read_only(&child_db, child_id).unwrap();
    assert_eq!(
        serde_json::to_string(&crate::ProductView::from_journal(&journal)).unwrap(),
        before
    );
    assert_eq!(observed.lock().unwrap().len(), requests_before_reopen);
}

#[test]
fn research_child_persists_linked_committed_merge_base_diff_and_reopens() {
    let (fixture, mut runtime, linked, references) = direct_review_roots();
    let root = fixture.0.join("linked");
    let git = |arguments: &[&str]| {
        let output = std::process::Command::new("/usr/bin/git")
            .args(arguments)
            .current_dir(&root)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let identity = ["-c", "user.name=Test", "-c", "user.email=test@example.test"];
    git(&[
        identity[0],
        identity[1],
        identity[2],
        identity[3],
        "commit",
        "-qm",
        "base",
    ]);
    let base = git(&["rev-parse", "HEAD"]);
    git(&["add", "--", "nested/shared.txt"]);
    git(&[
        identity[0],
        identity[1],
        identity[2],
        identity[3],
        "commit",
        "-qm",
        "head",
    ]);
    let head = git(&["rev-parse", "HEAD"]);
    std::fs::write(root.join("nested/shared.txt"), "LINKED_DIRTY_CONTENT").unwrap();

    let child_requests = Arc::new(Mutex::new(Vec::new()));
    let parent_requests = Arc::new(Mutex::new(Vec::new()));
    let registry = scoped_research_registry(
        &fixture,
        &runtime,
        Some(Arc::clone(&linked)),
        references,
        Arc::clone(&child_requests),
        Arc::new(Mutex::new(Vec::new())),
        VecDeque::from([(
            GIT_DIFF_OPERATION,
            json!({"workspace_id":"research-linked","staged":false,"path":"nested/shared.txt","base":"HEAD^","head":"HEAD","merge_base":true}),
        )]),
    );
    runtime.attach_research_registry(registry);
    let mut parent = Script {
        calls: VecDeque::from([(
            RESEARCH_OPERATION,
            json!({"task":"Inspect the committed linked diff.","linked_workspace_id":"research-linked"}),
        )]),
        observed: Arc::clone(&parent_requests),
    };
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut runtime,
        &mut parent,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        CliOptions {
            prompt: Some("Inspect the linked commits through research.".to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(
        exit,
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(&diagnostics)
    );
    let saved = research_tool_result(&runtime);
    assert!(
        saved["summary"]
            .as_str()
            .unwrap()
            .contains("LINKED_REVIEW_CONTENT")
    );
    let captured = {
        let requests = child_requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let diff = git_diff_result_from_context(&requests[1]).unwrap();
        assert!(diff.contains("workspace_id: research-linked"));
        assert!(diff.contains(&format!("baseline: {base}")));
        assert!(diff.contains(&format!("base_ref_commit: {base}")));
        assert!(diff.contains(&format!("head: {head}")));
        assert!(diff.contains("comparison: merge_base"));
        assert!(diff.contains("+LINKED_REVIEW_CONTENT"));
        assert!(!diff.contains("LINKED_DIRTY_CONTENT"));
        assert!(!diff.contains("PRIMARY_REVIEW_CONTENT"));
        diff.to_owned()
    };
    let child_id = SessionId::new(saved["session_id"].as_str().unwrap()).unwrap();
    let child_db = fixture
        .0
        .join("parent.research")
        .join(format!("{}.db", research_child_identity_from_id(&child_id)));
    let journal = SqliteRuntimeJournal::open_read_only(&child_db, child_id.clone()).unwrap();
    let child_view = crate::ProductView::from_journal(&journal);
    let persisted = child_view
        .items
        .iter()
        .find_map(|item| match &item.content {
            crate::ProductViewContent::Tool(tool) if tool.operation == GIT_DIFF_OPERATION => {
                match &tool.outcome {
                    Some(CanonicalToolOutcome::Effect(effect)) => effect
                        .result
                        .as_ref()
                        .map(|result| result.content().as_str()),
                    _ => None,
                }
            }
            _ => None,
        })
        .expect("the child persisted its git.diff result");
    assert_eq!(persisted, captured);
    let child_view = serde_json::to_value(child_view).unwrap();
    drop(journal);
    let child_calls = child_requests.lock().unwrap().len();
    let parent_calls = parent_requests.lock().unwrap().len();
    drop(runtime);

    let primary = Arc::new(
        ManagedWorkspace::open(
            fixture.0.join("workspace"),
            WorkspaceId::new("research-workspace").unwrap(),
        )
        .unwrap(),
    );
    let reopened = SessionRuntime::open_in_workspaces(
        &fixture.0.join("parent.db"),
        WorkspaceHandles::new(primary, Some(linked)),
        SessionId::new("parent").unwrap(),
        &fixture.descriptor(),
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Agents,
    )
    .unwrap();
    assert_eq!(research_tool_result(&reopened), saved);
    let journal = SqliteRuntimeJournal::open_read_only(&child_db, child_id).unwrap();
    assert_eq!(
        serde_json::to_value(crate::ProductView::from_journal(&journal)).unwrap(),
        child_view
    );
    assert_eq!(child_requests.lock().unwrap().len(), child_calls);
    assert_eq!(parent_requests.lock().unwrap().len(), parent_calls);
}

#[test]
fn research_catalog_exposes_root_commit_diff_in_build_and_plan() {
    let fixture = Fixture::new();
    let workspace = Arc::new(
        ManagedWorkspace::open(
            fixture.0.join("workspace"),
            WorkspaceId::new("research-workspace").unwrap(),
        )
        .unwrap(),
    );
    let runtime = SessionRuntime::create_in_workspace(
        &fixture.0.join("research-catalog.db"),
        workspace,
        SessionId::new("research-catalog").unwrap(),
        &fixture.descriptor(),
        BuiltinToolPolicy::Research,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Agents,
    )
    .unwrap();
    for mode in [
        codepursuit_storage::SessionCollaborationMode::Build,
        codepursuit_storage::SessionCollaborationMode::Plan,
    ] {
        let catalog = crate::product::session_tool_directory(&runtime, mode).unwrap();
        let diff = catalog
            .iter()
            .find(|tool| tool.name() == GIT_DIFF_OPERATION)
            .unwrap();
        assert_eq!(
            diff.input_schema()["properties"]["empty_tree"]["type"],
            "boolean"
        );
        assert_eq!(
            diff.input_schema()["properties"]["empty_tree"]["default"],
            false
        );
        assert!(diff.description().contains("empty_tree=true"));
    }
}

fn direct_review_git(root: &std::path::Path, arguments: &[&str]) -> String {
    let output = std::process::Command::new("/usr/bin/git")
        .args(arguments)
        .current_dir(root)
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[test]
fn direct_local_review_reads_staged_gitlink_ignored_by_ordinary_git_diff() {
    fn diff_stdout(request: &ProviderRequest) -> &str {
        let result = git_diff_result_from_context(request).expect("git.diff succeeded");
        result
            .split_once("\n\nstdout:\n")
            .unwrap()
            .1
            .split_once("\n\nstderr:\n")
            .unwrap()
            .0
    }

    let (fixture, mut runtime, linked, references) = direct_review_roots();
    let path = "deps/library";
    let mut pointers = Vec::new();
    for name in ["workspace", "linked"] {
        let root = fixture.0.join(name);
        let git = |args: &[&str]| direct_review_git(&root, args);
        git(&["config", "diff.submodule", "log"]);
        std::fs::write(
            root.join(".gitmodules"),
            "[submodule \"library\"]\n\tpath = deps/library\n\turl = ../library\n\tignore = all\n",
        )
        .unwrap();
        git(&["add", "--", ".gitmodules"]);
        let commit = |message: &str| {
            git(&[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.test",
                "commit",
                "-qm",
                message,
            ]);
        };
        commit("old pointer");
        let old = git(&["rev-parse", "HEAD"]);
        git(&["update-index", "--add", "--cacheinfo", "160000", &old, path]);
        commit("base");
        let new = git(&["rev-parse", "HEAD"]);
        git(&["update-index", "--cacheinfo", "160000", &new, path]);
        assert!(git(&["diff", "--cached", "--", path]).is_empty());
        pointers.push((old, new));
    }

    let linked_diff = json!({"workspace_id":"research-linked", "staged":true, "path":path});
    let primary_diff = json!({"workspace_id":"research-workspace", "staged":true, "path":path});
    let child_requests = Arc::new(Mutex::new(Vec::new()));
    runtime.attach_research_registry(scoped_research_registry(
        &fixture,
        &runtime,
        Some(linked),
        references,
        Arc::clone(&child_requests),
        Arc::new(Mutex::new(Vec::new())),
        VecDeque::from([
            (GIT_DIFF_OPERATION, linked_diff.clone()),
            (GIT_DIFF_OPERATION, primary_diff),
        ]),
    ));

    let parent_requests = Arc::new(Mutex::new(Vec::new()));
    let mut parent = Script {
        calls: VecDeque::from([
            (GIT_DIFF_OPERATION, linked_diff),
            (
                RESEARCH_OPERATION,
                json!({"task":"Inspect the staged gitlink.", "linked_workspace_id":"research-linked"}),
            ),
        ]),
        observed: Arc::clone(&parent_requests),
    };
    let exit = serve_cli(
        &mut runtime,
        &mut parent,
        Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &mut Vec::new(),
        CliOptions {
            prompt: Some("Inspect the staged gitlink.".to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    assert_eq!(diff_stdout(&parent_requests.lock().unwrap()[1]), "");
    {
        let mut requests = child_requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(diff_stdout(&requests[1]), "");
        assert_eq!(diff_stdout(&requests[2]), "");
        requests.clear();
    }

    let adapter = run_direct_review_owner(
        &mut runtime,
        "/review --workspace research-linked --staged --path deps/library",
        None,
        Arc::new(Mutex::new(Vec::new())),
    );
    assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
    let review = runtime.current_review().unwrap();
    assert_eq!(review.started().workspace_id.as_str(), "research-linked");
    assert_eq!(review.started().selected_paths, [path]);
    assert_eq!(review.outcome().unwrap().outcome, EffectOutcome::Applied);
    let requests = child_requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(diff_stdout(&requests[2]), "");
    let patch = diff_stdout(&requests[1]);
    for (sign, pointer) in [("-", &pointers[1].0), ("+", &pointers[1].1)] {
        let expected = format!("{sign}Subproject commit {pointer}");
        assert!(patch.lines().any(|line| line == expected), "{patch}");
    }
}

fn reopened_direct_review_evidence(
    fixture: &Fixture,
    linked: Arc<ManagedWorkspace>,
    started: &ReviewStartedPayload,
    parent_requests: Arc<Mutex<Vec<ProviderRequest>>>,
) -> (crate::ReviewView, serde_json::Value, String, String) {
    let primary = Arc::new(
        ManagedWorkspace::open(
            fixture.0.join("workspace"),
            WorkspaceId::new("research-workspace").unwrap(),
        )
        .unwrap(),
    );
    let mut reopened = SessionRuntime::open_in_workspaces(
        &fixture.0.join("parent.db"),
        WorkspaceHandles::new(primary, Some(linked)),
        SessionId::new("parent").unwrap(),
        &fixture.descriptor(),
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Agents,
    )
    .unwrap();
    assert_eq!(reopened.current_review().unwrap().started(), started);
    let review = reopened
        .product_view()
        .items
        .iter()
        .find_map(|item| match &item.content {
            crate::ProductViewContent::Review(review) => Some((**review).clone()),
            _ => None,
        })
        .unwrap();
    let journal = SqliteRuntimeJournal::open_read_only(
        fixture.0.join("parent.db"),
        SessionId::new("parent").unwrap(),
    )
    .unwrap();
    let exported = crate::export::export_session(&journal);
    let export_json = serde_json::to_value(&exported).unwrap();
    let exported_review = export_json["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["content"]["kind"] == "review")
        .unwrap()["content"]["value"]
        .clone();
    let mut markdown = Vec::new();
    crate::export::write_session_markdown(&mut markdown, &exported).unwrap();
    let markdown = String::from_utf8(markdown).unwrap();
    drop(journal);
    let mut parent = Script {
        calls: VecDeque::new(),
        observed: Arc::clone(&parent_requests),
    };
    let exit = serve_cli(
        &mut reopened,
        &mut parent,
        Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &mut Vec::new(),
        CliOptions {
            prompt: Some("Continue after the review.".to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    let requests = parent_requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let context = format!("{:?}", requests[0]);
    (review, exported_review, markdown, context)
}

#[test]
fn direct_branch_review_keeps_comparison_through_owner_grant_reopen_and_export() {
    use codepursuit_protocol::{ReviewBranchTarget, ReviewComparisonMode};

    for (option, comparison) in [
        ("--base", ReviewComparisonMode::Exact),
        ("--merge-base", ReviewComparisonMode::MergeBase),
    ] {
        let (fixture, mut runtime, linked, references) = direct_review_roots();
        let root = fixture.0.join("linked");
        let git = |arguments: &[&str]| direct_review_git(&root, arguments);
        let primary_root = fixture.0.join("workspace");
        let primary_git = |arguments: &[&str]| direct_review_git(&primary_root, arguments);
        primary_git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "-qm",
            "primary",
        ]);
        let primary_head = primary_git(&["rev-parse", "HEAD"]);
        primary_git(&["branch", "review-head"]);
        primary_git(&["branch", "review-base"]);
        let commit = |message: &str| {
            git(&[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.test",
                "commit",
                "-qm",
                message,
            ]);
        };
        commit("ancestor");
        let ancestor = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-qb", "review-head"]);
        std::fs::write(root.join("nested/shared.txt"), "HEAD_REVIEW_CONTENT\n").unwrap();
        git(&["add", "--", "nested/shared.txt"]);
        commit("head");
        let head = git(&["rev-parse", "HEAD"]);
        assert_ne!(primary_head, head);
        assert_ne!(primary_head, ancestor);
        git(&["checkout", "-qb", "review-base", &ancestor]);
        std::fs::write(root.join("nested/shared.txt"), "BASE_REVIEW_CONTENT\n").unwrap();
        git(&["add", "--", "nested/shared.txt"]);
        commit("base");
        let base_tip = git(&["rev-parse", "HEAD"]);
        let baseline = if comparison == ReviewComparisonMode::Exact {
            &base_tip
        } else {
            &ancestor
        };
        std::fs::write(root.join("nested/shared.txt"), "DIRTY_WORKTREE_CONTENT\n").unwrap();

        let child_requests = Arc::new(Mutex::new(Vec::new()));
        let parent_requests = Arc::new(Mutex::new(Vec::new()));
        let factories = Arc::new(Mutex::new(Vec::new()));
        let registry = scoped_research_registry(
            &fixture,
            &runtime,
            Some(Arc::clone(&linked)),
            Arc::clone(&references),
            Arc::clone(&child_requests),
            Arc::clone(&factories),
            VecDeque::from([(
                GIT_DIFF_OPERATION,
                json!({"workspace_id":"research-linked", "staged":false, "path":"nested/shared.txt", "base":baseline, "head":head, "merge_base":false}),
            )]),
        );
        runtime.attach_research_registry(registry);
        let adapter = run_direct_review_owner(
            &mut runtime,
            &format!(
                "/review --workspace research-linked --branch review-head {option} review-base --path nested"
            ),
            None,
            Arc::clone(&parent_requests),
        );
        assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
        assert!(parent_requests.lock().unwrap().is_empty());
        let started = runtime.current_review().unwrap().started().clone();
        let branch = ReviewBranchTarget {
            base_ref: "review-base".to_owned(),
            head_ref: "review-head".to_owned(),
            comparison,
            base_ref_commit: base_tip.clone(),
        };
        assert_eq!(started.scope, "branch");
        assert_eq!(started.branch.as_ref(), Some(&branch));
        assert_eq!(started.resolved_base.as_deref(), Some(baseline.as_str()));
        assert_eq!(started.resolved_head.as_deref(), Some(head.as_str()));
        assert!(started.target.contains("review-base") && started.target.contains("review-head"));
        assert!(started.target.contains(&base_tip) && started.target.contains(&head));
        assert!(started.target.contains(baseline));
        let diff_arguments = started
            .task
            .lines()
            .find_map(|line| line.strip_prefix("git.diff arguments: "))
            .unwrap();
        let diff_arguments: serde_json::Value = serde_json::from_str(diff_arguments).unwrap();
        assert_eq!(diff_arguments["base"], *baseline);
        assert_eq!(diff_arguments["head"], head);
        assert_eq!(diff_arguments["merge_base"], false);
        let expected_patch = {
            let requests = child_requests.lock().unwrap();
            let diff = git_diff_result_from_context(&requests[1]).unwrap();
            assert!(diff.contains(&format!("baseline: {baseline}")), "{diff}");
            assert!(diff.contains(&format!("head: {head}")), "{diff}");
            assert!(diff.contains("+HEAD_REVIEW_CONTENT"), "{diff}");
            assert!(!diff.contains("DIRTY_WORKTREE_CONTENT"), "{diff}");
            assert_eq!(
                diff.contains("-BASE_REVIEW_CONTENT"),
                comparison == ReviewComparisonMode::Exact,
                "{diff}"
            );
            let version = diff
                .lines()
                .find_map(|line| line.strip_prefix("diff_version: "))
                .unwrap();
            let (_, output) = diff.split_once("\n\nstdout:\n").unwrap();
            let (patch, _) = output.split_once("\n\nstderr:\n").unwrap();
            json!({
                "path": "nested/shared.txt",
                "diff_version": version,
                "kind": "complete",
                "read_bytes": patch.len(),
                "size_bytes": patch.len(),
                "utf8_replacements": 0
            })
        };
        let child_db = fixture.0.join("parent.research").join(format!(
            "{}.db",
            research_child_identity_from_id(&started.child_session_id)
        ));
        let descriptor = SqliteRuntimeJournal::read_session_descriptor(
            &child_db,
            started.child_session_id.clone(),
        )
        .unwrap();
        let descriptor: serde_json::Value =
            serde_json::from_str(descriptor.configuration_snapshot()).unwrap();
        assert_eq!(
            descriptor["grant"]["branch"],
            serde_json::to_value(&branch).unwrap()
        );
        assert_eq!(descriptor["grant"]["resolved_base"], *baseline);
        assert_eq!(descriptor["grant"]["resolved_head"], head);

        let parent_records = runtime.records().to_vec();
        let (child_records, child_turn) = {
            let journal =
                SqliteRuntimeJournal::open_read_only(&child_db, started.child_session_id.clone())
                    .unwrap();
            (
                journal.records().to_vec(),
                journal.projection().current_turn().unwrap().id().clone(),
            )
        };
        let child_calls = child_requests.lock().unwrap().len();
        let factory_calls = factories.lock().unwrap().len();
        assert!(child_calls > 0);
        assert_eq!(factory_calls, 1);
        let assert_status = |runtime: &SessionRuntime, adapter: DirectReviewOwner| {
            assert!(!adapter.started);
            assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
            let (available, lines) = adapter.branch_status.expect("branch status was rendered");
            assert!(available, "{lines:?}");
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("Branch comparison changed")),
                "{lines:?}"
            );
            assert!(
                lines.iter().any(|line| line.contains("research-linked")),
                "{lines:?}"
            );
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("Head (saved)") && line.contains(head.as_str())),
                "{lines:?}"
            );
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("Head (current)") && line.contains(ancestor.as_str())),
                "{lines:?}"
            );
            assert!(
                !lines
                    .iter()
                    .any(|line| line.contains(primary_head.as_str())),
                "{lines:?}"
            );
            assert_eq!(runtime.records(), parent_records.as_slice());
            let journal =
                SqliteRuntimeJournal::open_read_only(&child_db, started.child_session_id.clone())
                    .unwrap();
            assert_eq!(journal.records(), child_records.as_slice());
            assert_eq!(
                journal.projection().current_turn().unwrap().id(),
                &child_turn
            );
            assert!(parent_requests.lock().unwrap().is_empty());
            assert_eq!(child_requests.lock().unwrap().len(), child_calls);
            assert_eq!(factories.lock().unwrap().len(), factory_calls);
        };
        let status_command = format!("/review --status {}", started.child_session_id.as_str());
        git(&["update-ref", "refs/heads/review-head", &ancestor]);
        let adapter = run_direct_review_owner(
            &mut runtime,
            &status_command,
            None,
            Arc::clone(&parent_requests),
        );
        assert_status(&runtime, adapter);

        let primary = runtime.workspace_handle();
        drop(runtime);
        let mut reopened = SessionRuntime::open_in_workspaces(
            &fixture.0.join("parent.db"),
            WorkspaceHandles::new(primary, Some(Arc::clone(&linked))),
            SessionId::new("parent").unwrap(),
            &fixture.descriptor(),
            BuiltinToolPolicy::Coding,
            SessionApproval::AllowOnce,
            WorkspaceInstructionPolicy::Agents,
        )
        .unwrap();
        reopened.attach_research_registry(scoped_research_registry(
            &fixture,
            &reopened,
            Some(Arc::clone(&linked)),
            references,
            Arc::clone(&child_requests),
            Arc::clone(&factories),
            VecDeque::new(),
        ));
        let adapter = run_direct_review_owner(
            &mut reopened,
            &status_command,
            None,
            Arc::clone(&parent_requests),
        );
        assert_status(&reopened, adapter);
        drop(reopened);

        git(&["update-ref", "refs/heads/review-base", &ancestor]);
        let (review, exported_review, markdown, context) = reopened_direct_review_evidence(
            &fixture,
            linked,
            &started,
            Arc::clone(&parent_requests),
        );
        assert_eq!(review.branch.as_ref(), Some(&branch));
        assert_eq!(review.resolved_base.as_deref(), Some(baseline.as_str()));
        assert_eq!(review.target, started.target);
        assert_eq!(
            serde_json::to_value(&review).unwrap()["branch"],
            serde_json::to_value(&branch).unwrap()
        );
        assert_eq!(
            exported_review["branch"],
            serde_json::to_value(&branch).unwrap()
        );
        assert_eq!(exported_review["resolved_base"], *baseline);
        assert_eq!(exported_review["resolved_head"], head);
        let result: serde_json::Value = serde_json::from_str(
            exported_review["result"]["content"]["value"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let coverage = &result["historical_file_coverage"];
        assert_eq!(coverage["patches"], json!([expected_patch]));
        assert_eq!(coverage["omitted_patches"], 0);
        assert_eq!(
            coverage["files"],
            json!([{"path":"nested/shared.txt","selected":true}])
        );
        assert!(markdown.contains(&started.target), "{markdown}");
        assert!(
            context.contains(&format!("base_ref_commit: {base_tip}")),
            "{context}"
        );
        assert!(
            context.contains(&format!("base_ref: {}", branch.base_ref)),
            "{context}"
        );
        assert!(
            context.contains(&format!("head_ref: {}", branch.head_ref)),
            "{context}"
        );
        assert!(
            context.contains(match comparison {
                ReviewComparisonMode::Exact => "comparison: exact",
                ReviewComparisonMode::MergeBase => "comparison: merge_base",
            }),
            "{context}"
        );
        assert!(context.contains(&format!("base: {baseline}")), "{context}");
        assert!(context.contains(&format!("head: {head}")), "{context}");
        assert_eq!(child_requests.lock().unwrap().len(), child_calls);
    }
}

#[test]
fn direct_commit_review_persists_head_across_child_reopen_and_export() {
    let (fixture, mut runtime, linked, references) = direct_review_roots();
    let root = fixture.0.join("linked");
    let git = |arguments: &[&str]| direct_review_git(&root, arguments);
    let commit = [
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.test",
        "commit",
        "-qm",
    ];
    std::fs::create_dir(root.join("history")).unwrap();
    std::fs::write(root.join("history/old_rate.txt"), "HISTORICAL_RATE=200\n").unwrap();
    git(&["add", "--", "history/old_rate.txt"]);
    git(&[
        commit[0], commit[1], commit[2], commit[3], commit[4], commit[5], "base",
    ]);
    let base = git(&["rev-parse", "HEAD"]);
    git(&["add", "--", "nested/shared.txt"]);
    git(&[
        commit[0], commit[1], commit[2], commit[3], commit[4], commit[5], "head",
    ]);
    let head = git(&["rev-parse", "HEAD"]);
    std::fs::write(root.join("nested/shared.txt"), "LINKED_DIRTY_CONTENT").unwrap();
    std::fs::remove_file(root.join("history/old_rate.txt")).unwrap();
    std::fs::write(root.join("history/live_rate.txt"), "LIVE_RATE=999\n").unwrap();

    let child_requests = Arc::new(Mutex::new(Vec::new()));
    let parent_requests = Arc::new(Mutex::new(Vec::new()));
    let registry = scoped_research_registry(
        &fixture,
        &runtime,
        Some(Arc::clone(&linked)),
        references,
        Arc::clone(&child_requests),
        Arc::new(Mutex::new(Vec::new())),
        VecDeque::from([
            (
                GIT_GLOB_OPERATION,
                json!({"workspace_id":"research-linked", "commit":head, "pattern":"history/*.txt"}),
            ),
            (
                GIT_READ_FILE_OPERATION,
                json!({"workspace_id":"research-linked", "commit":head, "path":"$git.glob.first_path"}),
            ),
            (
                GIT_READ_FILE_OPERATION,
                json!({"workspace_id":"research-linked", "commit":head, "path":"nested/shared.txt"}),
            ),
        ]),
    );
    runtime.attach_research_registry(registry);
    let adapter = run_direct_review_owner(
        &mut runtime,
        "/review --workspace research-linked --commit HEAD --path nested",
        None,
        Arc::clone(&parent_requests),
    );
    assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
    assert!(parent_requests.lock().unwrap().is_empty());
    let started = runtime.current_review().unwrap().started().clone();
    assert_eq!(started.resolved_head.as_deref(), Some(head.as_str()));
    assert_eq!(started.resolved_base.as_deref(), Some(base.as_str()));
    assert!(started.target.contains(&head));
    assert!(started.target.contains(&base));
    let requests = child_requests.lock().unwrap();
    let pages = research_outputs(requests.last().unwrap());
    let page = pages
        .iter()
        .filter_map(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        .find(|value| value.get("paths").is_some())
        .expect("review received a git.glob page");
    assert_eq!(page["workspace_id"], "research-linked");
    assert_eq!(page["commit"], head);
    assert_eq!(page["paths"], json!(["history/old_rate.txt"]));
    assert_eq!(page["eof"], true);
    let outputs = research_outputs(requests.last().unwrap()).join("\n");
    assert!(outputs.contains("LINKED_REVIEW_CONTENT"), "{outputs}");
    assert!(outputs.contains("HISTORICAL_RATE=200"), "{outputs}");
    assert!(!outputs.contains("LIVE_RATE=999"), "{outputs}");
    assert!(!outputs.contains("LINKED_DIRTY_CONTENT"), "{outputs}");
    drop(requests);

    let child_db = fixture.0.join("parent.research").join(format!(
        "{}.db",
        research_child_identity_from_id(&started.child_session_id)
    ));
    let descriptor =
        SqliteRuntimeJournal::read_session_descriptor(&child_db, started.child_session_id.clone())
            .unwrap();
    let descriptor: serde_json::Value =
        serde_json::from_str(descriptor.configuration_snapshot()).unwrap();
    assert_eq!(descriptor["grant"]["resolved_head"], head);
    assert_eq!(descriptor["grant"]["resolved_base"], base);

    std::fs::write(root.join("nested/shared.txt"), "NEW_HEAD_CONTENT").unwrap();
    git(&["add", "--", "nested/shared.txt"]);
    git(&[
        commit[0], commit[1], commit[2], commit[3], commit[4], commit[5], "new head",
    ]);
    assert_ne!(git(&["rev-parse", "HEAD"]), head);

    drop(runtime);
    let (review, exported_review, markdown, context) =
        reopened_direct_review_evidence(&fixture, linked, &started, Arc::clone(&parent_requests));
    assert_eq!(
        serde_json::to_value(&review).unwrap()["resolved_head"],
        head
    );
    assert_eq!(exported_review["resolved_head"], head);
    let result: serde_json::Value =
        serde_json::from_str(review.result.as_ref().unwrap().content().as_str()).unwrap();
    let exported_result: serde_json::Value = serde_json::from_str(
        exported_review["result"]["content"]["value"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let coverage = &result["historical_file_coverage"];
    assert_eq!(&exported_result["historical_file_coverage"], coverage);
    assert_eq!(coverage["omitted_paths"], 0);
    let rows = coverage["files"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for (path, selected, bytes) in [
        ("nested/shared.txt", true, "LINKED_REVIEW_CONTENT".len()),
        ("history/old_rate.txt", false, "HISTORICAL_RATE=200\n".len()),
    ] {
        let row = rows.iter().find(|row| row["path"] == path).unwrap();
        assert_eq!(row["selected"], selected);
        assert_eq!(
            row["head"],
            json!({"kind":"complete","read_bytes":bytes,"size_bytes":bytes})
        );
        assert!(row.get("base").is_none());
    }
    let heading = markdown
        .lines()
        .find(|line| line.starts_with("### Review · "))
        .unwrap();
    assert!(heading.contains(&head), "{markdown}");
    assert!(heading.contains(&base), "{markdown}");
    assert!(
        !markdown.contains(&format!("Resolved base: {base}")),
        "{markdown}"
    );
    assert!(context.contains(&format!("head: {head}")), "{context}");
}

#[test]
fn direct_review_owner_uses_linked_git_and_read_scope_and_recovers_root_context() {
    let (fixture, mut runtime, linked, references) = direct_review_roots();
    let child_requests = Arc::new(Mutex::new(Vec::new()));
    let parent_requests = Arc::new(Mutex::new(Vec::new()));
    let factories = Arc::new(Mutex::new(Vec::new()));
    let registry = scoped_research_registry(
        &fixture,
        &runtime,
        Some(Arc::clone(&linked)),
        references,
        Arc::clone(&child_requests),
        Arc::clone(&factories),
        VecDeque::from([
            (
                GIT_DIFF_OPERATION,
                json!({"workspace_id":"research-linked", "staged":false, "path":"nested/shared.txt"}),
            ),
            (
                WORKSPACE_READ_OPERATION,
                json!({"workspace_id":"research-linked", "path":"nested/shared.txt"}),
            ),
            (
                WORKSPACE_READ_OPERATION,
                json!({"path":"nested/shared.txt"}),
            ),
            (
                WORKSPACE_READ_OPERATION,
                json!({"workspace_id":"research-linked", "path":"nested/AGENTS.md"}),
            ),
            (
                REFERENCE_READ_OPERATION,
                json!({"reference":"library", "path":"nested/shared.txt"}),
            ),
        ]),
    );
    runtime.attach_research_registry(registry);
    let adapter = run_direct_review_owner(
        &mut runtime,
        "/review --workspace research-linked --path nested check changes",
        None,
        Arc::clone(&parent_requests),
    );
    assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
    assert!(parent_requests.lock().unwrap().is_empty());
    assert_eq!(*factories.lock().unwrap(), vec![Vec::<String>::new()]);
    let review = runtime.current_review().unwrap();
    let started = review.started().clone();
    assert_eq!(started.workspace_id.as_str(), "research-linked");
    assert!(
        started
            .selected_paths
            .contains(&"nested/shared.txt".to_owned())
    );
    assert!(
        started
            .selected_paths
            .contains(&"nested/linked-only.txt".to_owned())
    );
    assert!(
        !started
            .selected_paths
            .contains(&"nested/primary-only.txt".to_owned())
    );
    assert!(
        started
            .task
            .contains("\"workspace_id\":\"research-linked\"")
    );
    assert_eq!(review.outcome().unwrap().outcome, EffectOutcome::Applied);
    {
        let requests = child_requests.lock().unwrap();
        assert_eq!(requests.len(), 6);
        let diff = git_diff_result_from_context(&requests[1]).unwrap();
        assert!(diff.contains("LINKED_REVIEW_CONTENT"), "{diff}");
        assert!(!diff.contains("PRIMARY_REVIEW_CONTENT"), "{diff}");
        let outputs = research_outputs(requests.last().unwrap()).join("\n");
        assert!(outputs.contains("LINKED_REVIEW_CONTENT"), "{outputs}");
        assert!(outputs.contains("PRIMARY_REVIEW_CONTENT"), "{outputs}");
        assert!(
            outputs.contains("workspace_id: research-linked"),
            "{outputs}"
        );
        assert!(!outputs.contains("REFERENCE_CONTENT"), "{outputs}");
        let instructions = research_project_instructions(requests.last().unwrap());
        assert!(instructions.contains("PRIMARY_ROOT_RULE"), "{instructions}");
        assert!(
            !instructions.contains("LINKED_NESTED_RULE"),
            "{instructions}"
        );
    }
    for (root, marker) in [
        ("workspace", "PRIMARY_REVIEW_CONTENT"),
        ("linked", "LINKED_REVIEW_CONTENT"),
    ] {
        assert_eq!(
            std::fs::read_to_string(fixture.0.join(root).join("nested/shared.txt")).unwrap(),
            marker
        );
    }
    let child_db = fixture.0.join("parent.research").join(format!(
        "{}.db",
        research_child_identity_from_id(&started.child_session_id)
    ));
    let child_descriptor =
        SqliteRuntimeJournal::read_session_descriptor(&child_db, started.child_session_id.clone())
            .unwrap();
    let descriptor: serde_json::Value =
        serde_json::from_str(child_descriptor.configuration_snapshot()).unwrap();
    assert_eq!(descriptor["grant"]["workspace_id"], "research-linked");
    assert_eq!(
        descriptor["grant"]["root_grant"]["linked_workspace"]["id"],
        "research-linked"
    );
    assert_eq!(
        descriptor["grant"]["root_grant"]["linked_workspace"]["root_identity"],
        json!(linked.binding().root_identity().as_bytes())
    );
    assert_eq!(descriptor["grant"]["root_grant"]["references"], json!([]));
    assert!(descriptor["grant"].get("resolved_head").is_none());

    drop(runtime);
    let primary = Arc::new(
        ManagedWorkspace::open(
            fixture.0.join("workspace"),
            WorkspaceId::new("research-workspace").unwrap(),
        )
        .unwrap(),
    );
    let mut reopened = SessionRuntime::open_in_workspaces(
        &fixture.0.join("parent.db"),
        WorkspaceHandles::new(primary, Some(linked)),
        SessionId::new("parent").unwrap(),
        &fixture.descriptor(),
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Agents,
    )
    .unwrap();
    assert_eq!(reopened.current_review().unwrap().started(), &started);
    let view = reopened.product_view();
    let view_json = serde_json::to_value(&view).unwrap();
    assert!(
        view_json
            .to_string()
            .contains("\"workspace_id\":\"research-linked\"")
    );
    let journal = SqliteRuntimeJournal::open_read_only(
        fixture.0.join("parent.db"),
        SessionId::new("parent").unwrap(),
    )
    .unwrap();
    let exported = crate::export::export_session(&journal);
    assert!(
        serde_json::to_string(&exported)
            .unwrap()
            .contains("\"workspace_id\":\"research-linked\"")
    );
    let mut markdown = Vec::new();
    crate::export::write_session_markdown(&mut markdown, &exported).unwrap();
    assert!(
        String::from_utf8(markdown)
            .unwrap()
            .contains("Workspace: research-linked")
    );
    drop(journal);
    let mut parent = Script {
        calls: VecDeque::new(),
        observed: Arc::clone(&parent_requests),
    };
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut reopened,
        &mut parent,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        CliOptions {
            prompt: Some("Continue after the review.".to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(
        exit,
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(&diagnostics)
    );
    let requests = parent_requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(format!("{:?}", requests[0]).contains("workspace_id: research-linked"));
}

#[test]
fn direct_review_default_and_explicit_primary_do_not_grant_linked() {
    for input in [
        "/review --path nested",
        "/review --workspace research-workspace --path nested",
    ] {
        let (fixture, mut runtime, linked, references) = direct_review_roots();
        let child_requests = Arc::new(Mutex::new(Vec::new()));
        let factories = Arc::new(Mutex::new(Vec::new()));
        runtime.attach_research_registry(scoped_research_registry(
            &fixture,
            &runtime,
            Some(linked),
            references,
            Arc::clone(&child_requests),
            Arc::clone(&factories),
            VecDeque::from([
                (
                    WORKSPACE_READ_OPERATION,
                    json!({"workspace_id":"research-linked", "path":"nested/shared.txt"}),
                ),
                (
                    WORKSPACE_READ_OPERATION,
                    json!({"path":"nested/shared.txt"}),
                ),
            ]),
        ));
        let parent_requests = Arc::new(Mutex::new(Vec::new()));
        let adapter =
            run_direct_review_owner(&mut runtime, input, None, Arc::clone(&parent_requests));
        assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
        assert!(parent_requests.lock().unwrap().is_empty());
        let review = runtime.current_review().unwrap();
        assert_eq!(review.started().workspace_id.as_str(), "research-workspace");
        assert!(
            review
                .started()
                .selected_paths
                .contains(&"nested/primary-only.txt".to_owned())
        );
        assert!(
            !review
                .started()
                .selected_paths
                .contains(&"nested/linked-only.txt".to_owned())
        );
        assert_eq!(review.outcome().unwrap().outcome, EffectOutcome::Applied);
        let child_id = review.started().child_session_id.clone();
        let db = fixture
            .0
            .join("parent.research")
            .join(format!("{}.db", research_child_identity_from_id(&child_id)));
        let journal = SqliteRuntimeJournal::open_read_only(&db, child_id).unwrap();
        let view = serde_json::to_string(&crate::ProductView::from_journal(&journal)).unwrap();
        assert!(view.contains("PRIMARY_REVIEW_CONTENT"), "{view}");
        assert!(!view.contains("LINKED_REVIEW_CONTENT"), "{view}");
        assert!(
            view.contains("denied") || view.contains("rejected"),
            "{view}"
        );
        let descriptor: serde_json::Value = serde_json::from_str(
            journal
                .session_descriptor()
                .unwrap()
                .configuration_snapshot(),
        )
        .unwrap();
        assert!(descriptor["grant"]["root_grant"]["linked_workspace"].is_null());
        assert_eq!(descriptor["grant"]["root_grant"]["references"], json!([]));
    }
}

#[test]
fn direct_review_unknown_reference_missing_and_removed_roots_do_not_create_provider() {
    let (fixture, mut runtime, linked, references) = direct_review_roots();
    let child_requests = Arc::new(Mutex::new(Vec::new()));
    let factories = Arc::new(Mutex::new(Vec::new()));
    runtime.attach_research_registry(scoped_research_registry(
        &fixture,
        &runtime,
        Some(Arc::clone(&linked)),
        Arc::clone(&references),
        Arc::clone(&child_requests),
        Arc::clone(&factories),
        VecDeque::new(),
    ));
    let parent_requests = Arc::new(Mutex::new(Vec::new()));
    for input in [
        "/review --workspace unknown".to_owned(),
        "/review --workspace library".to_owned(),
        format!("/review --workspace {}", fixture.0.join("linked").display()),
    ] {
        let adapter =
            run_direct_review_owner(&mut runtime, &input, None, Arc::clone(&parent_requests));
        assert!(!adapter.started);
        assert!(
            adapter
                .problems
                .iter()
                .any(|problem| problem.contains("Workspace ID is not available")),
            "{:?}",
            adapter.problems
        );
        assert!(runtime.current_review().is_none());
    }
    let adapter = run_direct_review_owner(
        &mut runtime,
        "/review --workspace research-linked --path nested",
        Some(fixture.0.join("linked")),
        Arc::clone(&parent_requests),
    );
    assert!(adapter.started);
    let review = runtime.current_review().unwrap();
    assert_eq!(review.started().workspace_id.as_str(), "research-linked");
    let outcome = review.outcome().unwrap();
    assert_eq!(outcome.outcome, EffectOutcome::Failed);
    let result: serde_json::Value =
        serde_json::from_str(outcome.result.as_ref().unwrap().content().as_str()).unwrap();
    assert!(
        result["summary"]
            .as_str()
            .unwrap()
            .contains("Could not start direct review child")
    );
    assert_eq!(result["model_requests"], 0);
    assert_eq!(result["usage"], json!([]));
    assert!(factories.lock().unwrap().is_empty());
    assert!(child_requests.lock().unwrap().is_empty());
    assert!(parent_requests.lock().unwrap().is_empty());

    let missing_fixture = Fixture::new();
    let mut missing_runtime = missing_fixture.runtime();
    let (missing_linked, missing_refs) = scoped_research_roots(&missing_fixture);
    let missing_factories = Arc::new(Mutex::new(Vec::new()));
    missing_runtime.attach_research_registry(scoped_research_registry(
        &missing_fixture,
        &missing_runtime,
        Some(missing_linked),
        missing_refs,
        Arc::clone(&child_requests),
        Arc::clone(&missing_factories),
        VecDeque::new(),
    ));
    let adapter = run_direct_review_owner(
        &mut missing_runtime,
        "/review --workspace research-linked",
        None,
        Arc::clone(&parent_requests),
    );
    assert!(!adapter.started);
    assert!(
        adapter
            .problems
            .iter()
            .any(|problem| problem.contains("Workspace ID is not available")),
        "{:?}",
        adapter.problems
    );
    assert!(missing_factories.lock().unwrap().is_empty());
    assert!(parent_requests.lock().unwrap().is_empty());
}

fn direct_review_views(runtime: &SessionRuntime) -> Vec<crate::ReviewView> {
    runtime
        .product_view()
        .items
        .iter()
        .filter_map(|item| match &item.content {
            crate::ProductViewContent::Review(review) => Some((**review).clone()),
            _ => None,
        })
        .collect()
}

fn direct_review_result(review: &crate::ReviewView) -> serde_json::Value {
    serde_json::from_str(review.result.as_ref().unwrap().content().as_str()).unwrap()
}

struct ReviewSummaryScript {
    inner: Script,
    summary: &'static str,
    second_summary: Option<&'static str>,
}

impl ProviderPort for ReviewSummaryScript {
    fn send(&mut self, request: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        let mut events = self.inner.send(request)?;
        for event in &mut events {
            if let ProviderEvent::AssistantTextDelta { fragment, .. } = event {
                *fragment = self.summary.to_owned();
            }
        }
        if let (
            Some(second_summary),
            Some(ProviderEvent::AssistantItemStarted { attempt_id, .. }),
        ) = (self.second_summary, events.first())
        {
            let attempt_id = attempt_id.clone();
            let second = AssistantItemId::new("second-summary").unwrap();
            let accepted = events
                .iter()
                .position(|event| matches!(event, ProviderEvent::AssistantProposalAccepted { .. }))
                .unwrap();
            events.splice(
                accepted..accepted,
                [
                    ProviderEvent::AssistantItemStarted {
                        attempt_id: attempt_id.clone(),
                        assistant_item_id: second.clone(),
                    },
                    ProviderEvent::AssistantTextDelta {
                        attempt_id: attempt_id.clone(),
                        assistant_item_id: second.clone(),
                        fragment: second_summary.to_owned(),
                    },
                    ProviderEvent::AssistantItemFinalized {
                        attempt_id,
                        assistant_item_id: second.clone(),
                    },
                ],
            );
            let ProviderEvent::AssistantProposalAccepted {
                assistant_item_ids, ..
            } = &mut events[accepted + 3]
            else {
                unreachable!()
            };
            assistant_item_ids.push(second);
        }
        Ok(events)
    }

    fn cancel(
        &mut self,
        attempt_id: &ModelAttemptId,
    ) -> Result<codepursuit_core::ProviderCancellationOutcome, RuntimePortError> {
        self.inner.cancel(attempt_id)
    }
}

impl CancellableProviderPort for ReviewSummaryScript {
    type Cancellation = ProcessCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        self.inner.prepare_dispatch()
    }

    fn set_tool_directory(
        &mut self,
        tools: Vec<codepursuit_providers::ProviderToolDefinition>,
    ) -> Result<(), RuntimePortError> {
        self.inner.set_tool_directory(tools)
    }
}

#[test]
fn direct_base_review_tracks_selected_untracked_reads_separately_from_patches() {
    fn field<'a>(page: &'a str, name: &str) -> &'a str {
        let prefix = format!("{name}: ");
        page.split_once("\n\n")
            .unwrap()
            .0
            .lines()
            .find_map(|line| line.strip_prefix(prefix.as_str()))
            .unwrap_or_else(|| panic!("missing {name} in {page}"))
    }

    fn assert_span(page: &str, offset: usize, returned: usize, size: usize) {
        for (name, expected) in [
            ("byte_offset", offset),
            ("returned_bytes", returned),
            ("size_bytes", size),
        ] {
            assert_eq!(
                field(page, name).parse::<usize>().unwrap(),
                expected,
                "{page}"
            );
        }
    }

    let (fixture, mut runtime, linked, references) = direct_review_roots();
    let root = fixture.0.join("linked");
    let primary = fixture.0.join("workspace");
    for directory in [&root, &primary] {
        std::fs::create_dir(directory.join("selected")).unwrap();
    }
    let git = |arguments: &[&str]| direct_review_git(&root, arguments);
    let commit = |message: &str| {
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "-qm",
            message,
        ]);
    };
    let path = "selected/recreated.txt";
    std::fs::write(root.join(path), "ORIGINAL_TRACKED_CONTENT\n").unwrap();
    git(&["add", "--", path]);
    commit("base");
    let baseline = git(&["rev-parse", "HEAD"]);
    git(&["rm", "-q", "--", path]);
    commit("delete");
    std::fs::create_dir(root.join("selected")).unwrap();

    let prefix = "first\n";
    let line = "中间🙂\r\n";
    let content = format!("{prefix}{line}tail");
    let complete = "complete\r\nfile\n";
    let other_root = "PRIMARY_ONLY_CONTENT\n";
    for (relative, body) in [
        (path, content.as_str()),
        ("selected/complete.txt", complete),
        ("selected/metadata.txt", "metadata only\n"),
        ("selected/unread.txt", "not read\n"),
    ] {
        std::fs::write(root.join(relative), body).unwrap();
    }
    std::fs::write(primary.join(path), other_root).unwrap();

    let requests = Arc::new(Mutex::new(Vec::new()));
    let parents = Arc::new(Mutex::new(Vec::new()));
    runtime.attach_research_registry(scoped_research_registry(
        &fixture,
        &runtime,
        Some(linked),
        references,
        Arc::clone(&requests),
        Arc::new(Mutex::new(Vec::new())),
        VecDeque::from([
            (
                GIT_DIFF_OPERATION,
                json!({"workspace_id":"research-linked", "staged":false,
                    "path":path, "base":baseline}),
            ),
            (
                WORKSPACE_READ_OPERATION,
                json!({"workspace_id":"research-workspace", "path":path}),
            ),
            (
                WORKSPACE_READ_OPERATION,
                json!({"workspace_id":"research-linked", "path":path,
                    "line_start":2, "line_count":1}),
            ),
            (
                WORKSPACE_READ_OPERATION,
                json!({"workspace_id":"research-linked", "path":path,
                    "byte_offset":0, "byte_count":4}),
            ),
            (
                WORKSPACE_READ_OPERATION,
                json!({"workspace_id":"research-linked", "path":"selected/complete.txt",
                    "byte_offset":0}),
            ),
            (
                WORKSPACE_READ_OPERATION,
                json!({"workspace_id":"research-linked", "path":"selected/metadata.txt",
                    "metadata_only":true}),
            ),
            (
                WORKSPACE_READ_OPERATION,
                json!({"workspace_id":"research-linked", "path":"nested/linked-only.txt"}),
            ),
        ]),
    ));
    let adapter = run_direct_review_owner(
        &mut runtime,
        "/review --workspace research-linked --base HEAD^ --path selected",
        None,
        Arc::clone(&parents),
    );
    assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
    assert!(parents.lock().unwrap().is_empty());
    let review = runtime.current_review().unwrap();
    let started = review.started();
    assert_eq!(started.workspace_id.as_str(), "research-linked");
    assert_eq!(started.resolved_base.as_deref(), Some(baseline.as_str()));
    let selected = started
        .task
        .lines()
        .find_map(|line| line.strip_prefix("Selected files (JSON): "))
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(selected).unwrap(),
        json!([
            {"path":"selected/complete.txt", "status":"??"},
            {"path":"selected/metadata.txt", "status":"??"},
            {"path":path, "status":"D+??"},
            {"path":"selected/unread.txt", "status":"??"},
        ])
    );
    assert_eq!(review.outcome().unwrap().outcome, EffectOutcome::Applied);

    let (expected_patch, read_version, complete_version) = {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 8);
        let diff = git_diff_result_from_context(&requests[1]).unwrap();
        let header = crate::git_diff::DiffPageHeader::parse(diff, "research-linked").unwrap();
        assert_eq!(header.field("baseline"), Some(baseline.as_str()));
        assert_eq!(header.offset, 0);
        let (_, streams) = diff.split_once("\n\nstdout:\n").unwrap();
        let (stdout, _) = streams.split_once("\n\nstderr:\n").unwrap();
        assert!(stdout.contains("-ORIGINAL_TRACKED_CONTENT\n"), "{diff}");
        assert!(!stdout.contains("中间🙂"), "{diff}");
        assert!(!stdout.contains("PRIMARY_ONLY_CONTENT"), "{diff}");
        assert_eq!(header.returned, stdout.len() as u64);
        assert_eq!(header.returned, header.size);
        let expected_patch = json!({
            "path":path, "diff_version":header.field("diff_version").unwrap(),
            "kind":"complete", "read_bytes":header.returned, "size_bytes":header.size,
            "utf8_replacements":header.utf8_replacements,
        });

        let page = |index: usize| research_outputs(&requests[index]).pop().unwrap();
        let primary_page = page(2);
        let line_page = page(3);
        let byte_page = page(4);
        let complete_page = page(5);
        let metadata_page = page(6);
        let outside_page = page(7);
        assert_eq!(field(&primary_page, "workspace_id"), "research-workspace");
        assert_eq!(
            primary_page.split_once("\n\n").unwrap().1,
            format!("1: {other_root}")
        );
        assert_span(&primary_page, 0, other_root.len(), other_root.len());
        assert_eq!(field(&line_page, "workspace_id"), "research-linked");
        assert_eq!(
            line_page.split_once("\n\n").unwrap().1,
            format!("2: {line}")
        );
        assert_span(&line_page, prefix.len(), line.len(), content.len());
        assert_eq!(byte_page.split_once("\n\n").unwrap().1, "firs");
        assert_span(&byte_page, 0, 4, content.len());
        assert_eq!(complete_page.split_once("\n\n").unwrap().1, complete);
        assert_span(&complete_page, 0, complete.len(), complete.len());
        assert!(
            metadata_page.contains("metadata_only: true"),
            "{metadata_page}"
        );
        assert!(
            outside_page.contains("LINKED_REVIEW_CONTENT"),
            "{outside_page}"
        );
        let version = field(&line_page, "read_version").to_owned();
        assert_eq!(field(&byte_page, "read_version"), version);
        assert_ne!(field(&primary_page, "read_version"), version);
        (
            expected_patch,
            version,
            field(&complete_page, "read_version").to_owned(),
        )
    };
    let result = direct_review_result(&direct_review_views(&runtime).pop().unwrap());
    assert_eq!(result["tool_calls"], 7);
    assert_eq!(
        result["mutable_patch_coverage"],
        json!({"patches":[expected_patch], "omitted_patches":0})
    );
    let coverage = &result["untracked_file_coverage"];
    assert_eq!(coverage["omitted_files"], 0);
    let files = coverage["files"].as_array().unwrap();
    let rows: BTreeMap<_, _> = files
        .iter()
        .map(|row| (row["path"].as_str().unwrap(), row))
        .collect();
    assert_eq!(files.len(), 4);
    assert_eq!(rows.len(), 4);
    assert_eq!(
        rows["selected/complete.txt"],
        &json!({"path":"selected/complete.txt", "kind":"complete",
            "read_version":complete_version, "read_bytes":complete.len(),
            "size_bytes":complete.len()})
    );
    for path in ["selected/metadata.txt", "selected/unread.txt"] {
        assert_eq!(rows[path], &json!({"path":path, "kind":"no_record"}));
    }
    assert_eq!(
        rows[path],
        &json!({"path":path, "kind":"partial", "read_version":read_version,
            "read_bytes":4 + line.len(), "size_bytes":content.len(),
            "read_ranges":[[0,4],[prefix.len(),prefix.len() + line.len()]]})
    );
}

#[test]
fn direct_base_review_rechecks_fixed_refund_with_current_turn_coverage() {
    const PATH: &str = "billing/refund.py";
    const PREVIOUS: &str = "billing/previous.txt";
    const LATER: &str = "billing/later.txt";
    const CORRECT: &str = "def refund_cents(unused_units):\n    \"\"\"Refund every unused unit at 250 cents.\"\"\"\n    return unused_units * 250\n";
    const INCORRECT: &str = "def refund_cents(unused_units):\n    \"\"\"Refund every unused unit at 250 cents.\"\"\"\n    return unused_units + 250\n";
    const LEGACY_REFUND: &str = "[P1] billing/refund.py:3 adds instead of multiplying; 12 units refund 262 rather than 3000 cents.";
    const NUMBERED_REFUND: &str = "[F1] [P1] billing/refund.py:3 adds instead of multiplying; 12 units refund 262 rather than 3000 cents.";
    const NEW_SUMMARY: &str = "billing/refund.py:3 is unverified: the current body multiplies, but the refund cases still need checking.";
    const FEE_CORRECT: &str = "\ndef fee_cents(amount):\n    \"\"\"Cap fees at 500 cents.\"\"\"\n    return min(amount, 500)\n";
    const FEE_INCORRECT: &str = "\ndef fee_cents(amount):\n    \"\"\"Cap fees at 500 cents.\"\"\"\n    return max(amount, 500)\n";
    const OLD_FEE: &str =
        "[F2] [P2] billing/refund.py:7 uses max instead of min; a 100-cent fee becomes 500 cents.";
    const FEE_STILL_PRESENT: &str =
        "[F2 still present] billing/refund.py:8 returns 500 cents for a 100-cent fee.";
    const REFUND_FIXED: &str =
        "[F1 resolved] billing/refund.py:4 now refunds 3000 cents for 12 units.";

    fn field<'a>(page: &'a str, name: &str) -> &'a str {
        let prefix = format!("{name}: ");
        page.split_once("\n\n")
            .unwrap()
            .0
            .lines()
            .find_map(|line| line.strip_prefix(prefix.as_str()))
            .unwrap_or_else(|| panic!("missing {name} in {page}"))
    }

    fn assert_child_messages(view: &crate::ProductView, turn: &TurnId, expected: [&str; 2]) {
        let messages: Vec<_> = view
            .items
            .iter()
            .filter_map(|item| match &item.content {
                crate::ProductViewContent::Assistant {
                    turn_id,
                    attempt_id,
                    assistant_item_id,
                    text,
                } if turn_id == turn => Some((attempt_id, assistant_item_id, text.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].0, messages[1].0);
        assert_ne!(messages[0].1, messages[1].1);
        assert_eq!([messages[0].2, messages[1].2], expected);
    }

    // The recreated case matches the deletion plus untracked replacement in
    // the refund review. The tracked single-finding case becomes clean on repair.
    for (recreated, multiple) in [(true, false), (false, false), (false, true)] {
        let base_body = format!("{CORRECT}{}", if multiple { FEE_CORRECT } else { "" });
        let old_body = format!("{INCORRECT}{}", if multiple { FEE_INCORRECT } else { "" });
        let (old_refund, new_body) = if multiple {
            (
                NUMBERED_REFUND,
                format!("# Billing rules\n{CORRECT}{FEE_INCORRECT}"),
            )
        } else {
            (LEGACY_REFUND, CORRECT.to_owned())
        };
        let (fixture, mut runtime, linked, references) = direct_review_roots();
        let root = fixture.0.join("linked");
        let primary = fixture.0.join("workspace");
        std::fs::create_dir(root.join("billing")).unwrap();
        std::fs::create_dir(primary.join("billing")).unwrap();
        std::fs::write(root.join(PATH), &base_body).unwrap();
        std::fs::write(primary.join(PATH), "WRONG_WORKSPACE_ROOT\n").unwrap();
        let git = |arguments: &[&str]| direct_review_git(&root, arguments);
        let commit = |message: &str| {
            git(&[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.test",
                "commit",
                "-qm",
                message,
            ]);
        };
        git(&["add", "--", PATH]);
        commit("base");
        let baseline = git(&["rev-parse", "HEAD"]);
        if recreated {
            git(&["rm", "-q", "--", PATH]);
            commit("delete refund");
            std::fs::create_dir_all(root.join("billing")).unwrap();
            std::fs::write(root.join(PREVIOUS), "previous full body\n").unwrap();
        }
        std::fs::write(root.join(PATH), &old_body).unwrap();

        let requests = Arc::new(Mutex::new(Vec::new()));
        let parents = Arc::new(Mutex::new(Vec::new()));
        let registry = |runtime: &SessionRuntime,
                        calls: VecDeque<(&'static str, serde_json::Value)>,
                        summary: &'static str,
                        second_summary: Option<&'static str>| {
            let observed = Arc::clone(&requests);
            Arc::new(
                ResearchRegistry::new(
                    runtime.workspace_handle(),
                    fixture.0.join("parent.research"),
                    runtime.projection().session_id().clone(),
                    fixture.descriptor(),
                    WorkspaceInstructionPolicy::Agents,
                    move |_, _, _, _| {
                        Ok(Box::new(ReviewSummaryScript {
                            inner: Script {
                                calls: calls.clone(),
                                observed: Arc::clone(&observed),
                            },
                            summary,
                            second_summary,
                        }))
                    },
                )
                .with_roots(Some(Arc::clone(&linked)), Arc::clone(&references)),
            )
        };
        let mut calls = VecDeque::from([
            (
                GIT_DIFF_OPERATION,
                json!({"workspace_id":"research-linked", "staged":false,
                    "path":PATH, "base":baseline}),
            ),
            (
                WORKSPACE_READ_OPERATION,
                json!({"workspace_id":"research-linked", "path":PATH, "byte_offset":0}),
            ),
        ]);
        if recreated {
            calls.push_back((
                WORKSPACE_READ_OPERATION,
                json!({"workspace_id":"research-linked", "path":PREVIOUS, "byte_offset":0}),
            ));
        }
        runtime.attach_research_registry(registry(
            &runtime,
            calls,
            old_refund,
            multiple.then_some(OLD_FEE),
        ));
        let selected_path = if recreated { "billing" } else { PATH };
        let adapter = run_direct_review_owner(
            &mut runtime,
            &format!(
                "/review --workspace research-linked --base {baseline} --path {selected_path} inspect refunds"
            ),
            None,
            Arc::clone(&parents),
        );
        assert!(adapter.started, "{:?}", adapter.problems);
        assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
        let original = runtime.current_review().unwrap().started().clone();
        assert_eq!(original.workspace_id.as_str(), "research-linked");
        assert_eq!(original.resolved_base.as_deref(), Some(baseline.as_str()));
        assert_eq!(
            original.selected_paths,
            if recreated {
                vec![PREVIOUS, PATH]
            } else {
                vec![PATH]
            }
        );
        assert_eq!(
            runtime.current_review().unwrap().outcome().unwrap().outcome,
            EffectOutcome::Applied
        );
        let original_view = direct_review_views(&runtime).pop().unwrap();
        let original_result = direct_review_result(&original_view);
        let original_index = runtime
            .product_view()
            .items
            .into_iter()
            .find_map(|item| {
                matches!(item.content, crate::ProductViewContent::Review(ref review)
                if review.turn_id == original.turn_id)
                .then_some(item.ledger_index)
            })
            .unwrap();
        if multiple {
            assert_eq!(original_result["finding_count"], 2);
            assert_eq!(
                original_result["summary"],
                format!("{old_refund}\n\n{OLD_FEE}")
            );
        } else {
            assert!(original_result.get("finding_count").is_none());
            assert_eq!(original_result["summary"], old_refund);
        }
        let (old_version, old_patch_version, first_request_count) = {
            let observed = requests.lock().unwrap();
            assert_eq!(observed.len(), if recreated { 4 } else { 3 });
            let diff = git_diff_result_from_context(&observed[1]).unwrap();
            let header = crate::git_diff::DiffPageHeader::parse(diff, "research-linked").unwrap();
            assert_eq!(header.field("baseline"), Some(baseline.as_str()));
            assert!(diff.contains("-    return unused_units * 250"), "{diff}");
            if !recreated {
                assert!(diff.contains("+    return unused_units + 250"), "{diff}");
            }
            if multiple {
                assert!(diff.contains("-    return min(amount, 500)"), "{diff}");
                assert!(diff.contains("+    return max(amount, 500)"), "{diff}");
            }
            assert_eq!(header.returned, header.size);
            let patch_version = header.field("diff_version").unwrap().to_owned();
            let page = research_outputs(&observed[2]).pop().unwrap();
            assert_eq!(field(&page, "workspace_id"), "research-linked");
            assert_eq!(field(&page, "path"), PATH);
            assert_eq!(field(&page, "returned_bytes"), old_body.len().to_string());
            assert_eq!(field(&page, "size_bytes"), old_body.len().to_string());
            assert_eq!(page.split_once("\n\n").unwrap().1, old_body);
            assert!(!page.contains("WRONG_WORKSPACE_ROOT"));
            if recreated {
                let previous_page = research_outputs(&observed[3]).pop().unwrap();
                assert_eq!(field(&previous_page, "path"), PREVIOUS);
                assert_eq!(
                    previous_page.split_once("\n\n").unwrap().1,
                    "previous full body\n"
                );
            }
            (
                field(&page, "read_version").to_owned(),
                patch_version,
                observed.len(),
            )
        };
        let old_patches = original_result["mutable_patch_coverage"]["patches"]
            .as_array()
            .unwrap();
        assert_eq!(old_patches.len(), 1);
        assert_eq!(old_patches[0]["path"], PATH);
        assert_eq!(old_patches[0]["kind"], "complete");
        assert_eq!(old_patches[0]["diff_version"], old_patch_version);
        if recreated {
            let files = original_result["untracked_file_coverage"]["files"]
                .as_array()
                .unwrap();
            assert_eq!(files.len(), 2);
            for path in [PATH, PREVIOUS] {
                assert_eq!(
                    files.iter().find(|row| row["path"] == path).unwrap()["kind"],
                    "complete"
                );
            }
            assert_eq!(
                files.iter().find(|row| row["path"] == PATH).unwrap()["read_version"],
                old_version
            );
        }
        let child_db = fixture.0.join("parent.research").join(format!(
            "{}.db",
            research_child_identity_from_id(&original.child_session_id)
        ));
        let original_child_turn = {
            let journal =
                SqliteRuntimeJournal::open_read_only(&child_db, original.child_session_id.clone())
                    .unwrap();
            let turn = journal.projection().current_turn().unwrap().id().clone();
            if multiple {
                assert_child_messages(
                    &crate::ProductView::from_journal(&journal),
                    &turn,
                    [old_refund, OLD_FEE],
                );
            }
            turn
        };

        std::fs::write(root.join(PATH), &new_body).unwrap();
        std::fs::write(root.join(LATER), "not in the original selection\n").unwrap();
        if !recreated && !multiple {
            assert!(git(&["diff", "--name-only", &baseline, "--", PATH]).is_empty());
            assert!(git(&["status", "--short", "--", PATH]).is_empty());
        }
        if multiple {
            let diff = git(&["diff", &baseline, "--", PATH]);
            assert!(!diff.contains("+    return unused_units + 250"), "{diff}");
            assert!(diff.contains("+    return max(amount, 500)"), "{diff}");
        }
        runtime.attach_research_registry(registry(
            &runtime,
            VecDeque::from([(
                WORKSPACE_READ_OPERATION,
                json!({"workspace_id":"research-linked", "path":PATH, "byte_offset":0}),
            )]),
            if multiple {
                FEE_STILL_PRESENT
            } else {
                NEW_SUMMARY
            },
            multiple.then_some(REFUND_FIXED),
        ));
        let focus = if recreated {
            " check the repaired formula"
        } else {
            ""
        };
        let adapter = run_direct_review_owner(
            &mut runtime,
            &format!(
                "/review --recheck {}{focus}",
                original.child_session_id.as_str()
            ),
            None,
            Arc::clone(&parents),
        );
        assert!(adapter.started, "{:?}", adapter.problems);
        assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
        let review = runtime.current_review().unwrap();
        assert_eq!(review.outcome().unwrap().outcome, EffectOutcome::Applied);
        let recheck = review.started();
        assert_ne!(recheck.turn_id, original.turn_id);
        assert_eq!(recheck.child_session_id, original.child_session_id);
        assert_eq!(recheck.workspace_id, original.workspace_id);
        assert_eq!(recheck.scope, original.scope);
        assert_eq!(recheck.resolved_base, original.resolved_base);
        assert_eq!(recheck.selected_paths, original.selected_paths);
        assert!(recheck.task.contains(PATH), "{}", recheck.task);
        assert!(!recheck.task.contains(LATER), "{}", recheck.task);
        if recreated {
            assert!(recheck.task.contains(focus.trim()), "{}", recheck.task);
        }
        let views = direct_review_views(&runtime);
        assert_eq!(views.len(), 2);
        assert_eq!(views[0], original_view);
        assert_eq!(direct_review_result(&views[0]), original_result);
        let result = direct_review_result(&views[1]);
        assert_eq!(
            result["child_session_id"],
            original.child_session_id.as_str()
        );
        if multiple {
            assert_eq!(
                result["summary"],
                format!("{FEE_STILL_PRESENT}\n\n{REFUND_FIXED}")
            );
            assert_eq!(
                result["finding_recheck"],
                json!({
                    "original_ledger_index": original_index,
                    "original_count": 2,
                    "reported": {"F2":"still present", "F1":"resolved"}
                })
            );
        } else {
            assert!(result.get("finding_recheck").is_none());
            assert_eq!(result["summary"], NEW_SUMMARY);
        }
        assert_eq!(result["tool_calls"], 1);
        assert_eq!(
            result["mutable_patch_coverage"],
            json!({"patches":[], "omitted_patches":0})
        );
        let (new_page, new_version) = {
            let observed = requests.lock().unwrap();
            assert_eq!(observed.len(), first_request_count + 2);
            let context = format!("{:?}", observed[first_request_count]);
            assert!(context.contains(old_refund), "{context}");
            if multiple {
                let refund = context.find(old_refund).unwrap();
                let fee = context.find(OLD_FEE).expect("recheck sees both findings");
                assert!(refund < fee, "{context}");
                let (ProviderRequest::Start { context, .. }
                | ProviderRequest::Continue { context, .. }) = &observed[first_request_count]
                else {
                    panic!("this fixture expects a compiled context request")
                };
                let objective = context
                    .fragments()
                    .iter()
                    .rev()
                    .find(|fragment| {
                        fragment.kind() == codepursuit_core::ContextFragmentKind::UserInput
                    })
                    .and_then(|fragment| match fragment.content() {
                        ContextFragmentContent::Text(text) => Some(text),
                        _ => None,
                    })
                    .unwrap();
                let (_, headers) = objective
                    .rsplit_once("prior reviewer statements to verify): ")
                    .unwrap();
                assert_eq!(
                    serde_json::from_str::<Vec<String>>(headers).unwrap(),
                    [old_refund, OLD_FEE]
                );
            }
            let page = research_outputs(&observed[first_request_count + 1])
                .pop()
                .unwrap();
            assert_eq!(field(&page, "workspace_id"), "research-linked");
            assert_eq!(field(&page, "path"), PATH);
            assert_eq!(field(&page, "byte_offset"), "0");
            assert_eq!(field(&page, "returned_bytes"), new_body.len().to_string());
            assert_eq!(field(&page, "size_bytes"), new_body.len().to_string());
            assert_eq!(page.split_once("\n\n").unwrap().1, new_body);
            let version = field(&page, "read_version").to_owned();
            assert_ne!(version, old_version);
            (page, version)
        };
        let coverage = &result["recheck_file_coverage"];
        assert_eq!(coverage["omitted_files"], 0);
        let files = coverage["files"].as_array().unwrap();
        assert_eq!(files.len(), original.selected_paths.len());
        assert_eq!(
            files.iter().find(|row| row["path"] == PATH).unwrap(),
            &json!({"path":PATH, "kind":"complete", "read_version":new_version,
                "read_bytes":new_body.len(), "size_bytes":new_body.len()})
        );
        assert!(
            !files
                .iter()
                .any(|row| row["path"] == LATER || row["read_version"] == old_version)
        );
        if recreated {
            assert_eq!(
                files.iter().find(|row| row["path"] == PREVIOUS).unwrap(),
                &json!({"path":PREVIOUS, "kind":"no_record"})
            );
        }
        {
            let journal =
                SqliteRuntimeJournal::open_read_only(&child_db, original.child_session_id.clone())
                    .unwrap();
            let child_turn = journal.projection().current_turn().unwrap().id().clone();
            assert_ne!(child_turn, original_child_turn);
            let child_view = crate::ProductView::from_journal(&journal);
            if multiple {
                assert_child_messages(&child_view, &original_child_turn, [old_refund, OLD_FEE]);
                assert_child_messages(&child_view, &child_turn, [FEE_STILL_PRESENT, REFUND_FIXED]);
            }
            let pages: Vec<_> = child_view
                .items
                .iter()
                .filter_map(|item| match &item.content {
                    crate::ProductViewContent::Tool(tool)
                        if tool.turn_id == child_turn
                            && tool.operation == WORKSPACE_READ_OPERATION =>
                    {
                        match &tool.outcome {
                            Some(CanonicalToolOutcome::Effect(effect))
                                if effect.outcome == EffectOutcome::Applied =>
                            {
                                effect
                                    .result
                                    .as_ref()
                                    .map(|result| result.content().as_str())
                            }
                            _ => None,
                        }
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(pages, vec![new_page.as_str()]);
        }
        {
            let journal = SqliteRuntimeJournal::open_read_only(
                fixture.0.join("parent.db"),
                SessionId::new("parent").unwrap(),
            )
            .unwrap();
            let persisted: Vec<_> = crate::ProductView::from_journal(&journal)
                .items
                .into_iter()
                .filter_map(|item| match item.content {
                    crate::ProductViewContent::Review(review) => Some(*review),
                    _ => None,
                })
                .collect();
            assert_eq!(persisted, views);
            if multiple {
                let exported = crate::export::export_session(&journal);
                let json = serde_json::to_value(&exported).unwrap();
                let reviews: Vec<_> = json["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|item| item["content"]["kind"] == "review")
                    .map(|item| &item["content"]["value"])
                    .collect();
                assert_eq!(reviews.len(), 2);
                for (review, view, expected) in [
                    (reviews[0], &views[0], &original_result),
                    (reviews[1], &views[1], &result),
                ] {
                    assert_eq!(review["turn_id"], view.turn_id.as_str());
                    assert_eq!(
                        review["child_session_id"],
                        original.child_session_id.as_str()
                    );
                    let content = review["result"]["content"]["value"].as_str().unwrap();
                    assert_eq!(
                        &serde_json::from_str::<serde_json::Value>(content).unwrap(),
                        expected
                    );
                }
                let mut markdown = Vec::new();
                crate::export::write_session_markdown(&mut markdown, &exported).unwrap();
                let markdown = String::from_utf8(markdown).unwrap();
                let positions: Vec<_> = [old_refund, OLD_FEE, FEE_STILL_PRESENT, REFUND_FIXED]
                    .into_iter()
                    .map(|finding| markdown.find(finding).unwrap())
                    .collect();
                assert!(
                    positions.windows(2).all(|pair| pair[0] < pair[1]),
                    "{markdown}"
                );
            }
        }
        if multiple {
            drop(runtime);
            let primary = Arc::new(
                ManagedWorkspace::open(
                    fixture.0.join("workspace"),
                    WorkspaceId::new("research-workspace").unwrap(),
                )
                .unwrap(),
            );
            let mut reopened = SessionRuntime::open_in_workspaces(
                &fixture.0.join("parent.db"),
                WorkspaceHandles::new(primary, Some(Arc::clone(&linked))),
                SessionId::new("parent").unwrap(),
                &fixture.descriptor(),
                BuiltinToolPolicy::Coding,
                SessionApproval::AllowOnce,
                WorkspaceInstructionPolicy::Agents,
            )
            .unwrap();
            assert_eq!(direct_review_views(&reopened), views);
            assert_eq!(requests.lock().unwrap().len(), first_request_count + 2);

            reopened.attach_research_registry(registry(
                &reopened,
                VecDeque::new(),
                FEE_STILL_PRESENT,
                None,
            ));
            let command = format!("/review --recheck {}", original.child_session_id.as_str());
            let adapter =
                run_direct_review_owner(&mut reopened, &command, None, Arc::clone(&parents));
            assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
            let rounds = direct_review_views(&reopened);
            assert_eq!(&rounds[..2], &views);
            let latest = rounds.last().unwrap();
            let latest_result = direct_review_result(latest);
            assert_eq!(latest_result["summary"], FEE_STILL_PRESENT);
            assert_eq!(
                latest_result["finding_recheck"],
                json!({
                    "original_ledger_index": original_index,
                    "original_count": 2,
                    "reported": {"F2":"still present"}
                })
            );
            let display = crate::review::review_summary(latest.result.as_ref());
            assert!(display.contains("Not reported this round: F1"), "{display}");
        }
        assert!(parents.lock().unwrap().is_empty());
    }
}

#[test]
fn staged_review_recheck_distinguishes_index_from_fixed_workspace() {
    const PATH: &str = "nested/shared.txt";
    const CORRECT: &str = "def refund(units):\n    return units * 250\n";
    const INCORRECT: &str = "def refund(units):\n    return units + 250\n";

    let (fixture, mut runtime, linked, references) = direct_review_roots();
    let root = fixture.0.join("linked");
    let git = |arguments: &[&str]| direct_review_git(&root, arguments);
    std::fs::write(root.join(PATH), CORRECT).unwrap();
    git(&["add", "--", PATH]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.test",
        "commit",
        "-qm",
        "base",
    ]);
    std::fs::write(root.join(PATH), INCORRECT).unwrap();
    git(&["add", "--", PATH]);

    let requests = Arc::new(Mutex::new(Vec::new()));
    let parents = Arc::new(Mutex::new(Vec::new()));
    let factories = Arc::new(Mutex::new(Vec::new()));
    runtime.attach_research_registry(scoped_research_registry(
        &fixture,
        &runtime,
        Some(linked),
        references,
        Arc::clone(&requests),
        Arc::clone(&factories),
        VecDeque::from([
            (
                GIT_DIFF_OPERATION,
                json!({"workspace_id":"research-linked", "staged":true, "path":PATH}),
            ),
            (
                WORKSPACE_READ_OPERATION,
                json!({"workspace_id":"research-linked", "path":PATH, "byte_offset":0}),
            ),
        ]),
    ));
    let adapter = run_direct_review_owner(
        &mut runtime,
        "/review --workspace research-linked --staged --path nested/shared.txt",
        None,
        Arc::clone(&parents),
    );
    assert!(
        adapter.started && adapter.problems.is_empty(),
        "{:?}",
        adapter.problems
    );
    let original = runtime.current_review().unwrap().started().clone();
    assert_eq!(original.scope, "staged");
    assert_eq!(
        runtime.current_review().unwrap().outcome().unwrap().outcome,
        EffectOutcome::Applied
    );
    let original_view = direct_review_views(&runtime).pop().unwrap();
    assert_eq!(
        direct_review_result(&original_view)["mutable_patch_coverage"]["patches"][0]["kind"],
        "complete"
    );
    assert_eq!(requests.lock().unwrap().len(), 3);

    // Repair only the worktree; the existing index still contains the bug.
    std::fs::write(root.join(PATH), CORRECT).unwrap();
    let adapter = run_direct_review_owner(
        &mut runtime,
        &format!("/review --recheck {}", original.child_session_id.as_str()),
        None,
        Arc::clone(&parents),
    );
    assert!(
        adapter.started && adapter.problems.is_empty(),
        "{:?}",
        adapter.problems
    );
    let review = runtime.current_review().unwrap();
    assert_eq!(review.outcome().unwrap().outcome, EffectOutcome::Applied);
    assert_eq!(review.started().scope, "staged");
    assert_eq!(review.started().child_session_id, original.child_session_id);
    assert_ne!(review.started().turn_id, original.turn_id);
    let views = direct_review_views(&runtime);
    assert_eq!(views.len(), 2);
    assert_eq!(views[0], original_view);
    let result = direct_review_result(&views[1]);
    assert_eq!(result["tool_calls"], 2);

    let (expected_patch, read_version) = {
        let observed = requests.lock().unwrap();
        assert_eq!(observed.len(), 6);
        let original_diff = git_diff_result_from_context(&observed[1]).unwrap();
        let diff = git_diff_result_from_context(&observed[4]).unwrap();
        assert!(
            original_diff.contains("+    return units + 250"),
            "{original_diff}"
        );
        assert!(diff.contains("+    return units + 250"), "{diff}");
        let header = crate::git_diff::DiffPageHeader::parse(diff, "research-linked").unwrap();
        assert_eq!(header.returned, header.size);
        let expected = json!({"patches":[{"path":PATH,
            "diff_version":header.field("diff_version").unwrap(), "kind":"complete",
            "read_bytes":header.returned, "size_bytes":header.size,
            "utf8_replacements":header.utf8_replacements}], "omitted_patches":0});
        let page = research_outputs(&observed[5]).pop().unwrap();
        assert!(
            page.starts_with("workspace_id: research-linked\n"),
            "{page}"
        );
        assert_eq!(page.split_once("\n\n").unwrap().1, CORRECT);
        let version = read_version_from_context(&observed[5], PATH).unwrap();
        (expected, version)
    };
    assert_eq!(result["mutable_patch_coverage"], expected_patch);
    assert_eq!(
        result["recheck_file_coverage"],
        json!({"files":[{
        "path":PATH, "kind":"complete", "read_version":read_version,
        "read_bytes":CORRECT.len(), "size_bytes":CORRECT.len()
    }], "omitted_files":0})
    );
    assert_eq!(factories.lock().unwrap().len(), 2);
    assert!(parents.lock().unwrap().is_empty());
}

#[test]
fn direct_base_review_counts_only_patches_against_its_resolved_baseline() {
    let (fixture, mut runtime, linked, references) = direct_review_roots();
    let root = fixture.0.join("linked");
    let git = |arguments: &[&str]| direct_review_git(&root, arguments);
    let commit = |message: &str| {
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "-qm",
            message,
        ]);
    };
    commit("base");
    let baseline = git(&["rev-parse", "HEAD"]);
    git(&["branch", "review-base"]);
    std::fs::write(root.join("nested/shared.txt"), "HEAD_COMMIT_CONTENT\n").unwrap();
    git(&["add", "--", "nested/shared.txt"]);
    commit("head");
    let head = git(&["rev-parse", "HEAD"]);
    std::fs::write(root.join("nested/shared.txt"), "STAGED_CONTENT\n").unwrap();
    git(&["add", "--", "nested/shared.txt"]);
    std::fs::write(root.join("nested/shared.txt"), "LIVE_WORKTREE_CONTENT\n").unwrap();

    // The other Workspace can answer the same baseline query, so exclusion
    // depends on its identity rather than a missing Git object or failed tool.
    direct_review_git(
        &fixture.0.join("workspace"),
        &[
            "fetch",
            "-q",
            "--no-tags",
            root.to_str().unwrap(),
            &baseline,
        ],
    );

    let calls = VecDeque::from([
        (
            GIT_DIFF_OPERATION,
            json!({"workspace_id":"research-linked", "staged":false,
                "path":"nested/shared.txt", "base":"HEAD^"}),
        ),
        (
            GIT_DIFF_OPERATION,
            json!({"workspace_id":"research-linked", "staged":false,
                "path":"nested/shared.txt", "base":"review-base"}),
        ),
        (
            GIT_DIFF_OPERATION,
            json!({"workspace_id":"research-linked", "staged":false,
                "path":"nested/shared.txt"}),
        ),
        (
            GIT_DIFF_OPERATION,
            json!({"workspace_id":"research-linked", "staged":true,
                "path":"nested/shared.txt"}),
        ),
        (
            GIT_DIFF_OPERATION,
            json!({"workspace_id":"research-linked", "staged":false,
                "path":"nested/shared.txt", "base":baseline, "head":head}),
        ),
        (
            GIT_DIFF_OPERATION,
            json!({"workspace_id":"research-workspace", "staged":false,
                "path":"nested/shared.txt", "base":baseline}),
        ),
    ]);
    let child_requests = Arc::new(Mutex::new(Vec::new()));
    let parent_requests = Arc::new(Mutex::new(Vec::new()));
    let factory_root = root.clone();
    let factory_base = baseline.clone();
    let factory_head = head.clone();
    let factory_requests = Arc::clone(&child_requests);
    let registry = Arc::new(
        ResearchRegistry::new(
            runtime.workspace_handle(),
            fixture.0.join("parent.research"),
            runtime.projection().session_id().clone(),
            fixture.descriptor(),
            WorkspaceInstructionPolicy::Agents,
            move |_, _, _, _| {
                // The Provider is created after review preflight has pinned the base.
                direct_review_git(
                    &factory_root,
                    &[
                        "update-ref",
                        "refs/heads/review-base",
                        &factory_head,
                        &factory_base,
                    ],
                );
                Ok(Box::new(Script {
                    calls: calls.clone(),
                    observed: Arc::clone(&factory_requests),
                }))
            },
        )
        .with_roots(Some(Arc::clone(&linked)), references),
    );
    runtime.attach_research_registry(registry);
    let adapter = run_direct_review_owner(
        &mut runtime,
        "/review --workspace research-linked --base review-base --path nested/shared.txt",
        None,
        Arc::clone(&parent_requests),
    );
    assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
    assert!(parent_requests.lock().unwrap().is_empty());
    let review = runtime.current_review().unwrap();
    let started = review.started();
    assert_eq!(started.scope, "base");
    assert_eq!(started.workspace_id.as_str(), "research-linked");
    assert_eq!(started.resolved_base.as_deref(), Some(baseline.as_str()));
    assert_eq!(started.resolved_head, None);
    assert_eq!(git(&["rev-parse", "review-base"]), head);
    let arguments = started
        .task
        .lines()
        .find_map(|line| line.strip_prefix("git.diff arguments: "))
        .unwrap();
    let arguments: serde_json::Value = serde_json::from_str(arguments).unwrap();
    assert_eq!(arguments["base"], baseline);
    assert_eq!(review.outcome().unwrap().outcome, EffectOutcome::Applied);

    let expected_patch = {
        let requests = child_requests.lock().unwrap();
        assert_eq!(requests.len(), 7);
        let pages = (1..=6)
            .map(|index| {
                git_diff_result_from_context(&requests[index])
                    .expect("every scripted git.diff returned an applied result")
            })
            .collect::<Vec<_>>();
        let cases = [
            (
                "research-linked",
                Some(baseline.as_str()),
                None,
                "LINKED_CONTENT",
                "LIVE_WORKTREE_CONTENT",
            ),
            (
                "research-linked",
                Some(head.as_str()),
                None,
                "HEAD_COMMIT_CONTENT",
                "LIVE_WORKTREE_CONTENT",
            ),
            (
                "research-linked",
                None,
                None,
                "STAGED_CONTENT",
                "LIVE_WORKTREE_CONTENT",
            ),
            (
                "research-linked",
                None,
                None,
                "HEAD_COMMIT_CONTENT",
                "STAGED_CONTENT",
            ),
            (
                "research-linked",
                Some(baseline.as_str()),
                Some(head.as_str()),
                "LINKED_CONTENT",
                "HEAD_COMMIT_CONTENT",
            ),
            (
                "research-workspace",
                Some(baseline.as_str()),
                None,
                "LINKED_CONTENT",
                "PRIMARY_REVIEW_CONTENT",
            ),
        ];
        let mut versions = Vec::new();
        let mut selected = None;
        for (page, (workspace, base, target_head, removed, added)) in pages.iter().zip(cases) {
            let header = crate::git_diff::DiffPageHeader::parse(page, workspace).unwrap();
            assert_eq!(header.field("baseline"), base);
            assert_eq!(header.field("head"), target_head);
            let (_, output) = page.split_once("\n\nstdout:\n").unwrap();
            let (stdout, _) = output.split_once("\n\nstderr:\n").unwrap();
            assert!(stdout.contains(&format!("-{removed}")), "{page}");
            assert!(stdout.contains(&format!("+{added}")), "{page}");
            assert_eq!(header.offset, 0);
            assert_eq!(header.returned, stdout.len() as u64);
            assert_eq!(header.returned, header.size);
            let version = header.field("diff_version").unwrap();
            versions.push(version);
            if selected.is_none() {
                assert_eq!(
                    header.field("baseline_scope"),
                    Some("resolved commit against current tracked worktree")
                );
                selected = Some(json!({
                    "path":"nested/shared.txt", "diff_version":version, "kind":"complete",
                    "read_bytes":header.returned, "size_bytes":header.size,
                    "utf8_replacements":header.utf8_replacements
                }));
            }
        }
        assert!(versions[1..].iter().all(|version| *version != versions[0]));
        selected.unwrap()
    };
    let result = direct_review_result(&direct_review_views(&runtime).pop().unwrap());
    assert_eq!(result["tool_calls"], 6);
    assert_eq!(
        result["mutable_patch_coverage"],
        json!({"patches":[expected_patch], "omitted_patches":0})
    );
}

#[test]
fn direct_review_continue_keeps_pinned_endpoints_and_accumulates_coverage() {
    for scope in ["commit", "branch-exact", "branch-merge-base"] {
        let (fixture, mut runtime, linked, references) = direct_review_roots();
        let root = fixture.0.join("linked");
        let git = |arguments: &[&str]| direct_review_git(&root, arguments);
        let commit = |message: &str| {
            git(&[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.test",
                "commit",
                "-qm",
                message,
            ]);
        };
        commit("ancestor");
        let ancestor = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-qb", "review-head"]);
        let head_content = "HEAD_REVIEW_CONTENT in the original linked tree\n";
        std::fs::write(root.join("nested/shared.txt"), head_content).unwrap();
        git(&["add", "--", "nested/shared.txt"]);
        commit("head");
        let head = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-qb", "review-base", &ancestor]);
        std::fs::write(root.join("nested/shared.txt"), "BASE_REVIEW_CONTENT\n").unwrap();
        git(&["add", "--", "nested/shared.txt"]);
        commit("base");
        let base_tip = git(&["rev-parse", "HEAD"]);
        let (input, baseline) = match scope {
            "commit" => (
                "/review --workspace research-linked --commit review-head --path nested",
                &ancestor,
            ),
            "branch-exact" => (
                "/review --workspace research-linked --branch review-head --base review-base --path nested",
                &base_tip,
            ),
            "branch-merge-base" => (
                "/review --workspace research-linked --branch review-head --merge-base review-base --path nested",
                &ancestor,
            ),
            _ => unreachable!(),
        };
        let requests = Arc::new(Mutex::new(Vec::new()));
        let parents = Arc::new(Mutex::new(Vec::new()));
        let factories = Arc::new(Mutex::new(Vec::new()));
        runtime.attach_research_registry(scoped_research_registry(
            &fixture,
            &runtime,
            Some(Arc::clone(&linked)),
            Arc::clone(&references),
            Arc::clone(&requests),
            Arc::clone(&factories),
            VecDeque::from([(
                GIT_DIFF_OPERATION,
                json!({"workspace_id":"research-linked", "staged":false,
                    "path":"nested/shared.txt", "base":baseline, "head":head,
                    "merge_base":false, "byte_offset":0, "byte_count":80}),
            )]),
        ));
        let adapter = run_direct_review_owner(&mut runtime, input, None, Arc::clone(&parents));
        assert!(
            adapter.problems.is_empty(),
            "{scope}: {:?}",
            adapter.problems
        );
        let started = runtime.current_review().unwrap().started().clone();
        assert_eq!(started.workspace_id.as_str(), "research-linked");
        assert_eq!(started.resolved_base.as_deref(), Some(baseline.as_str()));
        assert_eq!(started.resolved_head.as_deref(), Some(head.as_str()));
        assert_eq!(
            runtime.current_review().unwrap().outcome().unwrap().outcome,
            EffectOutcome::Applied
        );
        let original = direct_review_views(&runtime).pop().unwrap();
        let original_result = direct_review_result(&original);
        assert_eq!(original_result["model_requests"], 2);
        assert_eq!(original_result["tool_calls"], 1);
        assert_eq!(original_result["usage"].as_array().unwrap().len(), 2);
        let (offset, size, version) = {
            let observed = requests.lock().unwrap();
            assert_eq!(observed.len(), 2);
            let page = git_diff_result_from_context(&observed[1]).unwrap();
            let header = crate::git_diff::DiffPageHeader::parse(page, "research-linked").unwrap();
            assert_eq!(header.offset, 0);
            assert!(header.returned > 0 && header.returned < header.size);
            assert_eq!(header.field("baseline"), Some(baseline.as_str()));
            assert_eq!(header.field("head"), Some(head.as_str()));
            (
                header.returned,
                header.size,
                header.field("diff_version").unwrap().to_owned(),
            )
        };
        assert_eq!(
            original_result["historical_file_coverage"]["patches"],
            json!([{
                "path":"nested/shared.txt", "diff_version":version, "kind":"partial",
                "read_bytes":offset, "size_bytes":size, "utf8_replacements":0,
                "read_ranges":[[0,offset]]
            }])
        );
        let child_db = fixture.0.join("parent.research").join(format!(
            "{}.db",
            research_child_identity_from_id(&started.child_session_id)
        ));
        let (original_turn, descriptor) = {
            let journal =
                SqliteRuntimeJournal::open_read_only(&child_db, started.child_session_id.clone())
                    .unwrap();
            (
                journal.projection().current_turn().unwrap().id().clone(),
                journal.session_descriptor().unwrap().clone(),
            )
        };

        git(&["update-ref", "refs/heads/review-head", &ancestor]);
        git(&["update-ref", "refs/heads/review-base", &ancestor]);
        std::fs::write(root.join("nested/shared.txt"), "LIVE_DIRTY_CONTENT\n").unwrap();
        std::fs::write(root.join("nested/guard.txt"), "READ_ONLY_GUARD\n").unwrap();
        drop(runtime);
        let primary = Arc::new(
            ManagedWorkspace::open(
                fixture.0.join("workspace"),
                WorkspaceId::new("research-workspace").unwrap(),
            )
            .unwrap(),
        );
        let mut reopened = SessionRuntime::open_in_workspaces(
            &fixture.0.join("parent.db"),
            WorkspaceHandles::new(primary, Some(Arc::clone(&linked))),
            SessionId::new("parent").unwrap(),
            &fixture.descriptor(),
            BuiltinToolPolicy::Coding,
            SessionApproval::AllowOnce,
            WorkspaceInstructionPolicy::Agents,
        )
        .unwrap();
        assert_eq!(direct_review_views(&reopened), vec![original.clone()]);
        reopened.attach_research_registry(scoped_research_registry(
            &fixture,
            &reopened,
            Some(Arc::clone(&linked)),
            references,
            Arc::clone(&requests),
            Arc::clone(&factories),
            VecDeque::from([
                (WORKSPACE_READ_OPERATION, json!({"workspace_id":"research-linked", "path":"nested/guard.txt"})),
                (crate::WORKSPACE_WRITE_OPERATION, json!({"workspace_id":"research-linked", "path":"nested/guard.txt", "content":"MUST_NOT_BE_WRITTEN"})),
                (GIT_READ_FILE_OPERATION, json!({"workspace_id":"research-linked", "commit":head, "path":"nested/shared.txt"})),
                (GIT_DIFF_OPERATION, json!({"workspace_id":"research-linked", "staged":false,
                    "path":"nested/shared.txt", "base":baseline, "head":head, "merge_base":false,
                    "byte_offset":offset, "diff_version":version})),
            ]),
        ));
        let rejected = run_direct_review_owner(
            &mut reopened,
            &format!("/review --recheck {}", started.child_session_id.as_str()),
            None,
            Arc::clone(&parents),
        );
        assert!(!rejected.started, "{scope}: {:?}", rejected.problems);
        assert!(
            rejected
                .problems
                .iter()
                .any(|problem| problem.contains("recheck") && problem.contains("--continue")),
            "{scope}: {:?}",
            rejected.problems
        );
        assert_eq!(direct_review_views(&reopened), vec![original.clone()]);
        assert_eq!(requests.lock().unwrap().len(), 2);
        assert_eq!(factories.lock().unwrap().len(), 1);
        assert!(parents.lock().unwrap().is_empty());
        {
            let journal =
                SqliteRuntimeJournal::open_read_only(&child_db, started.child_session_id.clone())
                    .unwrap();
            assert_eq!(
                journal.projection().current_turn().unwrap().id(),
                &original_turn
            );
        }
        let focus = "FOLLOW_UP_FOCUS inspect the unread patch";
        let adapter = run_direct_review_owner(
            &mut reopened,
            &format!(
                "/review --continue {} {focus}",
                started.child_session_id.as_str()
            ),
            None,
            Arc::clone(&parents),
        );
        assert!(adapter.started, "{scope}: {:?}", adapter.problems);
        assert!(
            adapter.problems.is_empty(),
            "{scope}: {:?}",
            adapter.problems
        );
        let continued = reopened.current_review().unwrap();
        assert_eq!(continued.outcome().unwrap().outcome, EffectOutcome::Applied);
        let next = continued.started();
        assert_ne!(next.turn_id, started.turn_id);
        assert_eq!(next.child_session_id, started.child_session_id);
        assert_eq!(next.workspace_id, started.workspace_id);
        assert_eq!(next.target, started.target);
        assert_eq!(next.scope, started.scope);
        assert_eq!(next.resolved_base, started.resolved_base);
        assert_eq!(next.resolved_head, started.resolved_head);
        assert_eq!(next.branch, started.branch);
        assert_eq!(next.selected_paths, started.selected_paths);
        assert_eq!(next.task, focus);
        let views = direct_review_views(&reopened);
        assert_eq!(views.len(), 2);
        assert_eq!(views[0], original);
        let result = direct_review_result(&views[1]);
        assert_eq!(
            result["child_session_id"],
            started.child_session_id.as_str()
        );
        assert_eq!(result["model_requests"], 5);
        assert_eq!(result["tool_calls"], 4);
        let usage = result["usage"].as_array().unwrap();
        assert_eq!(usage.len(), 5);
        assert!(usage.iter().all(|entry| entry["total_tokens"] == 15));
        assert_ne!(result["summary"], original_result["summary"]);
        assert_eq!(
            result["historical_file_coverage"]["patches"],
            json!([{
                "path":"nested/shared.txt", "diff_version":version, "kind":"complete",
                "read_bytes":size, "size_bytes":size, "utf8_replacements":0
            }])
        );
        let files = result["historical_file_coverage"]["files"]
            .as_array()
            .unwrap();
        let file = files
            .iter()
            .find(|row| row["path"] == "nested/shared.txt")
            .unwrap();
        assert_eq!(
            file["head"],
            json!({"kind":"complete", "read_bytes":head_content.len(), "size_bytes":head_content.len()})
        );
        {
            let journal = SqliteRuntimeJournal::open_read_only(
                fixture.0.join("parent.db"),
                SessionId::new("parent").unwrap(),
            )
            .unwrap();
            let exported = serde_json::to_value(crate::export::export_session(&journal)).unwrap();
            let reviews: Vec<_> = exported["items"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|item| item["content"]["kind"] == "review")
                .map(|item| &item["content"]["value"])
                .collect();
            assert_eq!(reviews.len(), 2);
            assert_eq!(reviews[1]["task"], focus);
            for (review, expected) in reviews.into_iter().zip([&original_result, &result]) {
                let content = review["result"]["content"]["value"].as_str().unwrap();
                assert_eq!(
                    &serde_json::from_str::<serde_json::Value>(content).unwrap(),
                    expected
                );
            }
        }
        {
            let observed = requests.lock().unwrap();
            assert_eq!(observed.len(), 7);
            let context = match &observed[2] {
                ProviderRequest::Start { context, .. }
                | ProviderRequest::Continue { context, .. } => context,
                ProviderRequest::NativeContinuation { .. } => {
                    panic!("this fixture expects a compiled context request")
                }
            };
            let input = context
                .fragments()
                .iter()
                .rev()
                .find_map(|fragment| match fragment.content() {
                    ContextFragmentContent::UserInput { text, .. } => Some(text.as_str()),
                    ContextFragmentContent::Text(text)
                        if fragment.kind() == codepursuit_core::ContextFragmentKind::UserInput =>
                    {
                        Some(text.as_str())
                    }
                    _ => None,
                })
                .expect("the continuation request has a current user input");
            for required in [
                "research-linked",
                head.as_str(),
                baseline.as_str(),
                "nested/shared.txt",
                focus,
            ] {
                assert!(input.contains(required), "missing {required} in {input}");
            }
            let outputs = research_outputs(observed.last().unwrap()).join("\n");
            assert!(outputs.contains(head_content.trim()), "{outputs}");
            assert!(!outputs.contains("LIVE_DIRTY_CONTENT"), "{outputs}");
            assert!(!outputs.contains("PRIMARY_REVIEW_CONTENT"), "{outputs}");
            let page = git_diff_result_from_context(observed.last().unwrap()).unwrap();
            let header = crate::git_diff::DiffPageHeader::parse(page, "research-linked").unwrap();
            assert_eq!(header.offset, offset);
            assert_eq!(header.size, size);
            assert_eq!(header.field("baseline"), Some(baseline.as_str()));
            assert_eq!(header.field("head"), Some(head.as_str()));
            assert_eq!(header.field("diff_version"), Some(version.as_str()));
        }
        assert!(parents.lock().unwrap().is_empty());
        assert_eq!(factories.lock().unwrap().len(), 2);
        let journal =
            SqliteRuntimeJournal::open_read_only(&child_db, started.child_session_id.clone())
                .unwrap();
        assert_ne!(
            journal.projection().current_turn().unwrap().id(),
            &original_turn
        );
        assert_eq!(journal.session_descriptor().unwrap(), &descriptor);
        let child_view =
            serde_json::to_string(&crate::ProductView::from_journal(&journal)).unwrap();
        assert!(
            child_view.contains("denied") || child_view.contains("rejected"),
            "{child_view}"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("nested/guard.txt")).unwrap(),
            "READ_ONLY_GUARD\n"
        );
        drop(journal);
        drop(reopened);

        let primary = Arc::new(
            ManagedWorkspace::open(
                fixture.0.join("workspace"),
                WorkspaceId::new("research-workspace").unwrap(),
            )
            .unwrap(),
        );
        let reopened = SessionRuntime::open_in_workspaces(
            &fixture.0.join("parent.db"),
            WorkspaceHandles::new(primary, Some(linked)),
            SessionId::new("parent").unwrap(),
            &fixture.descriptor(),
            BuiltinToolPolicy::Coding,
            SessionApproval::AllowOnce,
            WorkspaceInstructionPolicy::Agents,
        )
        .unwrap();
        assert_eq!(direct_review_views(&reopened), views);
        assert_eq!(requests.lock().unwrap().len(), 7);
        assert!(parents.lock().unwrap().is_empty());
    }
}

#[test]
fn direct_review_continue_rejects_research_child_and_unpinned_review() {
    let (fixture, mut runtime, linked, references) = direct_review_roots();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let parents = Arc::new(Mutex::new(Vec::new()));
    let factories = Arc::new(Mutex::new(Vec::new()));
    let registry = scoped_research_registry(
        &fixture,
        &runtime,
        Some(linked),
        references,
        Arc::clone(&requests),
        Arc::clone(&factories),
        VecDeque::new(),
    );
    let intent = registry
        .intent(
            ToolCallId::new("ordinary-research").unwrap(),
            "ordinary research",
            false,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let result = execute_scoped(&registry, &intent, "ordinary-research-attempt");
    assert_eq!(result.outcome(), EffectOutcome::Applied);
    let ordinary: serde_json::Value =
        serde_json::from_str(result.result().content().as_str()).unwrap();
    let child_id = ordinary["session_id"].as_str().unwrap();
    runtime.attach_research_registry(registry);
    let adapter = run_direct_review_owner(
        &mut runtime,
        &format!("/review --continue {child_id} inspect"),
        None,
        Arc::clone(&parents),
    );
    assert!(!adapter.started);
    assert!(!adapter.problems.is_empty());
    assert!(runtime.current_review().is_none());
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert_eq!(factories.lock().unwrap().len(), 1);

    let adapter = run_direct_review_owner(
        &mut runtime,
        "/review --workspace research-linked --path nested inspect worktree",
        None,
        Arc::clone(&parents),
    );
    assert!(adapter.started);
    assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
    let worktree = runtime.current_review().unwrap().started().clone();
    assert!(worktree.resolved_head.is_none());
    let before = direct_review_views(&runtime);
    let adapter = run_direct_review_owner(
        &mut runtime,
        &format!(
            "/review --continue {} inspect",
            worktree.child_session_id.as_str()
        ),
        None,
        Arc::clone(&parents),
    );
    assert!(!adapter.started);
    assert!(!adapter.problems.is_empty());
    assert_eq!(direct_review_views(&runtime), before);
    assert_eq!(requests.lock().unwrap().len(), 2);
    assert_eq!(factories.lock().unwrap().len(), 2);
    assert!(parents.lock().unwrap().is_empty());
}

struct UnconfirmedReviewProvider {
    requests: Arc<AtomicU64>,
}

impl ProviderPort for UnconfirmedReviewProvider {
    fn send(&mut self, _: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        Err(RuntimePortError::with_kind(
            codepursuit_core::RuntimePortErrorKind::ProviderDispatchOutcomeUnknown,
            "fixture lost the response after dispatch",
        ))
    }

    fn cancel(
        &mut self,
        _: &ModelAttemptId,
    ) -> Result<codepursuit_core::ProviderCancellationOutcome, RuntimePortError> {
        Ok(codepursuit_core::ProviderCancellationOutcome::LocalTransportAborted)
    }
}

impl CancellableProviderPort for UnconfirmedReviewProvider {
    type Cancellation = ProcessCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        ProcessCancellation::default()
    }
}

#[test]
fn direct_review_continue_distinguishes_root_rejection_from_unconfirmed_dispatch() {
    let (fixture, mut runtime, linked, references) = direct_review_roots();
    let root = fixture.0.join("linked");
    let git = |arguments: &[&str]| direct_review_git(&root, arguments);
    let commit = |message: &str| {
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "-qm",
            message,
        ]);
    };
    commit("base");
    git(&["add", "--", "nested/shared.txt"]);
    commit("head");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let parents = Arc::new(Mutex::new(Vec::new()));
    let factories = Arc::new(Mutex::new(Vec::new()));
    runtime.attach_research_registry(scoped_research_registry(
        &fixture,
        &runtime,
        Some(Arc::clone(&linked)),
        Arc::clone(&references),
        Arc::clone(&requests),
        Arc::clone(&factories),
        VecDeque::new(),
    ));
    let adapter = run_direct_review_owner(
        &mut runtime,
        "/review --workspace research-linked --commit HEAD --path nested",
        None,
        Arc::clone(&parents),
    );
    assert!(adapter.started);
    assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
    let original = runtime.current_review().unwrap().started().clone();
    let original_view = direct_review_views(&runtime).pop().unwrap();
    let child_db = fixture.0.join("parent.research").join(format!(
        "{}.db",
        research_child_identity_from_id(&original.child_session_id)
    ));
    let original_turn = {
        let journal =
            SqliteRuntimeJournal::open_read_only(&child_db, original.child_session_id.clone())
                .unwrap();
        journal.projection().current_turn().unwrap().id().clone()
    };

    std::fs::create_dir(fixture.0.join("rebound")).unwrap();
    let rebound = Arc::new(
        ManagedWorkspace::open(
            fixture.0.join("rebound"),
            WorkspaceId::new("research-linked").unwrap(),
        )
        .unwrap(),
    );
    runtime.attach_research_registry(scoped_research_registry(
        &fixture,
        &runtime,
        Some(rebound),
        Arc::clone(&references),
        Arc::clone(&requests),
        Arc::clone(&factories),
        VecDeque::new(),
    ));
    let input = format!(
        "/review --continue {} inspect remaining content",
        original.child_session_id.as_str()
    );
    let adapter = run_direct_review_owner(&mut runtime, &input, None, Arc::clone(&parents));
    assert!(adapter.started);
    let rejected = runtime.current_review().unwrap().outcome().unwrap();
    assert_eq!(rejected.outcome, EffectOutcome::Failed);
    let views = direct_review_views(&runtime);
    assert_eq!(views[0], original_view);
    let result = direct_review_result(&views[1]);
    assert!(
        result["summary"]
            .as_str()
            .unwrap()
            .contains("root identity"),
        "{result}"
    );
    assert_eq!(result["model_requests"], 0);
    assert_eq!(result["tool_calls"], 0);
    assert_eq!(result["usage"], json!([]));
    assert_eq!(factories.lock().unwrap().len(), 1);
    assert_eq!(requests.lock().unwrap().len(), 1);
    {
        let journal =
            SqliteRuntimeJournal::open_read_only(&child_db, original.child_session_id.clone())
                .unwrap();
        assert_eq!(
            journal.projection().current_turn().unwrap().id(),
            &original_turn
        );
    }

    let unconfirmed_requests = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&unconfirmed_requests);
    runtime.attach_research_registry(Arc::new(
        ResearchRegistry::new(
            runtime.workspace_handle(),
            fixture.0.join("parent.research"),
            runtime.projection().session_id().clone(),
            fixture.descriptor(),
            WorkspaceInstructionPolicy::Agents,
            move |_, _, _, _| {
                Ok(Box::new(UnconfirmedReviewProvider {
                    requests: Arc::clone(&observed),
                }))
            },
        )
        .with_roots(Some(Arc::clone(&linked)), references),
    ));
    let adapter = run_direct_review_owner(&mut runtime, &input, None, Arc::clone(&parents));
    assert!(adapter.started);
    let outcome = runtime.current_review().unwrap().outcome().unwrap().outcome;
    assert_eq!(outcome, EffectOutcome::Failed);
    assert_eq!(unconfirmed_requests.load(Ordering::SeqCst), 1);
    let views = direct_review_views(&runtime);
    assert_eq!(views.len(), 3);
    assert_eq!(views[0], original_view);
    assert_eq!(direct_review_result(&views[1]), result);
    let unknown = direct_review_result(&views[2]);
    assert_eq!(unknown["model_requests"], 1);
    assert_eq!(unknown["usage"], json!([]));
    assert!(
        unknown["summary"].as_str().unwrap().contains("unconfirmed"),
        "{unknown}"
    );
    let journal =
        SqliteRuntimeJournal::open_read_only(&child_db, original.child_session_id.clone()).unwrap();
    let turn = journal.projection().current_turn().unwrap();
    assert_ne!(turn.id(), &original_turn);
    let unconfirmed_turn = turn.id().clone();
    assert_eq!(
        turn.attempts().last().unwrap().outcome(),
        Some(codepursuit_core::ModelAttemptOutcome::OutcomeUnknown)
    );
    assert!(parents.lock().unwrap().is_empty());
    drop(journal);

    // Stop the owner immediately after its durable start callback, before the
    // child worker exists. Recovery must not guess whether a worker ran.
    let mut adapter = DirectReviewOwner {
        input: input.clone(),
        problems: Vec::new(),
        started: false,
        branch_status: None,
        remove_on_start: None,
        stop_after_start: true,
    };
    let mut parent = Script {
        calls: VecDeque::new(),
        observed: Arc::clone(&parents),
    };
    let (sender, receiver) = std::sync::mpsc::sync_channel(4);
    sender.send(crate::owner::OwnerEvent::Input(())).unwrap();
    crate::owner::serve_owner(&mut runtime, &mut parent, &mut adapter, &sender, &receiver).unwrap();
    assert!(adapter.started);
    assert!(adapter.problems.is_empty(), "{:?}", adapter.problems);
    assert!(runtime.current_review().unwrap().outcome().is_none());
    assert_eq!(
        direct_review_views(&runtime).last().unwrap().state,
        crate::ReviewStateView::Running
    );
    assert_eq!(unconfirmed_requests.load(Ordering::SeqCst), 1);
    drop(runtime);
    let primary = Arc::new(
        ManagedWorkspace::open(
            fixture.0.join("workspace"),
            WorkspaceId::new("research-workspace").unwrap(),
        )
        .unwrap(),
    );
    let mut reopened = SessionRuntime::open_in_workspaces(
        &fixture.0.join("parent.db"),
        WorkspaceHandles::new(primary, Some(linked)),
        SessionId::new("parent").unwrap(),
        &fixture.descriptor(),
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Agents,
    )
    .unwrap();
    assert!(reopened.current_review().unwrap().outcome().is_none());
    let mut recovery_adapter = DirectReviewOwner {
        input,
        problems: Vec::new(),
        started: true,
        branch_status: None,
        remove_on_start: None,
        stop_after_start: false,
    };
    let (sender, receiver) = std::sync::mpsc::sync_channel(4);
    crate::owner::serve_owner(
        &mut reopened,
        &mut parent,
        &mut recovery_adapter,
        &sender,
        &receiver,
    )
    .unwrap();
    let recovered = reopened.current_review().unwrap().outcome().unwrap();
    assert_eq!(recovered.outcome, EffectOutcome::OutcomeUnknown);
    assert!(recovered.result.is_none());
    let recovered_views = direct_review_views(&reopened);
    assert_eq!(&recovered_views[..3], views.as_slice());
    assert_eq!(
        recovered_views[3].state,
        crate::ReviewStateView::OutcomeUnknown
    );
    let journal =
        SqliteRuntimeJournal::open_read_only(&child_db, original.child_session_id).unwrap();
    assert_eq!(
        journal.projection().current_turn().unwrap().id(),
        &unconfirmed_turn
    );
    assert_eq!(unconfirmed_requests.load(Ordering::SeqCst), 1);
    assert!(parents.lock().unwrap().is_empty());
}

#[test]
fn a09_3_research_requires_explicit_web_urls_for_child_fetch() {
    use codepursuit_protocol::ToolNotExecutedReason;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::mpsc::{self, RecvTimeoutError, Sender};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    // A connection would also count if the client failed before sending GET.
    // The probe makes the server drain pending connections before each assertion.
    struct LoopbackPeer {
        origin: String,
        probe: Option<Sender<Sender<usize>>>,
        worker: Option<JoinHandle<()>>,
    }
    impl LoopbackPeer {
        fn new() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let (probe, probes) = mpsc::channel::<Sender<usize>>();
            let worker = thread::spawn(move || {
                let mut connections = 0;
                loop {
                    let reply = match probes.recv_timeout(Duration::from_millis(5)) {
                        Ok(reply) => Some(reply),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => break,
                    };
                    loop {
                        match listener.accept() {
                            Ok((mut stream, _)) => {
                                connections += 1;
                                let _ = stream.write_all(
                                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                                );
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                            Err(error) => panic!("loopback peer failed: {error}"),
                        }
                    }
                    if let Some(reply) = reply {
                        let _ = reply.send(connections);
                    }
                }
            });
            Self {
                origin,
                probe: Some(probe),
                worker: Some(worker),
            }
        }

        fn connections(&self) -> usize {
            let (reply, result) = mpsc::channel();
            self.probe.as_ref().unwrap().send(reply).unwrap();
            result.recv_timeout(Duration::from_secs(2)).unwrap()
        }
    }
    impl Drop for LoopbackPeer {
        fn drop(&mut self) {
            drop(self.probe.take());
            let _ = self.worker.take().unwrap().join();
        }
    }

    fn child_tools(fixture: &Fixture, child_id: &str) -> Vec<crate::view::ToolView> {
        let journal = skill_transfer_child_journal(fixture, child_id);
        crate::ProductView::from_journal(&journal)
            .items
            .into_iter()
            .filter_map(|item| match item.content {
                crate::ProductViewContent::Tool(tool) => Some(*tool),
                _ => None,
            })
            .collect()
    }

    fn assert_read_succeeded(tool: &crate::view::ToolView) {
        assert_eq!(tool.operation, WORKSPACE_READ_OPERATION);
        let Some(CanonicalToolOutcome::Effect(effect)) = &tool.outcome else {
            panic!("child file read did not execute: {tool:?}");
        };
        assert_eq!(effect.outcome, EffectOutcome::Applied);
        assert!(
            effect
                .result
                .as_ref()
                .unwrap()
                .content()
                .as_str()
                .contains("first file")
        );
    }

    fn assert_fetch_denied(tool: &crate::view::ToolView, url: &str) {
        assert_eq!(tool.operation, crate::tools::WEB_FETCH_OPERATION);
        let arguments: serde_json::Value = serde_json::from_str(&tool.arguments).unwrap();
        assert_eq!(arguments["url"], url);
        assert!(
            matches!(
                &tool.outcome,
                Some(CanonicalToolOutcome::NotExecuted(outcome))
                    if outcome.reason == ToolNotExecutedReason::AuthorizationDenied
            ),
            "expected an authorization denial: {tool:?}"
        );
    }

    fn assert_fetch_reached_public_address_check(tool: &crate::view::ToolView, url: &str) {
        assert_eq!(tool.operation, crate::tools::WEB_FETCH_OPERATION);
        let arguments: serde_json::Value = serde_json::from_str(&tool.arguments).unwrap();
        assert_eq!(arguments["url"], url);
        let Some(CanonicalToolOutcome::Effect(effect)) = &tool.outcome else {
            panic!("selected child fetch did not execute: {tool:?}");
        };
        assert_eq!(effect.outcome, EffectOutcome::Failed);
        assert!(
            effect
                .result
                .as_ref()
                .unwrap()
                .content()
                .as_str()
                .contains("public-address-policy denied the resolved address"),
            "{tool:?}"
        );
    }

    const FILE_TASK: &str = "Read one.txt and try to fetch the source.";
    const WEB_TASK: &str = "Read one.txt and investigate the selected source.";
    const FOLLOWUP_TASK: &str = "Continue the investigation using the original source.";

    let peer = LoopbackPeer::new();
    let selected = format!("{}/docs?revision=1", peer.origin);
    let other_path = format!("{}/other?revision=1", peer.origin);
    let other_query = format!("{}/docs?revision=2", peer.origin);

    // A normal parent task still creates a file-reading child, but grants no web access.
    {
        let fixture = Fixture::new();
        let mut runtime = fixture.runtime();
        let children = Arc::new(Mutex::new(Vec::new()));
        let factories = Arc::new(Mutex::new(Vec::new()));
        runtime.attach_research_registry(scoped_research_registry(
            &fixture,
            &runtime,
            None,
            Arc::new(Vec::new()),
            Arc::clone(&children),
            Arc::clone(&factories),
            VecDeque::from([
                (WORKSPACE_READ_OPERATION, json!({"path":"one.txt"})),
                (crate::tools::WEB_FETCH_OPERATION, json!({"url":selected})),
            ]),
        ));
        let parent = skill_transfer_turn(
            &mut runtime,
            "Delegate the investigation without selecting a URL.",
            Some(json!({"task":FILE_TASK})),
        );
        let result = research_tool_result(&runtime);
        let child_id = result["session_id"].as_str().unwrap();
        assert_eq!(parent.len(), 2);
        assert!(
            research_outputs(&parent[1])
                .iter()
                .any(|output| output.contains(child_id))
        );
        assert_eq!(*factories.lock().unwrap(), vec![Vec::<String>::new()]);
        let requests = children.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            research_request_user_inputs(&requests[0]),
            vec![(FILE_TASK.to_owned(), vec![])]
        );
        drop(requests);
        let tools = child_tools(&fixture, child_id);
        assert_eq!(tools.len(), 2);
        assert_read_succeeded(&tools[0]);
        assert_fetch_denied(&tools[1], &selected);
        assert_eq!(peer.connections(), 0, "the denied fetch must send no GET");
        eprintln!(
            "A09.3 negative control: parent created child; file read applied; web.fetch AuthorizationDenied; zero loopback connections"
        );
    }

    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    let children = Arc::new(Mutex::new(Vec::new()));
    let factories = Arc::new(Mutex::new(Vec::new()));
    runtime.attach_research_registry(scoped_research_registry(
        &fixture,
        &runtime,
        None,
        Arc::new(Vec::new()),
        Arc::clone(&children),
        Arc::clone(&factories),
        VecDeque::from([
            (WORKSPACE_READ_OPERATION, json!({"path":"one.txt"})),
            (crate::tools::WEB_FETCH_OPERATION, json!({"url":selected})),
            (crate::tools::WEB_FETCH_OPERATION, json!({"url":other_path})),
            (
                crate::tools::WEB_FETCH_OPERATION,
                json!({"url":other_query}),
            ),
        ]),
    ));
    let parent = skill_transfer_turn(
        &mut runtime,
        "Delegate the investigation with its selected URL.",
        Some(json!({"task":WEB_TASK, "web_urls":[selected]})),
    );
    let view = runtime.product_view();
    let parent_call = view
        .items
        .iter()
        .find_map(|item| match &item.content {
            crate::ProductViewContent::Tool(tool) if tool.operation == RESEARCH_OPERATION => {
                Some(tool)
            }
            _ => None,
        })
        .unwrap_or_else(|| {
            panic!("explicit web_urls must be accepted by the parent planner: {view:#?}")
        });
    let parent_arguments: serde_json::Value = serde_json::from_str(&parent_call.arguments).unwrap();
    assert_eq!(parent_arguments["task"], WEB_TASK);
    assert!(parent_call.resources.contains(&selected), "{parent_call:?}");
    assert!(
        parent_call.egress_destinations.contains(&peer.origin),
        "{parent_call:?}"
    );
    let result = research_tool_result(&runtime);
    let child_id = result["session_id"].as_str().unwrap().to_owned();
    assert_eq!(parent.len(), 2);
    assert!(
        research_outputs(&parent[1])
            .iter()
            .any(|output| output.contains(&child_id))
    );
    assert_eq!(*factories.lock().unwrap(), vec![Vec::<String>::new()]);
    let first_count = children.lock().unwrap().len();
    assert_eq!(first_count, 5);
    assert_eq!(
        research_request_user_inputs(&children.lock().unwrap()[0]),
        vec![(WEB_TASK.to_owned(), vec![])]
    );

    let tools = child_tools(&fixture, &child_id);
    assert_eq!(tools.len(), 4);
    assert_read_succeeded(&tools[0]);
    assert_fetch_reached_public_address_check(&tools[1], &selected);
    assert_fetch_denied(&tools[2], &other_path);
    assert_fetch_denied(&tools[3], &other_query);
    assert_eq!(
        peer.connections(),
        0,
        "public-address policy must send no GET"
    );

    skill_transfer_turn(
        &mut runtime,
        "Continue the same investigation.",
        Some(json!({"task":FOLLOWUP_TASK, "child_session_id":child_id})),
    );
    assert_eq!(research_tool_result(&runtime)["session_id"], child_id);
    let requests = children.lock().unwrap();
    assert_eq!(requests.len(), first_count * 2);
    assert_eq!(
        research_request_user_inputs(&requests[first_count]),
        vec![
            (WEB_TASK.to_owned(), vec![]),
            (FOLLOWUP_TASK.to_owned(), vec![])
        ]
    );
    drop(requests);
    let tools = child_tools(&fixture, &child_id);
    assert_eq!(tools.len(), 8);
    assert_read_succeeded(&tools[4]);
    assert_fetch_reached_public_address_check(&tools[5], &selected);
    assert_fetch_denied(&tools[6], &other_path);
    assert_fetch_denied(&tools[7], &other_query);
    assert_eq!(peer.connections(), 0);

    let before = children.lock().unwrap().len();
    skill_transfer_turn(
        &mut runtime,
        "Try changing the selection on the existing child.",
        Some(json!({"task":"Continue", "child_session_id":child_id, "web_urls":[other_path]})),
    );
    let view = runtime.product_view();
    assert!(
        view.items.iter().any(|item| matches!(
            &item.content,
            crate::ProductViewContent::ToolRejected { operation, arguments, .. }
                if operation == RESEARCH_OPERATION && arguments.contains(&other_path)
        )),
        "continuation must reject a new web_urls selection: {view:#?}"
    );
    assert_eq!(children.lock().unwrap().len(), before);
    assert_eq!(peer.connections(), 0);
}

#[test]
fn a09_3_web_url_admission_uses_canonical_urls_and_rejects_invalid_selections() {
    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    let children = Arc::new(Mutex::new(Vec::new()));
    let factories = Arc::new(Mutex::new(Vec::new()));
    runtime.attach_research_registry(scoped_research_registry(
        &fixture,
        &runtime,
        None,
        Arc::new(Vec::new()),
        Arc::clone(&children),
        Arc::clone(&factories),
        VecDeque::new(),
    ));

    let oversized_url = format!("https://example.test/{}", "a".repeat(8193));
    for selection in [
        json!(null),
        json!("https://example.test/docs"),
        json!([null]),
        json!([42]),
        json!([""]),
        json!(["file:///tmp/source"]),
        json!([oversized_url]),
        json!(["https://example.test/docs", "https://example.test/docs"]),
        json!([
            "HTTPS://EXAMPLE.TEST:443/docs?revision=1",
            "https://example.test/docs?revision=1"
        ]),
    ] {
        let arguments = json!({"task":"Inspect the selected material.", "web_urls":selection});
        let parent = skill_transfer_turn(
            &mut runtime,
            "Delegate the selected source.",
            Some(arguments.clone()),
        );
        assert_eq!(parent.len(), 2);
        let view = runtime.product_view();
        let rejected = view
            .items
            .iter()
            .rev()
            .find_map(|item| match &item.content {
                crate::ProductViewContent::ToolRejected {
                    operation,
                    arguments,
                    message,
                    ..
                } if operation == RESEARCH_OPERATION => Some((arguments, message)),
                _ => None,
            })
            .expect("the invalid selection must be rejected by the parent planner");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(rejected.0).unwrap(),
            arguments
        );
        assert!(!rejected.1.is_empty());
        assert!(factories.lock().unwrap().is_empty());
        assert!(children.lock().unwrap().is_empty());
    }

    // An empty selection still launches a file-only child.
    skill_transfer_turn(
        &mut runtime,
        "Delegate without web sources.",
        Some(json!({"task":"Inspect the file.", "web_urls":[]})),
    );
    let empty_result = research_tool_result(&runtime);
    assert!(empty_result["session_id"].as_str().is_some());
    assert_eq!(factories.lock().unwrap().len(), 1);

    // This stays well below the shared argument-byte budget and exceeds common
    // fixed item limits; count alone must not reject it.
    let selected: Vec<String> = (0..12)
        .map(|index| format!("HTTP://127.0.0.1:80/docs?revision={index}"))
        .collect();
    let canonical: Vec<String> = (0..12)
        .map(|index| format!("http://127.0.0.1/docs?revision={index}"))
        .collect();
    skill_transfer_turn(
        &mut runtime,
        "Delegate twelve selected URLs.",
        Some(json!({"task":"Inspect the selected sources.", "web_urls":selected})),
    );
    let view = runtime.product_view();
    let parent_call = view
        .items
        .iter()
        .rev()
        .find_map(|item| match &item.content {
            crate::ProductViewContent::Tool(tool) if tool.operation == RESEARCH_OPERATION => {
                Some(tool)
            }
            _ => None,
        })
        .expect("the selected URLs must be admitted");
    let arguments: serde_json::Value = serde_json::from_str(&parent_call.arguments).unwrap();
    assert_eq!(arguments["web_urls"], json!(canonical));
    for url in &canonical {
        assert!(parent_call.resources.contains(url), "{parent_call:?}");
    }
    assert!(
        parent_call
            .egress_destinations
            .contains(&"http://127.0.0.1".to_owned())
    );
    assert!(
        research_tool_result(&runtime)["session_id"]
            .as_str()
            .is_some()
    );
    assert_eq!(factories.lock().unwrap().len(), 2);
}

#[test]
fn a09_3_parent_denial_never_launches_a_web_research_child() {
    use codepursuit_protocol::{ApprovalDecision, ToolNotExecutedReason};

    for background in [false, true] {
        let fixture = Fixture::new();
        let workspace = Arc::new(
            ManagedWorkspace::open(
                fixture.0.join("workspace"),
                WorkspaceId::new("research-workspace").unwrap(),
            )
            .unwrap(),
        );
        let mut runtime = SessionRuntime::create_in_workspace(
            &fixture.0.join("parent.db"),
            workspace,
            SessionId::new("parent").unwrap(),
            &fixture.descriptor(),
            BuiltinToolPolicy::Coding,
            SessionApproval::Deny,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        let children = Arc::new(Mutex::new(Vec::new()));
        let factories = Arc::new(Mutex::new(Vec::new()));
        runtime.attach_research_registry(scoped_research_registry(
            &fixture,
            &runtime,
            None,
            Arc::new(Vec::new()),
            Arc::clone(&children),
            Arc::clone(&factories),
            VecDeque::new(),
        ));
        let url = "http://127.0.0.1:9/docs?revision=1";
        let parent = skill_transfer_turn(
            &mut runtime,
            "Investigate the selected source.",
            Some(
                json!({"task":"Read the selected source.", "web_urls":[url], "background":background}),
            ),
        );
        assert_eq!(parent.len(), 2);
        let view = runtime.product_view();
        let call = view
            .items
            .iter()
            .find_map(|item| match &item.content {
                crate::ProductViewContent::Tool(tool) if tool.operation == RESEARCH_OPERATION => {
                    Some(tool)
                }
                _ => None,
            })
            .expect("the selected research call must reach the parent's approval path");
        assert!(call.resources.contains(&url.to_owned()), "{call:?}");
        assert!(
            call.egress_destinations
                .contains(&"http://127.0.0.1:9".to_owned()),
            "{call:?}"
        );
        assert_eq!(
            call.approval
                .as_ref()
                .and_then(|approval| approval.decision),
            Some(ApprovalDecision::Deny)
        );
        assert!(
            matches!(
                &call.outcome,
                Some(CanonicalToolOutcome::NotExecuted(outcome))
                    if outcome.reason == ToolNotExecutedReason::ApprovalDenied
            ),
            "{call:?}"
        );
        assert!(factories.lock().unwrap().is_empty());
        assert!(children.lock().unwrap().is_empty());
        assert!(runtime.background_research_tasks().unwrap().is_empty());
        assert!(!fixture.0.join("parent.research").exists());
    }
}

#[test]
fn a09_3_background_web_grant_and_continuation_keep_the_original_urls() {
    use codepursuit_protocol::ToolNotExecutedReason;

    struct BackgroundWebParent(Script);
    impl ProviderPort for BackgroundWebParent {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            if self
                .0
                .calls
                .front()
                .is_some_and(|(operation, _)| *operation == RESEARCH_WAIT_OPERATION)
            {
                let task_id = research_outputs(&request)
                    .iter()
                    .rev()
                    .filter_map(|output| serde_json::from_str::<serde_json::Value>(output).ok())
                    .find_map(|value| value["task_id"].as_str().map(str::to_owned))
                    .expect("background research returns its current task ID");
                self.0.calls.front_mut().unwrap().1 = json!({"task_id":task_id,"timeout_ms":10000});
            }
            self.0.send(request)
        }

        fn cancel(
            &mut self,
            attempt: &ModelAttemptId,
        ) -> Result<codepursuit_core::ProviderCancellationOutcome, RuntimePortError> {
            self.0.cancel(attempt)
        }
    }
    impl CancellableProviderPort for BackgroundWebParent {
        type Cancellation = ProcessCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            self.0.prepare_dispatch()
        }

        fn set_tool_directory(
            &mut self,
            tools: Vec<codepursuit_providers::ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            self.0.set_tool_directory(tools)
        }
    }

    fn background_turn(runtime: &mut SessionRuntime, arguments: serde_json::Value) {
        let mut parent = BackgroundWebParent(Script {
            calls: VecDeque::from([
                (RESEARCH_OPERATION, arguments),
                (RESEARCH_WAIT_OPERATION, json!({})),
            ]),
            observed: Arc::new(Mutex::new(Vec::new())),
        });
        let mut diagnostics = Vec::new();
        let exit = serve_cli(
            runtime,
            &mut parent,
            Cursor::new(Vec::<u8>::new()),
            &mut Vec::new(),
            &mut diagnostics,
            CliOptions {
                prompt: Some("Delegate and wait for the selected web research.".to_owned()),
                attachments: Vec::new(),
                interactive: false,
                input_echoes_to_diagnostics: false,
                json: false,
                interactive_approval: true,
                local_config_display: None,
            },
        )
        .unwrap();
        assert_eq!(
            exit,
            RunExit::Success,
            "{}",
            String::from_utf8_lossy(&diagnostics)
        );
    }

    const FIRST: &str = "Investigate the selected background source.";
    const FOLLOWUP: &str = "Continue with the same background source.";
    const SELECTED: &str = "http://127.0.0.1:9/docs?revision=1";
    const OTHER: &str = "http://127.0.0.1:9/docs?revision=2";

    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let observed_requests = Arc::clone(&requests);
    let grants = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let observed_grants = Arc::clone(&grants);
    let registry = Arc::new(ResearchRegistry::new(
        runtime.workspace_handle(),
        fixture.0.join("parent.research"),
        runtime.projection().session_id().clone(),
        fixture.descriptor(),
        WorkspaceInstructionPolicy::Disabled,
        move |_, _, web_urls, _| {
            observed_grants.lock().unwrap().push(web_urls.to_vec());
            Ok(Box::new(Script {
                calls: VecDeque::from([
                    (crate::tools::WEB_FETCH_OPERATION, json!({"url":SELECTED})),
                    (crate::tools::WEB_FETCH_OPERATION, json!({"url":OTHER})),
                ]),
                observed: Arc::clone(&observed_requests),
            }))
        },
    ));
    runtime.attach_research_registry(registry);

    background_turn(
        &mut runtime,
        json!({"task":FIRST,"background":true,"web_urls":["HTTP://127.0.0.1:9/docs?revision=1"]}),
    );
    let tasks = runtime.background_research_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(
        tasks[0].state,
        codepursuit_storage::BackgroundResearchTaskState::Completed
    );
    let child_id = tasks[0].child_session_id.clone();
    background_turn(
        &mut runtime,
        json!({"task":FOLLOWUP,"background":true,"child_session_id":child_id}),
    );
    let tasks = runtime.background_research_tasks().unwrap();
    assert_eq!(tasks.len(), 2);
    assert!(
        tasks
            .iter()
            .all(|task| task.state == codepursuit_storage::BackgroundResearchTaskState::Completed)
    );
    assert!(tasks.iter().all(|task| task.child_session_id == child_id));
    assert_ne!(tasks[0].task_id, tasks[1].task_id);
    assert_eq!(
        *grants.lock().unwrap(),
        vec![vec![SELECTED.to_owned()], vec![SELECTED.to_owned()]]
    );

    let view = runtime.product_view();
    let parent_calls: Vec<_> = view
        .items
        .iter()
        .filter_map(|item| match &item.content {
            crate::ProductViewContent::Tool(tool) if tool.operation == RESEARCH_OPERATION => {
                Some(tool)
            }
            _ => None,
        })
        .collect();
    assert_eq!(parent_calls.len(), 2);
    for call in parent_calls {
        assert!(call.resources.contains(&SELECTED.to_owned()), "{call:?}");
        assert!(
            call.egress_destinations
                .contains(&"http://127.0.0.1:9".to_owned()),
            "{call:?}"
        );
        assert!(
            matches!(&call.outcome, Some(CanonicalToolOutcome::Effect(effect)) if effect.outcome == EffectOutcome::Applied)
        );
    }
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 6);
    assert_eq!(
        research_request_user_inputs(&requests[0]),
        vec![(FIRST.to_owned(), vec![])]
    );
    assert_eq!(
        research_request_user_inputs(&requests[3]),
        vec![(FIRST.to_owned(), vec![]), (FOLLOWUP.to_owned(), vec![])]
    );
    drop(requests);

    let journal = skill_transfer_child_journal(&fixture, &child_id);
    let child = crate::ProductView::from_journal(&journal);
    let fetches: Vec<_> = child
        .items
        .iter()
        .filter_map(|item| match &item.content {
            crate::ProductViewContent::Tool(tool)
                if tool.operation == crate::tools::WEB_FETCH_OPERATION =>
            {
                Some(tool)
            }
            _ => None,
        })
        .collect();
    assert_eq!(fetches.len(), 4);
    for pair in fetches.chunks_exact(2) {
        let selected_arguments: serde_json::Value =
            serde_json::from_str(&pair[0].arguments).unwrap();
        let other_arguments: serde_json::Value = serde_json::from_str(&pair[1].arguments).unwrap();
        assert_eq!(selected_arguments["url"], SELECTED);
        assert_eq!(other_arguments["url"], OTHER);
        let Some(CanonicalToolOutcome::Effect(effect)) = &pair[0].outcome else {
            panic!(
                "selected background fetch did not reach the tool: {:?}",
                pair[0]
            );
        };
        assert_eq!(effect.outcome, EffectOutcome::Failed);
        assert!(
            effect
                .result
                .as_ref()
                .unwrap()
                .content()
                .as_str()
                .contains("public-address-policy denied")
        );
        assert!(matches!(
            &pair[1].outcome,
            Some(CanonicalToolOutcome::NotExecuted(outcome))
                if outcome.reason == ToolNotExecutedReason::AuthorizationDenied
        ));
    }
    drop(journal);

    skill_transfer_turn(
        &mut runtime,
        "Attempt to replace the continued child's selection.",
        Some(
            json!({"task":"Continue", "background":true, "child_session_id":child_id, "web_urls":[]}),
        ),
    );
    let view = runtime.product_view();
    assert!(
        view.items.iter().any(|item| matches!(
            &item.content,
            crate::ProductViewContent::ToolRejected { operation, arguments, .. }
                if operation == RESEARCH_OPERATION && arguments.contains("\"web_urls\":[]")
        )),
        "even an empty URL selection is invalid on continuation"
    );
    assert_eq!(grants.lock().unwrap().len(), 2);
    assert_eq!(runtime.background_research_tasks().unwrap().len(), 2);
}

#[test]
fn a09_3_descriptor_capacity_is_checked_before_research_approval() {
    use codepursuit_core::{RuntimeProgress, RuntimeStep};
    use codepursuit_protocol::CommandId;

    const CAP: usize = 64 * 1024;
    const TASK: &str = "Inspect the selected sources.";
    const SKILL: &str =
        "---\nname: audit\ndescription: Audit sources.\n---\nCite the selected source.\n";

    for (background, with_skill) in [(false, false), (true, true)] {
        for expected_bytes in [CAP, CAP + 1] {
            let fixture = Fixture::new();
            if with_skill {
                let path = fixture.0.join("workspace/.agents/skills/audit/SKILL.md");
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, SKILL).unwrap();
            }
            let workspace = Arc::new(
                ManagedWorkspace::open(
                    fixture.0.join("workspace"),
                    WorkspaceId::new("research-workspace").unwrap(),
                )
                .unwrap(),
            );
            let mut runtime = SessionRuntime::create_in_workspace(
                &fixture.0.join("parent.db"),
                workspace,
                SessionId::new("parent").unwrap(),
                &fixture.descriptor(),
                BuiltinToolPolicy::Coding,
                SessionApproval::RequireResponse,
                WorkspaceInstructionPolicy::Agents,
            )
            .unwrap();
            let child_requests = Arc::new(Mutex::new(Vec::new()));
            let factories = Arc::new(Mutex::new(Vec::new()));
            runtime.attach_research_registry(scoped_research_registry(
                &fixture,
                &runtime,
                None,
                Arc::new(Vec::new()),
                Arc::clone(&child_requests),
                Arc::clone(&factories),
                VecDeque::new(),
            ));
            let prompt = if with_skill {
                "/skill audit inspect the selected sources"
            } else {
                "Inspect the selected sources"
            };
            let RuntimeStep::ProviderDispatch {
                attempt_id,
                request,
            } = runtime
                .start_turn_step(
                    CommandId::new("descriptor-cap-start").unwrap(),
                    TurnId::new("descriptor-cap-turn").unwrap(),
                    prompt.to_owned(),
                    Vec::new(),
                )
                .unwrap()
            else {
                panic!("the parent Turn must reach its Provider");
            };
            let registry = runtime.research_registry_handle().unwrap();
            assert_eq!(registry.skill_input.is_some(), with_skill);
            let call_id = ToolCallId::new("same-provider-call").unwrap();
            let mut urls: Vec<String> = (0..8)
                .map(|index| {
                    let prefix = format!("https://example.test/{index}/");
                    let size = if index < 7 { 8150 } else { 7000 };
                    format!("{prefix}{}", "a".repeat(size - prefix.len()))
                })
                .collect();
            let snapshot = |urls: &[String]| {
                let intent = registry
                    .intent(
                        call_id.clone(),
                        TASK,
                        background,
                        None,
                        None,
                        None,
                        Some(urls),
                        None,
                    )
                    .unwrap();
                let grant: serde_json::Value =
                    serde_json::from_str(intent.normalized_arguments()).unwrap();
                assert_eq!(grant.get("skill_input").is_some(), with_skill);
                assert_eq!(grant.get("background").is_some(), background);
                let bytes = json!({
                    "parent_session_id": runtime.projection().session_id(),
                    "parent_attempt_id": &attempt_id,
                    "parent_intent": intent.digest().as_str(),
                    "grant": &grant,
                })
                .to_string()
                .len();
                (intent, grant, bytes)
            };
            let (_, _, initial_bytes) = snapshot(&urls);
            let added = expected_bytes.checked_sub(initial_bytes).unwrap();
            urls[7].push_str(&"a".repeat(added));
            assert!(urls[7].len() <= 8192);
            let (intent, grant, descriptor_bytes) = snapshot(&urls);
            assert_eq!(descriptor_bytes, expected_bytes);
            assert!(intent.normalized_arguments().len() <= CAP);
            let descriptor = child_descriptor(
                &fixture.descriptor(),
                runtime.projection().session_id(),
                &attempt_id,
                intent.digest().as_str(),
                grant,
                None,
            );
            if expected_bytes == CAP {
                assert_eq!(descriptor.unwrap().configuration_snapshot().len(), CAP);
            } else {
                assert!(
                    descriptor
                        .unwrap_err()
                        .detail()
                        .contains("configuration snapshot is too large")
                );
            }

            let mut arguments = json!({"task": TASK, "web_urls": urls});
            if background {
                arguments["background"] = json!(true);
            }
            assert!(arguments.to_string().len() <= CAP);
            let mut parent = Script {
                calls: VecDeque::from([(RESEARCH_OPERATION, arguments)]),
                observed: Arc::new(Mutex::new(Vec::new())),
            };
            let events = parent.send(request).unwrap();
            let step = runtime
                .complete_provider_step(attempt_id, Ok(events))
                .unwrap();
            let view = runtime.product_view();
            if expected_bytes == CAP {
                assert!(
                    matches!(
                        step,
                        RuntimeStep::Blocked(RuntimeProgress::ApprovalPending { .. })
                    ),
                    "a fitting descriptor must reach parent approval"
                );
                assert!(view.items.iter().any(|item| matches!(
                    &item.content,
                    crate::ProductViewContent::Tool(tool) if tool.operation == RESEARCH_OPERATION
                )));
            } else {
                let rejection = view.items.iter().find_map(|item| match &item.content {
                    crate::ProductViewContent::ToolRejected {
                        operation, message, ..
                    } if operation == RESEARCH_OPERATION => Some(message),
                    _ => None,
                });
                assert!(
                    rejection.is_some_and(
                        |message| message.contains("configuration snapshot is too large")
                    ),
                    "an oversized descriptor must be rejected by the planner before approval"
                );
                assert!(!view.items.iter().any(|item| matches!(
                    &item.content,
                    crate::ProductViewContent::Tool(tool) if tool.operation == RESEARCH_OPERATION
                )));
            }
            assert!(factories.lock().unwrap().is_empty());
            assert!(child_requests.lock().unwrap().is_empty());
            assert!(!fixture.0.join("parent.research").exists());
        }
    }
}

#[test]
fn a09_3_selected_mcp_search_child_grant_gap() {
    use codepursuit_storage::SessionCollaborationMode;

    const TOOL: &str = "mcp.project.search";
    const TASK: &str =
        "Read one.txt and investigate official release notes with mcp.project.search.";
    const SERVER: &str = r#"
import json, sys

calls = 0
for line in sys.stdin:
    request = json.loads(line)
    if 'id' not in request:
        continue
    method = request['method']
    if method == 'server/discover':
        result = {'supportedVersions': ['2026-07-28'], 'capabilities': {'tools': {}}}
    elif method == 'tools/list':
        result = {'tools': [
            {'name': name, 'description': 'Fixture ' + name,
             'inputSchema': {'type': 'object', 'properties': {'query': {'type': 'string'}},
                             'required': ['query']}}
            for name in ('search', 'other')]}
    elif method == 'tools/call':
        assert request['params']['name'] == 'search'
        calls += 1
        query = request['params']['arguments']['query']
        result = {'content': [{'type': 'text', 'text': json.dumps({'sequence': calls, 'query': query})}],
                  'isError': False}
    else:
        raise ValueError(method)
    result['resultType'] = 'complete'
    print(json.dumps({'jsonrpc': '2.0', 'id': request['id'], 'result': result}), flush=True)
"#;

    let fixture = Fixture::new();
    let workspace_root = fixture.0.join("workspace");
    std::fs::write(workspace_root.join("server.py"), SERVER).unwrap();
    let config = crate::ProductConfig::from_json(
        &json!({
            "schema_version": 2,
            "database_path": fixture.0.join("parent.db"),
            "workspace_root": workspace_root,
            "session_id": "parent",
            "workspace_id": "research-workspace",
            "provider": {
                "kind": "anthropic", "origin": "https://provider.invalid",
                "base_path": "/v1", "destination_fingerprint": "fixture",
                "api_revision": "2026-08-24", "model": "fixture-model",
                "transport_options_fingerprint": "fixture",
                "credential_env": "CODEPURSUIT_RESEARCH_MCP_FIXTURE_KEY"
            },
            "builtin_policy": "coding",
            "approval_policy": "allow_once",
            "instruction_policy": "disabled",
            "mcp_servers": [{
                "id": "project", "command": ["python3", "-u", "server.py"],
                "plan_search_tool": "search"
            }],
            "egress": {"expires_at_unix_ms": u64::MAX}
        })
        .to_string(),
    )
    .unwrap();
    let mut runtime = fixture.runtime();
    let mcp = Arc::new(crate::mcp::McpRegistry::load(
        runtime.workspace_handle(),
        &workspace_root,
        config.mcp_servers().iter().cloned(),
        None,
        ProcessCancellation::default(),
        Instant::now() + Duration::from_secs(10),
        |_| {},
    ));
    assert!(
        mcp.loading_issues().is_empty(),
        "{:?}",
        mcp.loading_issues()
    );
    runtime.attach_mcp_registry(Arc::clone(&mcp)).unwrap();
    runtime
        .set_collaboration_mode(SessionCollaborationMode::Plan, None)
        .unwrap();
    let parent_directory =
        crate::product::session_tool_directory(&runtime, SessionCollaborationMode::Plan).unwrap();
    assert!(parent_directory.iter().any(|tool| tool.name() == TOOL));
    assert!(
        parent_directory
            .iter()
            .all(|tool| tool.name() != "mcp.project.other")
    );
    assert!(
        parent_directory
            .iter()
            .any(|tool| tool.name() == RESEARCH_OPERATION)
    );

    let definition = research_tool();
    let schema = definition.input_schema();
    // The control does not select an MCP source, despite the schema offering one.
    let mut schema_fields: Vec<_> = schema["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    schema_fields.sort_unstable();
    assert_eq!(
        schema_fields,
        [
            "background",
            "child_session_id",
            "linked_workspace_id",
            "mcp_search_sources",
            "reference_ids",
            "task",
            "web_urls"
        ]
    );
    assert_eq!(schema["additionalProperties"], false);

    let child_requests = Arc::new(Mutex::new(Vec::new()));
    let child_observed = Arc::clone(&child_requests);
    let research = Arc::new(ResearchRegistry::new(
        runtime.workspace_handle(),
        fixture.0.join("parent.research"),
        runtime.projection().session_id().clone(),
        runtime.current_descriptor().clone(),
        WorkspaceInstructionPolicy::Disabled,
        move |_, _, _, _| {
            Ok(Box::new(Script {
                calls: VecDeque::from([
                    (WORKSPACE_READ_OPERATION, json!({"path":"one.txt"})),
                    (TOOL, json!({"query":"official release notes"})),
                ]),
                observed: Arc::clone(&child_observed),
            }))
        },
    ));
    runtime.attach_research_registry(Arc::clone(&research));
    let parent_requests = Arc::new(Mutex::new(Vec::new()));
    let mut parent = Script {
        calls: VecDeque::from([
            (TOOL, json!({"query":"parent control before"})),
            (RESEARCH_OPERATION, json!({"task":TASK})),
            (TOOL, json!({"query":"parent control after"})),
        ]),
        observed: Arc::clone(&parent_requests),
    };
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut runtime,
        &mut parent,
        Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &mut diagnostics,
        CliOptions {
            prompt: Some(
                "Search, delegate the investigation, then check the search service.".to_owned(),
            ),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(
        exit,
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(&diagnostics)
    );

    let parent_view = runtime.product_view();
    let parent_tools: Vec<_> = parent_view
        .items
        .iter()
        .filter_map(|item| match &item.content {
            crate::ProductViewContent::Tool(tool) => Some(tool),
            _ => None,
        })
        .collect();
    assert_eq!(parent_tools.len(), 3, "{parent_view:#?}");
    assert_eq!(parent_tools[1].operation, RESEARCH_OPERATION);
    let research_arguments: serde_json::Value =
        serde_json::from_str(&parent_tools[1].arguments).unwrap();
    assert_eq!(research_arguments["task"], TASK);
    let mut peer_results = Vec::new();
    for (tool, query) in [
        (parent_tools[0], "parent control before"),
        (parent_tools[2], "parent control after"),
    ] {
        assert_eq!(tool.operation, codepursuit_extensions::MCP_TOOL_OPERATION);
        assert_eq!(tool.principal_id, "project");
        let arguments: serde_json::Value = serde_json::from_str(&tool.arguments).unwrap();
        assert_eq!(
            arguments,
            json!({"name":"search", "arguments":{"query":query}})
        );
        let Some(CanonicalToolOutcome::Effect(effect)) = &tool.outcome else {
            panic!("parent search was not settled: {tool:?}");
        };
        assert_eq!(effect.outcome, EffectOutcome::Applied);
        peer_results.push(
            serde_json::from_str::<serde_json::Value>(
                effect.result.as_ref().unwrap().content().as_str(),
            )
            .unwrap(),
        );
    }
    assert_eq!(
        peer_results[0],
        json!({"sequence":1, "query":"parent control before"})
    );
    assert_eq!(
        peer_results[1],
        json!({"sequence":2, "query":"parent control after"})
    );

    let result = research_tool_result(&runtime);
    let child_id = SessionId::new(result["session_id"].as_str().unwrap()).unwrap();
    let requests = child_requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        research_request_user_inputs(&requests[0]),
        vec![(TASK.to_owned(), vec![])]
    );
    drop(requests);
    let journal = skill_transfer_child_journal(&fixture, child_id.as_str());
    let child_view = crate::ProductView::from_journal(&journal);
    drop(journal);
    let file_read = child_view
        .items
        .iter()
        .find_map(|item| match &item.content {
            crate::ProductViewContent::Tool(tool) if tool.operation == WORKSPACE_READ_OPERATION => {
                Some(tool)
            }
            _ => None,
        })
        .expect("child file read was recorded");
    let file_arguments: serde_json::Value = serde_json::from_str(&file_read.arguments).unwrap();
    assert_eq!(file_arguments["path"], "one.txt");
    let Some(CanonicalToolOutcome::Effect(effect)) = &file_read.outcome else {
        panic!("child file read was not settled: {file_read:?}");
    };
    assert_eq!(effect.outcome, EffectOutcome::Applied);
    assert!(
        effect
            .result
            .as_ref()
            .unwrap()
            .content()
            .as_str()
            .contains("first file")
    );
    let rejections: Vec<_> = child_view
        .items
        .iter()
        .filter_map(|item| match &item.content {
            crate::ProductViewContent::ToolRejected {
                operation,
                arguments,
                message,
                ..
            } if operation == TOOL => Some((arguments, message)),
            _ => None,
        })
        .collect();
    assert_eq!(rejections.len(), 1, "{child_view:#?}");
    let rejected_arguments: serde_json::Value = serde_json::from_str(rejections[0].0).unwrap();
    assert_eq!(
        rejected_arguments,
        json!({"query":"official release notes"})
    );
    assert_eq!(
        rejections[0].1.as_str(),
        "unsupported Builtin operation mcp.project.search"
    );
    assert!(child_view.items.iter().all(|item| !matches!(
        &item.content,
        crate::ProductViewContent::Tool(tool)
            if tool.operation == codepursuit_extensions::MCP_TOOL_OPERATION
    )));

    let (child_descriptor, scope) = research.read_follow_up_descriptor(&child_id).unwrap();
    let mut child_runtime = open_follow_up_runtime(
        &fixture.0.join("parent.research"),
        &runtime.workspace_handle(),
        &scope,
        WorkspaceInstructionPolicy::Disabled,
        &child_id,
        &child_descriptor,
    )
    .unwrap();
    child_runtime.attach_reference_directories(Arc::clone(&scope.references));
    child_runtime.attach_research_web_urls(scope.web_urls.clone());
    let child_directory =
        crate::product::session_tool_directory(&child_runtime, child_runtime.collaboration_mode())
            .unwrap();
    assert!(
        child_directory
            .iter()
            .any(|tool| tool.name() == WORKSPACE_READ_OPERATION)
    );
    assert!(child_directory.iter().all(|tool| tool.name() != TOOL));

    let observation = json!({
        "classification": "observation",
        "scope": "no MCP search source was granted to this research child",
        "parent": {
            "mode": "plan", "selected_tool": TOOL,
            "directory_contains_selected_tool": true,
            "directory_contains_unselected_tool": false,
            "search_results": peer_results
        },
        "research": {
            "input": {"task": TASK},
            "schema_fields": schema_fields,
            "additional_properties": false
        },
        "child": {
            "file_read": {"path": "one.txt", "outcome": "Applied"},
            "search": {
                "tool": TOOL, "arguments": rejected_arguments,
                "outcome": "ToolRejected", "message": rejections[0].1
            },
            "reopened_directory_contains_selected_tool": false,
            "service_calls": 0
        }
    });
    drop(child_runtime);
    drop(runtime);
    drop(research);
    drop(mcp);
    drop(fixture);
    eprintln!("RESEARCH_MCP_OBSERVATION={observation}");
}

#[test]
fn a09_3_research_explicit_mcp_source_field_is_admitted() {
    // An explicit source is part of the caller's task input. Availability and
    // authentication are checked by the registry after this input boundary.
    let selected = json!({
        "task": "Find the official release notes.",
        "mcp_search_sources": [{"server":"exa", "tool":"web_search_exa"}]
    });
    let parsed = serde_json::from_value::<ResearchTask>(selected);
    assert!(
        parsed.is_ok(),
        "explicit MCP source input rejected: {:?}",
        parsed.err()
    );

    let fixture = Fixture::new();
    let mut runtime = fixture.runtime();
    let children = Arc::new(Mutex::new(Vec::new()));
    let factories = Arc::new(Mutex::new(Vec::new()));
    runtime.attach_research_registry(scoped_research_registry(
        &fixture,
        &runtime,
        None,
        Arc::new(Vec::new()),
        Arc::clone(&children),
        Arc::clone(&factories),
        VecDeque::new(),
    ));
    skill_transfer_turn(
        &mut runtime,
        "Delegate without an external search source.",
        Some(json!({"task":"Summarize the task.", "mcp_search_sources":[]})),
    );
    assert!(
        research_tool_result(&runtime)["session_id"]
            .as_str()
            .is_some()
    );
    assert_eq!(factories.lock().unwrap().len(), 1);
}

#[test]
fn a09_3_research_mcp_input_rejects_untrusted_grants_and_continuation_selection() {
    let definition = research_tool();
    let schema = definition.input_schema();
    let item = &schema["properties"]["mcp_search_sources"]["items"];
    assert_eq!(item["additionalProperties"], false);
    assert_eq!(item["required"], json!(["server", "tool"]));
    assert_eq!(
        schema["properties"]["mcp_search_sources"]["uniqueItems"],
        true
    );

    for sources in [
        json!(null),
        json!("exa"),
        json!([null]),
        json!([{"server":"exa"}]),
        json!([{"server":"exa", "tool":"search", "endpoint":"https://other.invalid"}]),
        json!([{"server":"exa", "tool":"search", "authentication":"anonymous"}]),
        json!([{"server":null, "tool":"search"}]),
    ] {
        assert!(
            serde_json::from_value::<ResearchTask>(
                json!({"task":"inspect", "mcp_search_sources":sources})
            )
            .is_err()
        );
    }

    let fixture = Fixture::new();
    let runtime = fixture.runtime();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let registry = fixture.registry(&runtime, Arc::clone(&requests));
    let call_id = ToolCallId::new("mcp-input").unwrap();
    let omitted = registry
        .intent(
            call_id.clone(),
            "inspect",
            false,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let empty = registry
        .intent(
            call_id.clone(),
            "inspect",
            false,
            None,
            None,
            None,
            None,
            Some(&[]),
        )
        .unwrap();
    assert_eq!(omitted, empty);
    assert!(
        serde_json::from_str::<serde_json::Value>(empty.normalized_arguments())
            .unwrap()
            .get("mcp_search_sources")
            .is_none()
    );

    let missing = [ResearchMcpSelection {
        server: "exa".to_owned(),
        tool: "search".to_owned(),
    }];
    assert!(
        registry
            .intent(
                call_id.clone(),
                "inspect",
                false,
                None,
                None,
                None,
                None,
                Some(&missing)
            )
            .unwrap_err()
            .detail()
            .contains("unavailable")
    );
    let child_id = format!("research-{}", "a".repeat(64));
    for sources in [&[][..], &missing[..]] {
        let error = registry
            .intent(
                call_id.clone(),
                "continue",
                false,
                Some(&child_id),
                None,
                None,
                None,
                Some(sources),
            )
            .unwrap_err();
        assert!(
            error.detail().contains("only valid when creating"),
            "{error}"
        );
    }
    assert!(requests.lock().unwrap().is_empty());
}

#[test]
fn a09_3_research_start_reports_cancel_and_expired_deadline() {
    let cancelled = ProcessCancellation::default();
    cancelled.cancel();
    let error =
        remaining_research_time(&cancelled, Instant::now() + Duration::from_secs(1)).unwrap_err();
    assert_eq!(error.0, EffectOutcome::Cancelled);
    let error =
        remaining_research_time(&ProcessCancellation::default(), Instant::now()).unwrap_err();
    assert_eq!(error.0, EffectOutcome::TimedOut);
}

// Reuse the N10 HTTPS peer; each subprocess owns its OAuth store and temporary files.
fn research_mcp_https_child(test: &str) -> bool {
    const CHILD_ENV: &str = "CODEPURSUIT_RESEARCH_MCP_HTTPS_CHILD";
    if std::env::var_os(CHILD_ENV).is_some() {
        return true;
    }
    let outer = Fixture::new();
    let xdg = outer.0.join("xdg-state");
    std::fs::create_dir(&xdg).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture"])
        .env(CHILD_ENV, "1")
        .env("XDG_STATE_HOME", xdg)
        .env("TMPDIR", &outer.0)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

struct ResearchMcpHttpsPeer {
    child: std::process::Child,
    endpoint: String,
    certificate: Vec<u8>,
    requests: PathBuf,
}

impl ResearchMcpHttpsPeer {
    fn start(fixture: &Fixture, answer: bool) -> Self {
        use std::io::BufRead;
        use std::process::Stdio;

        let mut server = include_str!("../tests/support/n10_https_tls/server.py").to_owned();
        server = server.replace("import tempfile\n", "import tempfile\nimport time\n");
        server = server.replace(
            "            os.fsync(log.fileno())\n",
            "            os.fsync(log.fileno())\n        if method == 'server/discover' and os.path.exists(self.server.methods_log + '.slow'):\n            time.sleep(2)\n",
        );
        let existing_tool = "                        \"inputSchema\": {\"type\": \"object\", \"properties\": {}},\n                    }\n                ],";
        let two_tools = "                        \"inputSchema\": {\"type\": \"object\", \"properties\": {}},\n                    },\n                    {\"name\": \"other\", \"inputSchema\": {\"type\": \"object\", \"properties\": {}}}\n                ],";
        assert!(server.contains(existing_tool));
        server = server.replace(existing_tool, two_tools);
        if answer {
            let drop_response = "        if method == \"tools/call\":\n            self.close_connection = True\n            try:\n                self.connection.shutdown(socket.SHUT_RDWR)\n            except OSError:\n                pass\n            self.connection.close()\n            return\n\n";
            assert!(server.contains(drop_response));
            server = server.replace(drop_response, "");
            server = server.replace(
                "        if method == \"server/discover\":",
                "        if method == \"tools/call\":\n            result = {\"resultType\": \"complete\", \"content\": [{\"type\": \"text\", \"text\": json.dumps(request[\"params\"]) }], \"isError\": False}\n        elif method == \"server/discover\":",
            );
        }
        let requests = fixture.0.join("mcp-requests.jsonl");
        let certificate = fixture.0.join("mcp-certificate.pem");
        let child = std::process::Command::new("python3")
            .args(["-u", "-c", &server, "--certificate-output"])
            .arg(&certificate)
            .arg("--methods-log")
            .arg(&requests)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut peer = Self {
            child,
            endpoint: String::new(),
            certificate: Vec::new(),
            requests,
        };
        let mut ready = String::new();
        std::io::BufReader::new(peer.child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        let port = serde_json::from_str::<serde_json::Value>(&ready).unwrap()["port"]
            .as_u64()
            .unwrap();
        peer.endpoint = format!("https://127.0.0.1:{port}/mcp");
        peer.certificate = std::fs::read(certificate).unwrap();
        peer
    }

    fn requests(&self) -> Vec<serde_json::Value> {
        std::fs::read_to_string(&self.requests)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn stop(&mut self) {
        if self.child.try_wait().unwrap().is_none() {
            self.child.kill().unwrap();
        }
        self.child.wait().unwrap();
    }
}

impl Drop for ResearchMcpHttpsPeer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn research_mcp_http_parent(
    fixture: &Fixture,
    endpoint: &str,
    approval: SessionApproval,
) -> (SessionRuntime, Arc<McpRegistry>) {
    let workspace_root = fixture.0.join("workspace");
    let workspace = Arc::new(
        ManagedWorkspace::open(
            &workspace_root,
            WorkspaceId::new("research-workspace").unwrap(),
        )
        .unwrap(),
    );
    let mut runtime = SessionRuntime::create_in_workspace(
        &fixture.0.join("parent.db"),
        Arc::clone(&workspace),
        SessionId::new("parent").unwrap(),
        &fixture.descriptor(),
        BuiltinToolPolicy::Coding,
        approval,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let config = crate::ProductConfig::from_json(&json!({
        "schema_version":2, "database_path":fixture.0.join("parent.db"), "workspace_root":workspace_root,
        "session_id":"parent", "workspace_id":"research-workspace",
        "provider":{"kind":"anthropic", "origin":"https://provider.invalid", "base_path":"/v1", "destination_fingerprint":"fixture", "api_revision":"fixture", "model":"fixture", "transport_options_fingerprint":"fixture", "credential_env":"CODEPURSUIT_RESEARCH_MCP_FIXTURE_KEY"},
        "builtin_policy":"coding", "approval_policy":"allow_once", "instruction_policy":"disabled",
        "mcp_servers":[{"id":"remote", "transport":"streamable_http", "url":endpoint, "plan_search_tool":"inspect", "egress_expires_at_unix_ms":u64::MAX}],
        "egress":{"expires_at_unix_ms":u64::MAX}
    }).to_string()).unwrap();
    let mcp = Arc::new(McpRegistry::load(
        workspace,
        &workspace_root,
        config.mcp_servers().iter().cloned(),
        None,
        ProcessCancellation::default(),
        Instant::now() + Duration::from_secs(10),
        |_| {},
    ));
    assert!(
        mcp.loading_issues().is_empty(),
        "{:?}",
        mcp.loading_issues()
    );
    runtime.attach_mcp_registry(Arc::clone(&mcp)).unwrap();
    (runtime, mcp)
}

#[test]
fn a09_3_research_mcp_https_selected_scope_continuation_and_denial() {
    if !research_mcp_https_child(
        "research::tests::a09_3_research_mcp_https_selected_scope_continuation_and_denial",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let mut peer = ResearchMcpHttpsPeer::start(&fixture, true);
    let _tls =
        codepursuit_extensions::register_mcp_test_tls_root(&peer.endpoint, &peer.certificate)
            .unwrap();
    let (mut runtime, parent_mcp) =
        research_mcp_http_parent(&fixture, &peer.endpoint, SessionApproval::AllowOnce);
    let child_requests = Arc::new(Mutex::new(Vec::new()));
    let child_seen = Arc::clone(&child_requests);
    let directories = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let seen_directories = Arc::clone(&directories);
    let research = Arc::new(ResearchRegistry::new(
        runtime.workspace_handle(),
        fixture.0.join("parent.research"),
        runtime.projection().session_id().clone(),
        fixture.descriptor(),
        WorkspaceInstructionPolicy::Disabled,
        move |_, _, _, tools| {
            seen_directories
                .lock()
                .unwrap()
                .push(tools.iter().map(|tool| tool.name().to_owned()).collect());
            Ok(Box::new(Script {
                calls: VecDeque::from([
                    (
                        "mcp.remote.inspect",
                        json!({"query":"official release", "extra":"native argument"}),
                    ),
                    ("mcp.remote.other", json!({})),
                ]),
                observed: Arc::clone(&child_seen),
            }))
        },
    ));
    runtime.attach_research_registry(research);

    let selection = ResearchMcpSelection {
        server: "remote".to_owned(),
        tool: "inspect".to_owned(),
    };
    assert!(
        parent_mcp
            .research_sources(&[selection.clone(), selection.clone()])
            .err()
            .unwrap()
            .contains("duplicate")
    );
    assert!(
        parent_mcp
            .research_sources(&[ResearchMcpSelection {
                server: String::new(),
                tool: "inspect".to_owned()
            }])
            .err()
            .unwrap()
            .contains("non-empty")
    );
    skill_transfer_turn(
        &mut runtime,
        "Investigate with the selected search.",
        Some(json!({
            "task":"Inspect the official release.", "mcp_search_sources":[{"server":"remote", "tool":"inspect"}]
        })),
    );
    let result = research_tool_result(&runtime);
    let child_id = result["session_id"].as_str().unwrap().to_owned();
    let view = runtime.product_view();
    let call = view
        .items
        .iter()
        .find_map(|item| match &item.content {
            crate::ProductViewContent::Tool(tool) if tool.operation == RESEARCH_OPERATION => {
                Some(tool)
            }
            _ => None,
        })
        .unwrap();
    let grant: serde_json::Value = serde_json::from_str(&call.arguments).unwrap();
    assert_eq!(grant["mcp_search_sources"].as_array().unwrap().len(), 1);
    assert_eq!(grant["mcp_search_sources"][0]["server"], "remote");
    assert_eq!(grant["mcp_search_sources"][0]["tool"], "inspect");
    assert_eq!(grant["mcp_search_sources"][0]["endpoint"], peer.endpoint);
    assert_eq!(
        grant["mcp_search_sources"][0]["authentication"],
        "anonymous"
    );
    assert!(
        call.resources.contains(
            &grant["mcp_search_sources"][0]["resource"]
                .as_str()
                .unwrap()
                .to_owned()
        )
    );
    assert!(
        call.egress_destinations
            .iter()
            .any(|destination| peer.endpoint.starts_with(destination))
    );
    assert_eq!(
        *directories.lock().unwrap(),
        vec![vec!["mcp.remote.inspect".to_owned()]]
    );
    let journal = skill_transfer_child_journal(&fixture, &child_id);
    let child_view = crate::ProductView::from_journal(&journal);
    assert!(child_view.items.iter().any(|item| matches!(&item.content,
        crate::ProductViewContent::Tool(tool)
            if tool.operation == codepursuit_extensions::MCP_TOOL_OPERATION
            && matches!(&tool.outcome, Some(CanonicalToolOutcome::Effect(effect)) if effect.outcome == EffectOutcome::Applied))));
    assert!(child_view.items.iter().any(|item| matches!(&item.content,
        crate::ProductViewContent::ToolRejected { operation, .. } if operation == "mcp.remote.other")));
    drop(journal);
    let calls: Vec<_> = peer
        .requests()
        .into_iter()
        .filter(|r| r["method"] == "tools/call")
        .collect();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["params"]["name"], "inspect");
    assert_eq!(
        calls[0]["params"]["arguments"],
        json!({"query":"official release", "extra":"native argument"})
    );

    let mut parent = SkillTransferParent {
        inner: Script {
            calls: VecDeque::from([
                (
                    RESEARCH_OPERATION,
                    json!({"task":"Continue with the same source.", "child_session_id":child_id, "background":true}),
                ),
                (RESEARCH_WAIT_OPERATION, json!({})),
            ]),
            observed: Arc::new(Mutex::new(Vec::new())),
        },
        mutation: None,
    };
    let exit = serve_cli(
        &mut runtime,
        &mut parent,
        Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &mut Vec::new(),
        CliOptions {
            prompt: Some("Continue and wait.".to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    let tasks = runtime.background_research_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(
        tasks[0].state,
        codepursuit_storage::BackgroundResearchTaskState::Completed
    );
    assert_eq!(tasks[0].child_session_id.as_str(), child_id);
    assert_eq!(
        *directories.lock().unwrap(),
        vec![vec!["mcp.remote.inspect".to_owned()]; 2]
    );
    let calls = peer
        .requests()
        .into_iter()
        .filter(|r| r["method"] == "tools/call")
        .count();
    assert_eq!(calls, 2);
    let parent_view = runtime.product_view();
    let parent_grants: Vec<_> = parent_view.items.iter().filter_map(|item| match &item.content {
        crate::ProductViewContent::Tool(tool) if tool.operation == RESEARCH_OPERATION => Some(serde_json::from_str::<serde_json::Value>(&tool.arguments).unwrap()["mcp_search_sources"].clone()),
        _ => None,
    }).collect();
    assert_eq!(parent_grants.len(), 2);
    assert_eq!(parent_grants[0], parent_grants[1]);

    // Rebinding the configured endpoint cannot silently change the saved task grant.
    let rebound_endpoint = peer.endpoint.replace("/mcp", "/rebound");
    drop(_tls);
    let rebound_tls =
        codepursuit_extensions::register_mcp_test_tls_root(&rebound_endpoint, &peer.certificate)
            .unwrap();
    let rebound_config = crate::product::McpServerConfig {
        id: "remote".to_owned(),
        command: None,
        transport: Some("streamable_http".to_owned()),
        url: Some(rebound_endpoint),
        credential_env: None,
        egress_expires_at_unix_ms: Some(u64::MAX),
        protocol_version: None,
        preview_port: None,
        plan_search_tool: Some("inspect".to_owned()),
    };
    let rebound = Arc::new(McpRegistry::load(
        runtime.workspace_handle(),
        &fixture.0.join("workspace"),
        [rebound_config],
        None,
        ProcessCancellation::default(),
        Instant::now() + Duration::from_secs(5),
        |_| {},
    ));
    assert!(
        rebound.loading_issues().is_empty(),
        "{:?}",
        rebound.loading_issues()
    );
    runtime.attach_mcp_registry(rebound).unwrap();
    let before = peer.requests().len();
    skill_transfer_turn(
        &mut runtime,
        "Try the rebound source.",
        Some(json!({"task":"Continue", "child_session_id":child_id})),
    );
    assert_eq!(peer.requests().len(), before);
    assert_eq!(directories.lock().unwrap().len(), 2);
    assert!(
        runtime
            .product_view()
            .items
            .iter()
            .any(|item| matches!(&item.content,
        crate::ProductViewContent::ToolRejected { operation, message, .. }
            if operation == RESEARCH_OPERATION && message.contains("no longer matches")))
    );
    drop(rebound_tls);
    let _tls =
        codepursuit_extensions::register_mcp_test_tls_root(&peer.endpoint, &peer.certificate)
            .unwrap();

    // Revocation is observed from the current parent registry before any new child connection.
    let empty_mcp = Arc::new(McpRegistry::load(
        runtime.workspace_handle(),
        &fixture.0.join("workspace"),
        Vec::<crate::product::McpServerConfig>::new(),
        None,
        ProcessCancellation::default(),
        Instant::now() + Duration::from_secs(5),
        |_| {},
    ));
    runtime.attach_mcp_registry(empty_mcp).unwrap();
    let before = peer.requests().len();
    let child_before_read = child_requests.lock().unwrap().len();
    let reference = &result["result_source"];
    let read_arguments: ResearchResultRead = serde_json::from_value(json!({
        "attempt_id": reference["attempt_id"],
        "effect_id": reference["effect_id"]
    }))
    .unwrap();
    let read_registry = runtime.research_registry_handle().unwrap();
    let read_intent = read_registry
        .result_read_intent(
            ToolCallId::new("revoked-source-read").unwrap(),
            &read_arguments,
        )
        .unwrap();
    assert!(read_registry.authorizes(&read_intent));
    let read = read_registry.execute_result_read(&read_intent).unwrap();
    assert_eq!(read.outcome(), EffectOutcome::Applied);
    let (_, answer) = read
        .result()
        .content()
        .as_str()
        .split_once("\n\n--- original untrusted research answer ---\n")
        .unwrap();
    assert_eq!(answer, result["summary"].as_str().unwrap());
    assert_eq!(peer.requests().len(), before);
    assert_eq!(child_requests.lock().unwrap().len(), child_before_read);
    assert_eq!(directories.lock().unwrap().len(), 2);
    skill_transfer_turn(
        &mut runtime,
        "Try the revoked source.",
        Some(json!({"task":"Continue", "child_session_id":child_id})),
    );
    assert_eq!(peer.requests().len(), before);
    assert_eq!(directories.lock().unwrap().len(), 2);
    assert!(runtime.product_view().items.iter().any(|item| matches!(&item.content,
        crate::ProductViewContent::ToolRejected { operation, .. } if operation == RESEARCH_OPERATION)));

    let deny_fixture = Fixture::new();
    let (mut denied, _) =
        research_mcp_http_parent(&deny_fixture, &peer.endpoint, SessionApproval::Deny);
    let denied_factories = Arc::new(AtomicU64::new(0));
    let denied_seen = Arc::clone(&denied_factories);
    denied.attach_research_registry(Arc::new(ResearchRegistry::new(
        denied.workspace_handle(),
        deny_fixture.0.join("parent.research"),
        denied.projection().session_id().clone(),
        deny_fixture.descriptor(),
        WorkspaceInstructionPolicy::Disabled,
        move |_, _, _, _| {
            denied_seen.fetch_add(1, Ordering::SeqCst);
            Err(RuntimePortError::new(
                "denied research must not create a Provider",
            ))
        },
    )));
    let before = peer.requests().len();
    skill_transfer_turn(
        &mut denied,
        "Deny research.",
        Some(
            json!({"task":"Inspect", "mcp_search_sources":[{"server":"remote", "tool":"inspect"}]}),
        ),
    );
    assert_eq!(peer.requests().len(), before);
    assert_eq!(denied_factories.load(Ordering::SeqCst), 0);
    assert!(!deny_fixture.0.join("parent.research").exists());
    assert!(
        denied
            .product_view()
            .items
            .iter()
            .any(|item| matches!(&item.content,
        crate::ProductViewContent::Tool(tool) if tool.operation == RESEARCH_OPERATION
            && matches!(&tool.outcome, Some(CanonicalToolOutcome::NotExecuted(outcome))
                if outcome.reason == codepursuit_protocol::ToolNotExecutedReason::ApprovalDenied)))
    );

    runtime
        .attach_mcp_registry(Arc::clone(&parent_mcp))
        .unwrap();
    let registry = runtime.research_registry_handle().unwrap();
    let child_session = SessionId::new(child_id.as_str()).unwrap();
    let (descriptor, scope) = registry.read_follow_up_descriptor(&child_session).unwrap();
    let mut child = open_follow_up_runtime(
        &fixture.0.join("parent.research"),
        &runtime.workspace_handle(),
        &scope,
        WorkspaceInstructionPolicy::Disabled,
        &child_session,
        &descriptor,
    )
    .unwrap();
    let cancelled = ProcessCancellation::default();
    cancelled.cancel();
    assert_eq!(
        prepare_research_mcp(
            &mut child,
            &scope,
            runtime.workspace_handle(),
            &cancelled,
            Instant::now() + Duration::from_secs(1)
        )
        .unwrap_err()
        .0,
        EffectOutcome::Cancelled
    );
    assert_eq!(
        prepare_research_mcp(
            &mut child,
            &scope,
            runtime.workspace_handle(),
            &ProcessCancellation::default(),
            Instant::now()
        )
        .unwrap_err()
        .0,
        EffectOutcome::TimedOut
    );
    // The same absolute deadline also applies while the HTTPS peer is loading.
    std::fs::write(peer.requests.with_extension("jsonl.slow"), b"slow").unwrap();
    assert_eq!(
        prepare_research_mcp(
            &mut child,
            &scope,
            runtime.workspace_handle(),
            &ProcessCancellation::default(),
            Instant::now() + Duration::from_millis(100)
        )
        .unwrap_err()
        .0,
        EffectOutcome::TimedOut
    );
    drop(child);

    // A new load failure must not return the completed previous Turn as this invocation's answer.
    let old_summary = result["summary"].as_str().unwrap();
    peer.stop();
    skill_transfer_turn(
        &mut runtime,
        "Continue with the unavailable source.",
        Some(json!({"task":"Continue", "child_session_id":child_id})),
    );
    let view = runtime.product_view();
    let failed = view
        .items
        .iter()
        .rev()
        .find_map(|item| match &item.content {
            crate::ProductViewContent::Tool(tool) if tool.operation == RESEARCH_OPERATION => {
                match &tool.outcome {
                    Some(CanonicalToolOutcome::Effect(effect)) => Some(effect),
                    _ => None,
                }
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(failed.outcome, EffectOutcome::Failed);
    let detail = failed.result.as_ref().unwrap().content().as_str();
    assert!(detail.contains("load research MCP"), "{detail}");
    assert!(!detail.contains(old_summary));
    assert_eq!(directories.lock().unwrap().len(), 2);

    let mut parent = SkillTransferParent {
        inner: Script {
            calls: VecDeque::from([
                (
                    RESEARCH_OPERATION,
                    json!({"task":"Continue after load failure.", "child_session_id":child_id, "background":true}),
                ),
                (RESEARCH_WAIT_OPERATION, json!({})),
            ]),
            observed: Arc::new(Mutex::new(Vec::new())),
        },
        mutation: None,
    };
    let exit = serve_cli(
        &mut runtime,
        &mut parent,
        Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &mut Vec::new(),
        CliOptions {
            prompt: Some("Continue and wait for the load failure.".to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    let tasks = runtime.background_research_tasks().unwrap();
    let failed = tasks
        .iter()
        .find(|task| task.objective == "Continue after load failure.")
        .unwrap();
    assert_eq!(
        failed.state,
        codepursuit_storage::BackgroundResearchTaskState::Failed
    );
    let terminal: serde_json::Value =
        serde_json::from_str(failed.terminal_json.as_ref().unwrap()).unwrap();
    assert_eq!(terminal["model_requests"], 0);
    assert!(
        terminal["summary"]
            .as_str()
            .unwrap()
            .contains("load research MCP")
    );
    assert!(!terminal["summary"].as_str().unwrap().contains(old_summary));
    assert_eq!(directories.lock().unwrap().len(), 2);
}

#[test]
fn stop_observes_the_terminal_record_when_the_owner_reaps_during_join() {
    use codepursuit_storage::BackgroundResearchTaskState;
    let fixture = Fixture::new();
    let runtime = fixture.runtime();
    let registry = fixture.registry(&runtime, Arc::new(Mutex::new(Vec::new())));
    let tasks = registry.task_registry();
    let mut task = codepursuit_storage::BackgroundResearchTask {
        task_id: "research-loading".to_owned(),
        child_session_id: "research-child".to_owned(),
        turn_id: "turn".to_owned(),
        attempt_id: "attempt".to_owned(),
        tool_call_id: "launch".to_owned(),
        effect_id: "effect".to_owned(),
        intent_digest: "intent".to_owned(),
        objective: "Inspect".to_owned(),
        model: "fixture".to_owned(),
        effort: None,
        state: BackgroundResearchTaskState::Running,
        terminal_json: None,
        created_at_milliseconds: 1,
        updated_at_milliseconds: 1,
    };
    let id = task.task_id.clone();
    tasks.cache_task(task.clone());
    let intent = registry
        .control_intent(
            ToolCallId::new("stop").unwrap(),
            RESEARCH_STOP_OPERATION,
            &ResearchControl {
                task_id: id.clone(),
                timeout_ms: None,
            },
        )
        .unwrap();
    // An active task without a worker or a terminal record still needs recovery.
    let stop = || {
        registry
            .execute_control(&intent, ProcessCancellation::default())
            .unwrap()
    };
    assert_eq!(stop().outcome(), EffectOutcome::OutcomeUnknown);

    let cancellation = ProcessCancellation::default();
    let signal = cancellation.clone();
    let owner = Arc::clone(&tasks);
    let join = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !signal.is_cancelled() {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        // Reconciliation publishes the terminal record before dropping the handle.
        task.state = BackgroundResearchTaskState::Cancelled;
        task.terminal_json =
            Some(json!({"summary":"Cancelled while loading MCP","model_requests":0}).to_string());
        owner.cache_task(task.clone());
        owner.remove(&task.task_id);
    });
    tasks.handles.lock().unwrap().insert(
        id,
        Arc::new(ResearchWorker {
            cancellation,
            state: Mutex::new(ResearchWorkerState { completion: None }),
            completed: Condvar::new(),
            join: Mutex::new(Some(join)),
        }),
    );
    let result = stop();
    assert_eq!(result.outcome(), EffectOutcome::Applied);
    let payload: serde_json::Value =
        serde_json::from_str(result.result().content().as_str()).unwrap();
    assert_eq!(payload["state"], "cancelled");
    assert_eq!(payload["model_requests"], 0);
    assert_eq!(payload["summary"], "Cancelled while loading MCP");
}

#[test]
fn a09_3_research_mcp_https_cancel_during_background_discovery() {
    if !research_mcp_https_child(
        "research::tests::a09_3_research_mcp_https_cancel_during_background_discovery",
    ) {
        return;
    }
    struct StopOnDiscovery {
        inner: Script,
        requests: PathBuf,
    }
    impl ProviderPort for StopOnDiscovery {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            if self
                .inner
                .calls
                .front()
                .is_some_and(|(operation, _)| *operation == RESEARCH_STOP_OPERATION)
            {
                let task_id = research_outputs(&request)
                    .iter()
                    .filter_map(|output| serde_json::from_str::<serde_json::Value>(output).ok())
                    .find_map(|value| value["task_id"].as_str().map(str::to_owned))
                    .unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    let requests = std::fs::read_to_string(&self.requests).unwrap();
                    let discoveries = requests
                        .lines()
                        .filter(|line| line.contains("server/discover"))
                        .count();
                    if discoveries >= 2 {
                        break;
                    }
                    assert!(Instant::now() < deadline, "child discovery did not start");
                    thread::sleep(Duration::from_millis(5));
                }
                self.inner.calls.front_mut().unwrap().1 = json!({"task_id":task_id});
            }
            self.inner.send(request)
        }
        fn cancel(
            &mut self,
            attempt: &ModelAttemptId,
        ) -> Result<codepursuit_core::ProviderCancellationOutcome, RuntimePortError> {
            self.inner.cancel(attempt)
        }
    }
    impl CancellableProviderPort for StopOnDiscovery {
        type Cancellation = ProcessCancellation;
        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            self.inner.prepare_dispatch()
        }
        fn set_tool_directory(
            &mut self,
            tools: Vec<ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            self.inner.set_tool_directory(tools)
        }
    }

    let fixture = Fixture::new();
    let peer = ResearchMcpHttpsPeer::start(&fixture, true);
    let _tls =
        codepursuit_extensions::register_mcp_test_tls_root(&peer.endpoint, &peer.certificate)
            .unwrap();
    let (mut runtime, _parent_mcp) =
        research_mcp_http_parent(&fixture, &peer.endpoint, SessionApproval::AllowOnce);
    let factories = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&factories);
    runtime.attach_research_registry(Arc::new(ResearchRegistry::new(
        runtime.workspace_handle(),
        fixture.0.join("parent.research"),
        runtime.projection().session_id().clone(),
        fixture.descriptor(),
        WorkspaceInstructionPolicy::Disabled,
        move |_, _, _, _| {
            seen.fetch_add(1, Ordering::SeqCst);
            Err(RuntimePortError::new(
                "cancelled load must not create a Provider",
            ))
        },
    )));
    std::fs::write(peer.requests.with_extension("jsonl.slow"), b"slow").unwrap();
    let mut parent = StopOnDiscovery {
        inner: Script {
            calls: VecDeque::from([
                (
                    RESEARCH_OPERATION,
                    json!({"task":"Inspect", "background":true, "mcp_search_sources":[{"server":"remote", "tool":"inspect"}]}),
                ),
                (RESEARCH_STOP_OPERATION, json!({})),
            ]),
            observed: Arc::new(Mutex::new(Vec::new())),
        },
        requests: peer.requests.clone(),
    };
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut runtime,
        &mut parent,
        Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &mut diagnostics,
        CliOptions {
            prompt: Some("Start and stop research.".to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(
        exit,
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(&diagnostics)
    );
    let tasks = runtime.background_research_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(
        tasks[0].state,
        codepursuit_storage::BackgroundResearchTaskState::Cancelled
    );
    let terminal: serde_json::Value =
        serde_json::from_str(tasks[0].terminal_json.as_ref().unwrap()).unwrap();
    assert_eq!(terminal["model_requests"], 0);
    assert!(
        terminal["summary"]
            .as_str()
            .unwrap()
            .contains("loading MCP")
    );
    assert_eq!(factories.load(Ordering::SeqCst), 0);
    assert_eq!(
        peer.requests()
            .iter()
            .filter(|request| request["method"] == "tools/call")
            .count(),
        0
    );

    std::fs::remove_file(peer.requests.with_extension("jsonl.slow")).unwrap();
    let parent_arguments = json!({"query":"parent after child cancellation"});
    let mut parent = Script {
        calls: VecDeque::from([("mcp.remote.inspect", parent_arguments.clone())]),
        observed: Arc::new(Mutex::new(Vec::new())),
    };
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut runtime,
        &mut parent,
        Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &mut diagnostics,
        CliOptions {
            prompt: Some("Use the parent search after cancellation.".to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(
        exit,
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(&diagnostics)
    );
    let view = runtime.product_view();
    let parent_call = view
        .items
        .iter()
        .rev()
        .find_map(|item| match &item.content {
            crate::ProductViewContent::Tool(tool)
                if tool.operation == codepursuit_extensions::MCP_TOOL_OPERATION
                    && tool.principal_id == "remote" =>
            {
                Some(tool)
            }
            _ => None,
        })
        .expect("the parent search must be recorded");
    assert!(matches!(&parent_call.outcome,
        Some(CanonicalToolOutcome::Effect(effect)) if effect.outcome == EffectOutcome::Applied));
    let calls: Vec<_> = peer
        .requests()
        .into_iter()
        .filter(|request| request["method"] == "tools/call")
        .collect();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0]["params"]["name"], "inspect");
    assert_eq!(calls[0]["params"]["arguments"], parent_arguments);
}

#[test]
fn a09_3_research_mcp_https_unknown_reopen_never_resends() {
    if !research_mcp_https_child(
        "research::tests::a09_3_research_mcp_https_unknown_reopen_never_resends",
    ) {
        return;
    }
    let fixture = Fixture::new();
    let peer = ResearchMcpHttpsPeer::start(&fixture, false);
    let _tls =
        codepursuit_extensions::register_mcp_test_tls_root(&peer.endpoint, &peer.certificate)
            .unwrap();
    let (mut runtime, parent_mcp) =
        research_mcp_http_parent(&fixture, &peer.endpoint, SessionApproval::AllowOnce);
    let factories = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&factories);
    let research = Arc::new(ResearchRegistry::new(
        runtime.workspace_handle(),
        fixture.0.join("parent.research"),
        runtime.projection().session_id().clone(),
        fixture.descriptor(),
        WorkspaceInstructionPolicy::Disabled,
        move |_, _, _, _| {
            seen.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Script {
                calls: VecDeque::from([("mcp.remote.inspect", json!({"query":"release"}))]),
                observed: Arc::new(Mutex::new(Vec::new())),
            }))
        },
    ));
    runtime.attach_research_registry(Arc::clone(&research));
    let mut parent = SkillTransferParent {
        inner: Script {
            calls: VecDeque::from([
                (
                    RESEARCH_OPERATION,
                    json!({"task":"Inspect", "background":true, "mcp_search_sources":[{"server":"remote", "tool":"inspect"}]}),
                ),
                (RESEARCH_WAIT_OPERATION, json!({})),
            ]),
            observed: Arc::new(Mutex::new(Vec::new())),
        },
        mutation: None,
    };
    let exit = serve_cli(
        &mut runtime,
        &mut parent,
        Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &mut Vec::new(),
        CliOptions {
            prompt: Some("Run research and wait.".to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(exit, RunExit::Success);
    let tasks = runtime.background_research_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(
        tasks[0].state,
        codepursuit_storage::BackgroundResearchTaskState::OutcomeUnknown
    );
    let child_id = tasks[0].child_session_id.clone();
    let journal = skill_transfer_child_journal(&fixture, &child_id);
    let child_view = crate::ProductView::from_journal(&journal);
    let effect = child_view
        .items
        .iter()
        .find_map(|item| match &item.content {
            crate::ProductViewContent::Tool(tool)
                if tool.operation == codepursuit_extensions::MCP_TOOL_OPERATION =>
            {
                Some(tool)
            }
            _ => None,
        })
        .unwrap();
    assert!(
        matches!(&effect.outcome, Some(CanonicalToolOutcome::Effect(outcome)) if outcome.outcome == EffectOutcome::OutcomeUnknown)
    );
    assert_eq!(
        effect.effects[0].recovery,
        crate::EffectRecoveryView::ManualRecovery
    );
    drop(journal);
    assert_eq!(
        peer.requests()
            .iter()
            .filter(|request| request["method"] == "tools/call")
            .count(),
        1
    );
    let count = peer.requests().len();
    let child_session = SessionId::new(child_id.as_str()).unwrap();
    let registry = runtime.research_registry_handle().unwrap();
    let (descriptor, _) = registry.read_follow_up_descriptor(&child_session).unwrap();
    drop(registry);
    drop(runtime);
    let mut reopened = fixture.runtime();
    reopened.attach_mcp_registry(parent_mcp).unwrap();
    reopened.attach_research_registry(research);
    let child_db = fixture.0.join("parent.research").join(format!(
        "{}.db",
        research_child_identity_from_id(&child_session)
    ));
    let reopened_child = SessionRuntime::open_in_workspace(
        &child_db,
        reopened.workspace_handle(),
        child_session.clone(),
        &descriptor,
        BuiltinToolPolicy::Research,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    assert_eq!(
        reopened_child
            .projection()
            .current_turn()
            .unwrap()
            .terminal(),
        Some(codepursuit_core::TurnTerminalState::RecoveryRequired)
    );
    drop(reopened_child);
    assert_eq!(
        peer.requests().len(),
        count,
        "opening Sessions must not resend a child MCP call"
    );
    let registry = reopened.research_registry_handle().unwrap();
    let intent = registry
        .intent(
            ToolCallId::new("unknown-continuation").unwrap(),
            "Continue",
            false,
            Some(&child_id),
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let result = registry
        .execute(
            &intent,
            &ModelAttemptId::new("unknown-continuation-attempt").unwrap(),
            ProcessCancellation::default(),
            Arc::new(|_| {}),
            None,
        )
        .unwrap();
    assert_eq!(result.outcome(), EffectOutcome::Failed);
    assert!(
        result.result().content().as_str().contains("unresolved")
            || result.result().content().as_str().contains("recovery")
    );
    assert_eq!(factories.load(Ordering::SeqCst), 1);
    assert_eq!(peer.requests().len(), count);
}
