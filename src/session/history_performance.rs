//! Manual, local long-history baseline. The caller owns and removes the work directory.

use super::*;
use crate::tools::BuiltinToolExecutor;
use codepursuit_core::{
    AccountProfileIdentity, ContextFragmentContent, ContextFragmentKind, EffectDispatch,
    ProviderApiSurfaceV1, ProviderEndpointV1, ProviderKind, ProviderTerminal,
    ProviderTransportOptionsFingerprint, TurnTerminalState,
};
use codepursuit_protocol::AssistantItemId;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::hint::black_box;

const SESSION: &str = "history-baseline-session";
const WORKSPACE: &str = "history-baseline-workspace";
const INPUT: &str = "nested/input.txt";
const INPUT_TEXT: &str = "history baseline input\n";
const NESTED_RULE: &str = "history baseline nested instruction";
const CALLS_PER_ATTEMPT: usize = 100;
const RESEARCH_BUDGET_BYTES: usize = 128 * 1024 * 1024;
const TAIL_SAMPLE_CALLS: usize = 10;
const CACHED_DIRECTORY_LOOKUPS_PER_SAMPLE: usize = 100_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoryShape {
    FixedTurns,
    SingleTurn,
}

impl HistoryShape {
    fn from_environment() -> Self {
        match std::env::var("CODEPURSUIT_PERF_HISTORY_SHAPE") {
            Ok(value) if value == "fixed-turns" => Self::FixedTurns,
            Ok(value) if value == "single-turn" => Self::SingleTurn,
            Err(std::env::VarError::NotPresent) => Self::FixedTurns,
            Ok(value) => panic!("invalid CODEPURSUIT_PERF_HISTORY_SHAPE: {value}"),
            Err(error) => panic!("cannot read CODEPURSUIT_PERF_HISTORY_SHAPE: {error}"),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::FixedTurns => "fixed-turns",
            Self::SingleTurn => "single-turn",
        }
    }
}

// A fixture-only unit: one compiled context byte is one synthetic token.
// The production normal-mode threshold reserves ten percent of the ceiling.
#[derive(Debug)]
struct FixtureBudgetConsumer;

impl ContextBudgetConsumer for FixtureBudgetConsumer {
    fn assess(
        &self,
        context: &codepursuit_core::CompiledContext,
    ) -> Result<codepursuit_core::ContextBudgetAssessment, codepursuit_core::ContextBudgetError>
    {
        Ok(codepursuit_core::ContextBudgetAssessment::new(
            u64::try_from(context.total_bytes()).unwrap(),
            Some(RESEARCH_BUDGET_BYTES as u64),
            None,
            ContextReserveSource::Unknown,
            Some(ContextLimitSource::ExplicitConfiguration),
            0,
            false,
        ))
    }
}

#[test]
#[ignore = "manual local performance baseline; requires CODEPURSUIT_PERF_* environment"]
fn history_baseline() {
    let work_dir = PathBuf::from(std::env::var_os("CODEPURSUIT_PERF_WORK_DIR").unwrap());
    let result_path = PathBuf::from(std::env::var_os("CODEPURSUIT_PERF_RESULT").unwrap());
    let calls: usize = std::env::var("CODEPURSUIT_PERF_CALLS")
        .unwrap()
        .parse()
        .unwrap();
    let phase = std::env::var("CODEPURSUIT_PERF_PHASE").unwrap();
    let shape = HistoryShape::from_environment();
    assert!(work_dir.is_absolute() && work_dir.is_dir());
    assert!(result_path.is_absolute());
    assert!(matches!(calls, 100 | 1_000 | 10_000));

    let result = match phase.as_str() {
        "prepare" => prepare(&work_dir, calls, shape),
        "measure" => measure(&work_dir, calls, shape),
        _ => panic!("CODEPURSUIT_PERF_PHASE must be prepare or measure"),
    };
    std::fs::write(result_path, serde_json::to_vec_pretty(&result).unwrap()).unwrap();
}

fn descriptor() -> SessionDescriptor {
    SessionDescriptor::new(
        ProviderTargetV1::new(
            ProviderKind::new("fixture").unwrap(),
            ProviderEndpointV1::new("https://fixture.invalid", "/v1", "history-baseline").unwrap(),
            AccountProfileIdentity::Anonymous,
            ProviderApiSurfaceV1::new("fixture", "v1").unwrap(),
            ProviderModelIdentity::new("fixture-model").unwrap(),
            ProviderTransportOptionsFingerprint::new("fixture-transport").unwrap(),
        ),
        "{}",
    )
    .unwrap()
}

fn open_runtime(work_dir: &Path, descriptor: &SessionDescriptor) -> SessionRuntime {
    open_runtime_for_session(work_dir, descriptor, SessionId::new(SESSION).unwrap())
}

fn open_runtime_for_session(
    work_dir: &Path,
    descriptor: &SessionDescriptor,
    session_id: SessionId,
) -> SessionRuntime {
    SessionRuntime::open(
        work_dir.join("runtime.db"),
        work_dir.join("workspace"),
        session_id,
        WorkspaceId::new(WORKSPACE).unwrap(),
        descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Agents,
    )
    .unwrap()
}

fn prepare_workspace(work_dir: &Path) -> PathBuf {
    let workspace_root = work_dir.join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    std::fs::create_dir(workspace_root.join("nested")).unwrap();
    std::fs::write(workspace_root.join(INPUT), INPUT_TEXT).unwrap();
    std::fs::write(
        workspace_root.join("AGENTS.md"),
        "history baseline root instruction\n",
    )
    .unwrap();
    std::fs::write(
        workspace_root.join("nested/AGENTS.md"),
        format!("{NESTED_RULE}\n"),
    )
    .unwrap();
    workspace_root
}

fn prepare(work_dir: &Path, calls: usize, shape: HistoryShape) -> Value {
    let started = Instant::now();
    let workspace_root = prepare_workspace(work_dir);
    let mut runtime = SessionRuntime::create(
        work_dir.join("runtime.db"),
        &workspace_root,
        SessionId::new(SESSION).unwrap(),
        WorkspaceId::new(WORKSPACE).unwrap(),
        &descriptor(),
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Agents,
    )
    .unwrap();
    if shape == HistoryShape::FixedTurns {
        runtime
            .attach_context_budget_consumer(Some(Arc::new(FixtureBudgetConsumer)))
            .unwrap();
    }

    let mut settled = 0;
    let mut single_dispatches = 0;
    let mut parallel_dispatches = 0;
    let mut research_budget_installed = false;
    let mut settlement_samples = Vec::new();
    let mut continuing_attempt = None;
    for first in (0..calls).step_by(CALLS_PER_ATTEMPT) {
        let turn_index = if shape == HistoryShape::FixedTurns {
            first / CALLS_PER_ATTEMPT
        } else {
            0
        };
        if first == 0 || shape == HistoryShape::FixedTurns {
            let RuntimeStep::ProviderDispatch {
                attempt_id,
                request,
            } = runtime
                .start_turn_step(
                    CommandId::new(fixture_id("history-baseline-start", turn_index, shape))
                        .unwrap(),
                    TurnId::new(fixture_id("history-baseline-turn", turn_index, shape)).unwrap(),
                    "Read the fixture file repeatedly.".to_owned(),
                    Vec::new(),
                )
                .unwrap()
            else {
                panic!("the new Turn must dispatch");
            };
            assert_prepare_request(&request, shape);
            continuing_attempt = Some(attempt_id);
        }
        let attempt_id = continuing_attempt.take().unwrap();
        let end = (first + CALLS_PER_ATTEMPT).min(calls);
        let mut step = runtime
            .complete_provider_step(attempt_id.clone(), Ok(read_events(&attempt_id, first, end)))
            .unwrap();
        let next_attempt = loop {
            let (next, width, elapsed) = match step {
                RuntimeStep::EffectDispatch(dispatch) => {
                    single_dispatches += 1;
                    let completion = execute_read(&runtime, &dispatch);
                    let sample = settled >= calls - TAIL_SAMPLE_CALLS;
                    let started = sample.then(Instant::now);
                    let next = runtime
                        .complete_effect_step(
                            completion.0,
                            completion.1,
                            completion.2,
                            completion.3,
                            Ok(completion.4),
                        )
                        .unwrap();
                    (next, 1, started.map(elapsed_ms))
                }
                RuntimeStep::ParallelEffectDispatch(dispatches) => {
                    parallel_dispatches += 1;
                    let width = dispatches.len();
                    assert_eq!(width, 2, "record the production dispatch shape");
                    // The production dispatcher starts both effects, but this fixture
                    // executes the two real file reads serially, without worker threads.
                    let completions = dispatches
                        .iter()
                        .map(|dispatch| execute_read(&runtime, dispatch))
                        .collect::<Vec<_>>();
                    let sample = settled >= calls - TAIL_SAMPLE_CALLS;
                    let started = sample.then(Instant::now);
                    for (attempt, call, digest, effect, result) in completions {
                        runtime
                            .record_parallel_effect_result_step(
                                attempt,
                                call,
                                digest,
                                effect,
                                Ok(result),
                            )
                            .unwrap();
                    }
                    let next = runtime.advance_parallel_effect_batch_step().unwrap();
                    (next, width, started.map(elapsed_ms))
                }
                RuntimeStep::ProviderDispatch {
                    attempt_id: next_attempt,
                    request,
                } => {
                    assert_eq!(settled, end);
                    assert_prepare_request(&request, shape);
                    break next_attempt;
                }
                other => panic!("unexpected read dispatch step: {other:?}"),
            };
            if let Some(milliseconds) = elapsed {
                settlement_samples.push(json!({
                    "first_call_1based": settled + 1,
                    "last_call_1based": settled + width,
                    "calls": width,
                    "elapsed_ms": milliseconds,
                    "includes_next_dispatch": true,
                    "includes_next_dispatch_compile": matches!(&next, RuntimeStep::ProviderDispatch { .. }),
                }));
            }
            settled += width;
            if settled % 1_000 == 0 {
                eprintln!("history_baseline prepare: {settled}/{calls} calls settled");
            }
            if shape == HistoryShape::SingleTurn && !research_budget_installed {
                // The first successful directory discovery installs the ordinary
                // production compiler. Replace it only after that real step.
                runtime.driver = RuntimeDriver::with_context_compiler(research_compiler(&runtime));
                research_budget_installed = true;
            }
            if shape == HistoryShape::SingleTurn {
                assert_eq!(runtime.driver.context_budget_bytes(), RESEARCH_BUDGET_BYTES);
            }
            step = next;
        };
        if shape == HistoryShape::FixedTurns {
            complete_text_turn(&mut runtime, next_attempt, turn_index, shape);
        } else {
            continuing_attempt = Some(next_attempt);
        }
    }
    assert_eq!(settled, calls);
    assert_eq!(
        settlement_samples
            .iter()
            .map(|sample| sample["calls"].as_u64().unwrap() as usize)
            .sum::<usize>(),
        TAIL_SAMPLE_CALLS
    );
    if shape == HistoryShape::SingleTurn {
        complete_text_turn(&mut runtime, continuing_attempt.unwrap(), 0, shape);
    }
    let preparation_ms = elapsed_ms(started);
    let vm_hwm_kib = process_vm_hwm_kib();
    // Check the live runtime after its reads have been appended, outside the
    // preparation and settlement timings and before reopening can seed a cache.
    let live_directories = runtime.successful_workspace_read_directories();
    assert!(live_directories.contains(&WorkspaceRelativePathV1::new("nested").unwrap()));
    assert_eq!(
        live_directories,
        successful_workspace_read_directories(
            runtime.journal.ledger(),
            runtime.workspace.binding().workspace_id(),
        ),
        "live cached directories must match the full ledger rebuild"
    );
    let stats = workload(&runtime, work_dir, calls, shape);
    let mut samples_ms = settlement_samples
        .iter()
        .map(|sample| sample["elapsed_ms"].as_f64().unwrap())
        .collect::<Vec<_>>();
    samples_ms.sort_by(f64::total_cmp);
    let sample_count = samples_ms.len();
    let median_ms = (samples_ms[(sample_count - 1) / 2] + samples_ms[sample_count / 2]) / 2.0;
    json!({
        "status": "ok",
        "phase": "prepare",
        "workload": stats,
        "preparation_ms": preparation_ms,
        "preparation_timing_scope": "workspace and Session creation through committed final assistant response; excludes statistics and result serialization",
        "dispatch_shape": {
            "single_dispatches": single_dispatches,
            "parallel_dispatches": parallel_dispatches,
            "parallel_dispatch_width": 2,
            "file_read_execution": "serial, without worker threads",
            "research_budget_installed_after_first_directory_discovery": research_budget_installed,
            "fixture_budget_consumer_installed_before_first_turn": shape == HistoryShape::FixedTurns,
        },
        "settlement": {
            "samples": settlement_samples,
            "sampled_calls": TAIL_SAMPLE_CALLS,
            "sample_count": sample_count,
            "min_ms": samples_ms[0],
            "median_ms": median_ms,
            "max_ms": samples_ms[sample_count - 1],
            "scope": "record effect result(s) and advance production runtime; excludes file execution; may include next dispatch and context compile",
        },
        "process_vm_hwm_kib": vm_hwm_kib,
        "process_vm_hwm_scope": "process high-water through preparation, sampled before workload statistics and result output",
    })
}

fn fixture_id(base: &str, turn_index: usize, shape: HistoryShape) -> String {
    match shape {
        HistoryShape::FixedTurns => format!("{base}-fixed-{turn_index}"),
        HistoryShape::SingleTurn => {
            assert_eq!(turn_index, 0);
            base.to_owned()
        }
    }
}

fn assert_prepare_request(request: &ProviderRequest, shape: HistoryShape) {
    let context = match request {
        ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
            context
        }
        ProviderRequest::NativeContinuation { .. } => {
            panic!("this fixture expects a compiled context request")
        }
    };
    assert_eq!(context.budget_mode(), ContextBudgetMode::Normal);
    if shape == HistoryShape::FixedTurns {
        let assessment = context
            .budget_assessment()
            .expect("the fixture budget must survive production context refresh");
        assert_eq!(
            assessment.input_ceiling(),
            Some(RESEARCH_BUDGET_BYTES as u64)
        );
        assert_eq!(assessment.estimated_tokens(), context.total_bytes() as u64);
    } else {
        assert!(context.budget_assessment().is_none());
    }
}

fn complete_text_turn(
    runtime: &mut SessionRuntime,
    attempt_id: ModelAttemptId,
    turn_index: usize,
    shape: HistoryShape,
) {
    assert!(matches!(
        runtime
            .complete_provider_step(
                attempt_id.clone(),
                Ok(text_events(attempt_id, turn_index, shape)),
            )
            .unwrap(),
        RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Committed))
    ));
}

fn read_events(attempt_id: &ModelAttemptId, first: usize, end: usize) -> Vec<ProviderEvent> {
    let arguments = r#"{"schema_version":1,"path":"nested/input.txt"}"#;
    let mut events = Vec::new();
    let mut calls = Vec::new();
    for index in first..end {
        let call = ToolCallId::new(format!("history-baseline-call-{index}")).unwrap();
        events.extend([
            ProviderEvent::ToolCallStarted {
                attempt_id: attempt_id.clone(),
                tool_call_id: call.clone(),
                name: WORKSPACE_READ_OPERATION.to_owned(),
            },
            ProviderEvent::ToolArgumentsDelta {
                attempt_id: attempt_id.clone(),
                tool_call_id: call.clone(),
                fragment: arguments.to_owned(),
            },
            ProviderEvent::ToolCallFinalized {
                attempt_id: attempt_id.clone(),
                tool_call_id: call.clone(),
                arguments: arguments.to_owned(),
            },
        ]);
        calls.push(call);
    }
    events.extend([
        ProviderEvent::AssistantProposalAccepted {
            attempt_id: attempt_id.clone(),
            assistant_item_ids: Vec::new(),
            tool_call_ids: calls,
        },
        ProviderEvent::TransportEnded {
            attempt_id: attempt_id.clone(),
        },
        ProviderEvent::Terminal {
            attempt_id: attempt_id.clone(),
            terminal: ProviderTerminal::completed(),
        },
    ]);
    events
}

fn text_events(
    attempt_id: ModelAttemptId,
    turn_index: usize,
    shape: HistoryShape,
) -> Vec<ProviderEvent> {
    let item =
        AssistantItemId::new(fixture_id("history-baseline-finish", turn_index, shape)).unwrap();
    vec![
        ProviderEvent::AssistantItemStarted {
            attempt_id: attempt_id.clone(),
            assistant_item_id: item.clone(),
        },
        ProviderEvent::AssistantTextDelta {
            attempt_id: attempt_id.clone(),
            assistant_item_id: item.clone(),
            fragment: "Reads completed.".to_owned(),
        },
        ProviderEvent::AssistantItemFinalized {
            attempt_id: attempt_id.clone(),
            assistant_item_id: item.clone(),
        },
        ProviderEvent::AssistantProposalAccepted {
            attempt_id: attempt_id.clone(),
            assistant_item_ids: vec![item],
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

fn execute_read(
    runtime: &SessionRuntime,
    dispatch: &EffectDispatch,
) -> (
    ModelAttemptId,
    ToolCallId,
    IntentDigest,
    EffectId,
    ToolHandlerReturn,
) {
    let request = dispatch.request();
    let workspace = runtime.workspace_handle();
    let read = BuiltinToolExecutor::new(workspace.as_ref())
        .execute_intent(request.intent())
        .unwrap();
    assert_eq!(read.outcome(), EffectOutcome::Applied);
    assert!(read.result().content().as_str().contains(INPUT_TEXT.trim()));
    let effect = request.effect().effect_id().clone();
    (
        request.attempt_id().clone(),
        request.intent().tool_call_id().clone(),
        request.intent().digest().clone(),
        effect.clone(),
        ToolHandlerReturn::new(effect, read.outcome(), read.result().clone()),
    )
}

// Reuse the production rule loader and the production-generated agent text.
// The fixture has no attachments, personal rules, skills, or service notices.
fn research_compiler(runtime: &SessionRuntime) -> ContextCompiler {
    let (_, default) = runtime
        .prepare_workspace_context(runtime.current_descriptor(), None)
        .unwrap();
    let epoch = runtime.projection().context_epoch();
    let instructions_only = default.compile(epoch, &[]).unwrap();
    let agent = instructions_only
        .fragments()
        .iter()
        .find_map(|fragment| match (fragment.kind(), fragment.content()) {
            (ContextFragmentKind::AgentInstruction, ContextFragmentContent::Text(text)) => {
                Some(text.clone())
            }
            _ => None,
        })
        .unwrap();
    let nested = WorkspaceRelativePathV1::new("nested").unwrap();
    let instructions = load_project_instructions(
        runtime.workspace.as_ref(),
        WorkspaceTrust::Trusted,
        Some(&nested),
        ClaudeCompatibility::Disabled,
        &BTreeSet::new(),
    )
    .unwrap()
    .into_iter()
    .map(|instruction| instruction.to_context_instruction(1_000).unwrap())
    .collect();
    let compiler = ContextCompiler::new(
        instructions,
        ContextBudget::new(RESEARCH_BUDGET_BYTES).unwrap(),
    )
    .with_agent_instruction(agent)
    .unwrap();
    assert_eq!(
        instructions_only.fragments(),
        compiler.compile(epoch, &[]).unwrap().fragments(),
        "the research budget must preserve the production fixture instructions"
    );
    compiler
}

fn measure(work_dir: &Path, calls: usize, shape: HistoryShape) -> Value {
    let descriptor = descriptor();
    let started = Instant::now();
    let first = open_runtime(work_dir, &descriptor);
    let first_open_ms = elapsed_ms(started);
    drop(first);

    let mut warm_open_ms = Vec::new();
    let mut runtime = None;
    for _ in 0..3 {
        let started = Instant::now();
        let opened = open_runtime(work_dir, &descriptor);
        warm_open_ms.push(elapsed_ms(started));
        drop(runtime.replace(opened));
        // The owner lock must be released before the next open.
        if warm_open_ms.len() < 3 {
            drop(runtime.take());
        }
    }
    let runtime = runtime.unwrap();
    let ledger = runtime.journal.ledger();
    let workspace_id = runtime.workspace.binding().workspace_id();
    let expected = WorkspaceRelativePathV1::new("nested").unwrap();
    let cached_directories = runtime.successful_workspace_read_directories();
    assert!(cached_directories.contains(&expected));
    let cached_directory_paths = cached_directories
        .iter()
        .map(|path| path.as_str().to_owned())
        .collect::<Vec<_>>();
    let mut directory_samples_ms = Vec::new();
    let mut directories = Vec::new();
    for _ in 0..5 {
        let started = Instant::now();
        let found = successful_workspace_read_directories(black_box(ledger), workspace_id);
        directory_samples_ms.push(elapsed_ms(started));
        assert_eq!(
            found, cached_directories,
            "cached and rebuilt directories differ"
        );
        directories = found.iter().map(|path| path.as_str().to_owned()).collect();
        black_box(found);
    }
    let mut cached_lookup_batch_samples_ms = Vec::new();
    for _ in 0..5 {
        let started = Instant::now();
        for _ in 0..CACHED_DIRECTORY_LOOKUPS_PER_SAMPLE {
            black_box(black_box(&runtime).successful_workspace_read_directories());
        }
        cached_lookup_batch_samples_ms.push(elapsed_ms(started));
    }
    let cached_lookup_per_lookup_samples_ms = cached_lookup_batch_samples_ms
        .iter()
        .map(|milliseconds| milliseconds / CACHED_DIRECTORY_LOOKUPS_PER_SAMPLE as f64)
        .collect::<Vec<_>>();

    let (_, default_compiler) = runtime
        .prepare_workspace_context(runtime.current_descriptor(), None)
        .unwrap();
    let epoch = runtime.projection().context_epoch();
    let started = Instant::now();
    let default_result = default_compiler.compile(epoch, black_box(ledger));
    let default_elapsed_ms = elapsed_ms(started);
    let default_compile = match &default_result {
        Ok(compiled) => {
            assert_nested_rule(compiled);
            json!({
                "status": "ok",
                "elapsed_ms": default_elapsed_ms,
                "fragments": compiled.fragments().len(),
                "total_bytes": compiled.total_bytes(),
            })
        }
        Err(ContextError::BudgetExceeded {
            required,
            available,
        }) => json!({
            "status": "budget_exceeded",
            "elapsed_ms": default_elapsed_ms,
            "required_bytes": required,
            "available_bytes": available,
        }),
        Err(error) => json!({
            "status": "error",
            "elapsed_ms": default_elapsed_ms,
            "error": error.to_string(),
        }),
    };

    let research = research_compiler(&runtime);
    let mut compile_samples_ms = Vec::new();
    let mut fragment_count = 0;
    let mut total_bytes = 0;
    let mut image_bytes = 0;
    for _ in 0..5 {
        let started = Instant::now();
        let compiled = black_box(&research)
            .compile(epoch, black_box(ledger))
            .unwrap();
        compile_samples_ms.push(elapsed_ms(started));
        assert_nested_rule(&compiled);
        if let Ok(default) = &default_result {
            assert_eq!(compiled.fragments(), default.fragments());
            assert_eq!(compiled.total_bytes(), default.total_bytes());
        }
        fragment_count = compiled.fragments().len();
        total_bytes = compiled.total_bytes();
        image_bytes = compiled.image_bytes();
        black_box(compiled);
    }
    let vm_hwm_kib = process_vm_hwm_kib();
    let stats = workload(&runtime, work_dir, calls, shape);
    json!({
        "status": "ok",
        "phase": "measure",
        "workload": stats,
        "open": {
            "first_open_ms": first_open_ms,
            "warm_reopen_samples_ms": warm_open_ms,
            "cache": "OS caches retained; first open is in a new process, not a disk-cold measurement",
        },
        "rules": {
            "samples_ms": &directory_samples_ms,
            "directories": &directories,
            "ledger_entries_per_scan": ledger.len(),
            "full_rebuild_scan": {
                "samples_ms": &directory_samples_ms,
                "directories": &directories,
                "ledger_entries_per_scan": ledger.len(),
                "timing_scope": "standalone full ledger fold; excludes result destruction",
            },
            "warm_cached_runtime_lookup": {
                "batch_samples_ms": cached_lookup_batch_samples_ms,
                "repetitions_per_batch": CACHED_DIRECTORY_LOOKUPS_PER_SAMPLE,
                "per_lookup_samples_ms": cached_lookup_per_lookup_samples_ms,
                "directories": &cached_directory_paths,
                "timing_scope": "batch includes loop and black_box overhead plus SessionRuntime cached lookups, including cloning and dropping each returned set; per-lookup samples are batch samples divided by repetitions",
            },
        },
        "default_compile": {
            "budget_bytes": default_compiler.budget_bytes(),
            "ledger_entries": ledger.len(),
            "result": default_compile,
        },
        "research_compile": {
            "budget_bytes": research.budget_bytes(),
            "budget_source": "test fixture; production agent and project instructions",
            "samples_ms": compile_samples_ms,
            "ledger_entries_per_compile": ledger.len(),
            "context_epoch": epoch.0,
            "fragments": fragment_count,
            "total_bytes": total_bytes,
            "image_bytes": image_bytes,
            "timing_scope": "ContextCompiler::compile only; no ledger clone or JSON encoding",
        },
        "compaction": {"status": "not_measured", "reason": "uncompressed baseline slice"},
        "process_vm_hwm_kib": vm_hwm_kib,
        "process_vm_hwm_scope": "process high-water through opens, rule scans, cached lookups and context compilation, sampled before workload statistics and result output",
    })
}

fn assert_nested_rule(compiled: &codepursuit_core::CompiledContext) {
    assert!(compiled.fragments().iter().any(|fragment| {
        fragment.kind() == ContextFragmentKind::ProjectInstruction
            && matches!(fragment.content(), ContextFragmentContent::Text(text) if text.contains(NESTED_RULE))
    }));
}

fn workload(runtime: &SessionRuntime, work_dir: &Path, calls: usize, shape: HistoryShape) -> Value {
    let ledger = runtime.journal.ledger();
    let workspace_id = runtime.workspace.binding().workspace_id();
    let applied = ledger
        .iter()
        .filter(|entry| {
            matches!(
                entry,
                SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                    outcome: CanonicalToolOutcome::Effect(effect), ..
                } if effect.outcome == EffectOutcome::Applied
            )
        })
        .count();
    let read_intents = ledger
        .iter()
        .filter(|entry| match entry {
            SemanticLedgerEntry::CanonicalToolIntentRecorded { intent, .. } => {
                workspace_read_path(intent, workspace_id).is_some_and(|path| path.as_str() == INPUT)
            }
            _ => false,
        })
        .count();
    assert_eq!(applied, calls);
    assert_eq!(read_intents, calls);
    let summary_count = ledger
        .iter()
        .filter(|entry| matches!(entry, SemanticLedgerEntry::ContextSummaryCommitted { .. }))
        .count();
    assert_eq!(summary_count, 0, "this workload must remain uncompressed");

    let mut turn_ids = Vec::<TurnId>::new();
    let mut turn_indices = HashMap::<TurnId, usize>::new();
    let mut calls_per_turn = Vec::<usize>::new();
    let mut attempts = Vec::<(TurnId, ModelAttemptId)>::new();
    let mut attempt_indices = HashMap::<(TurnId, ModelAttemptId), usize>::new();
    let mut attempt_sizes = Vec::<usize>::new();
    for entry in ledger {
        match entry {
            SemanticLedgerEntry::UserInputAccepted { turn_id, .. } => {
                assert!(
                    turn_indices
                        .insert(turn_id.clone(), turn_ids.len())
                        .is_none()
                );
                turn_ids.push(turn_id.clone());
                calls_per_turn.push(0);
            }
            SemanticLedgerEntry::CanonicalToolIntentRecorded {
                turn_id,
                attempt_id,
                ..
            } => {
                let turn_index = *turn_indices.get(turn_id).unwrap();
                let key = (turn_id.clone(), attempt_id.clone());
                let attempt_index = *attempt_indices.entry(key.clone()).or_insert_with(|| {
                    attempts.push(key);
                    attempt_sizes.push(0);
                    attempt_sizes.len() - 1
                });
                calls_per_turn[turn_index] += 1;
                attempt_sizes[attempt_index] += 1;
            }
            SemanticLedgerEntry::FinalAssistantItemCommitted {
                turn_id,
                attempt_id,
                ..
            } => {
                assert!(turn_indices.contains_key(turn_id));
                let key = (turn_id.clone(), attempt_id.clone());
                attempt_indices.entry(key.clone()).or_insert_with(|| {
                    attempts.push(key);
                    attempt_sizes.push(0);
                    attempt_sizes.len() - 1
                });
            }
            _ => {}
        }
    }
    let turn_count = turn_ids.len();
    let expected_turns = match shape {
        HistoryShape::FixedTurns => calls.div_ceil(CALLS_PER_ATTEMPT),
        HistoryShape::SingleTurn => 1,
    };
    assert_eq!(turn_count, expected_turns);
    for (index, turn_id) in turn_ids.iter().enumerate() {
        assert_eq!(
            turn_id.as_str(),
            fixture_id("history-baseline-turn", index, shape),
            "measure must use the history shape selected during preparation"
        );
    }
    let mut attempts_per_turn = vec![0; turn_count];
    for (turn_id, _) in &attempts {
        attempts_per_turn[*turn_indices.get(turn_id).unwrap()] += 1;
    }
    match shape {
        HistoryShape::FixedTurns => {
            assert!(
                calls_per_turn
                    .iter()
                    .all(|count| *count == CALLS_PER_ATTEMPT)
            );
            assert!(attempts_per_turn.iter().all(|count| *count == 2));
        }
        HistoryShape::SingleTurn => {
            assert_eq!(calls_per_turn, vec![calls]);
            assert_eq!(
                attempts_per_turn,
                vec![calls.div_ceil(CALLS_PER_ATTEMPT) + 1]
            );
        }
    }
    let mut committed_turns = HashMap::<TurnId, usize>::new();
    for record in runtime
        .journal
        .records()
        .iter()
        .flat_map(|transaction| transaction.events())
    {
        if matches!(
            record.event(),
            codepursuit_core::ReducerEvent::TurnCommitted
        ) {
            *committed_turns.entry(record.turn_id().clone()).or_default() += 1;
        }
    }
    assert_eq!(committed_turns.len(), turn_count);
    assert!(
        turn_ids
            .iter()
            .all(|turn_id| committed_turns.get(turn_id) == Some(&1))
    );
    let turn = runtime.projection().current_turn().unwrap();
    assert_eq!(turn.terminal(), Some(TurnTerminalState::Committed));
    assert_eq!(attempt_sizes.iter().sum::<usize>(), calls);

    let database = work_dir.join("runtime.db");
    let connection =
        Connection::open_with_flags(&database, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let (sqlite_ledger_count, sqlite_payload_bytes): (i64, i64) = connection
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(length(CAST(payload_json AS BLOB))), 0) FROM semantic_ledger WHERE session_id = ?1",
            [SESSION],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(sqlite_ledger_count as usize, ledger.len());
    let (execution_events, durable_events): (i64, i64) = connection
        .query_row(
            "SELECT COUNT(*), COUNT(public_event_json) FROM execution_events WHERE session_id = ?1",
            [SESSION],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    json!({
        "session_id": SESSION,
        "workspace_id": WORKSPACE,
        "calls_requested": calls,
        "canonical_applied_count": applied,
        "workspace_read_intent_count": read_intents,
        "input_path": INPUT,
        "input_bytes": INPUT_TEXT.len(),
        "instruction_policy": "agents",
        "history_shape": shape.as_str(),
        "turn_count": turn_count,
        "attempt_count": attempt_sizes.len(),
        "calls_per_turn": calls_per_turn,
        "attempts_per_turn": attempts_per_turn,
        "calls_per_attempt": attempt_sizes,
        "execution_event_count": execution_events,
        "durable_public_event_count": durable_events,
        "semantic_ledger_entries": ledger.len(),
        "context_summary_committed_count": summary_count,
        "sqlite_ledger_payload_json_bytes": sqlite_payload_bytes,
        "db_bytes": path_bytes(&database),
        "wal_bytes": path_bytes(&work_dir.join("runtime.db-wal")),
        "shm_bytes": path_bytes(&work_dir.join("runtime.db-shm")),
        "cas_bytes": path_bytes(&runtime.cas_root),
        "file_size_observation": "while Session and SQLite connections are open",
        "runtime_default_context_budget_bytes": ContextBudget::default().max_bytes(),
        "research_context_budget_bytes": RESEARCH_BUDGET_BYTES,
        "prepare_budget": match shape {
            HistoryShape::FixedTurns => json!({
                "mechanism": "fixture_context_budget_consumer",
                "synthetic_estimate_unit": "one compiled context byte equals one fixture token; this is not a provider token estimate",
                "input_ceiling_fixture_tokens": RESEARCH_BUDGET_BYTES,
                "normal_threshold_fixture_tokens": RESEARCH_BUDGET_BYTES - RESEARCH_BUDGET_BYTES / 10,
                "attached_through": "SessionRuntime::attach_context_budget_consumer and production context refresh",
            }),
            HistoryShape::SingleTurn => json!({
                "mechanism": "test_context_compiler",
                "max_bytes": RESEARCH_BUDGET_BYTES,
                "installed_after_first_directory_discovery": true,
            }),
        },
        "history": "uncompressed",
    })
}

fn path_bytes(path: &Path) -> u64 {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return 0,
        Err(error) => panic!("cannot inspect {}: {error}", path.display()),
    };
    if metadata.is_dir() {
        std::fs::read_dir(path)
            .unwrap()
            .map(|entry| path_bytes(&entry.unwrap().path()))
            .sum()
    } else if metadata.is_file() {
        metadata.len()
    } else {
        0
    }
}

fn elapsed_ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1_000.0
}

fn process_vm_hwm_kib() -> Option<u64> {
    std::fs::read_to_string("/proc/self/status")
        .ok()?
        .lines()
        .find_map(|line| {
            line.strip_prefix("VmHWM:")?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        })
}

const ANCESTRY_PREFIX_CALLS: usize = 2;
const ANCESTRY_SUFFIX_CALLS: usize = 1_000;
const ANCESTRY_WARM_OPENS: usize = 5;

#[test]
#[ignore = "manual local ancestry control; requires CODEPURSUIT_PERF_RESULT"]
fn ancestry_control() {
    let result_path = PathBuf::from(std::env::var_os("CODEPURSUIT_PERF_RESULT").unwrap());
    assert!(result_path.is_absolute());
    let work_dir = tempfile::tempdir().unwrap();
    let result = measure_ancestry(work_dir.path());
    work_dir.close().unwrap();
    std::fs::write(result_path, serde_json::to_vec_pretty(&result).unwrap()).unwrap();
}

fn measure_ancestry(work_dir: &Path) -> Value {
    let started = Instant::now();
    let workspace_root = prepare_workspace(work_dir);
    let descriptor = descriptor();
    let parent_id = SessionId::new(SESSION).unwrap();
    let mut runtime = SessionRuntime::create(
        work_dir.join("runtime.db"),
        &workspace_root,
        parent_id.clone(),
        WorkspaceId::new(WORKSPACE).unwrap(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Agents,
    )
    .unwrap();
    runtime
        .attach_context_budget_consumer(Some(Arc::new(FixtureBudgetConsumer)))
        .unwrap();
    ancestry_read_turn(&mut runtime, 0, 0, ANCESTRY_PREFIX_CALLS);
    let prefix = runtime.journal.ledger().to_vec();

    // Make two siblings: the shallow measurement target must stay unchanged
    // while the other sibling acquires the intermediate sentinel Turns.
    ancestry_text_turn(&mut runtime, 1);
    ancestry_fork_before(&mut runtime, 1, &prefix);
    let shallow_id = runtime.projection().session_id().clone();
    runtime = runtime.prepare_session(parent_id.clone()).unwrap();
    ancestry_fork_before(&mut runtime, 1, &prefix);
    let mut deep_ancestors = vec![parent_id.clone()];
    for depth in 2..=8 {
        deep_ancestors.push(runtime.projection().session_id().clone());
        ancestry_text_turn(&mut runtime, depth);
        ancestry_fork_before(&mut runtime, depth, &prefix);
    }
    let deep_id = runtime.projection().session_id().clone();
    drop(runtime);
    let initial_preparation_ms = elapsed_ms(started);

    let identities = ancestry_prefix_identities(&prefix);
    let mut physical_sessions = vec![parent_id.clone(), shallow_id.clone()];
    physical_sessions.extend(deep_ancestors.iter().skip(1).cloned());
    physical_sessions.push(deep_id.clone());
    let mut expected_context = None;
    let before_shallow = ancestry_cell(
        work_dir,
        &descriptor,
        &shallow_id,
        (1, "before"),
        &prefix,
        &mut expected_context,
    );
    let before_deep = ancestry_cell(
        work_dir,
        &descriptor,
        &deep_id,
        (8, "before"),
        &prefix,
        &mut expected_context,
    );
    let before_storage = ancestry_storage_stats(work_dir, &physical_sessions);

    let started = Instant::now();
    let mut runtime = open_runtime_for_session(work_dir, &descriptor, parent_id.clone());
    runtime
        .attach_context_budget_consumer(Some(Arc::new(FixtureBudgetConsumer)))
        .unwrap();
    let before_suffix_entries = runtime.journal.ledger().len();
    for turn in 0..ANCESTRY_SUFFIX_CALLS / CALLS_PER_ATTEMPT {
        let first = ANCESTRY_PREFIX_CALLS + turn * CALLS_PER_ATTEMPT;
        ancestry_read_turn(&mut runtime, 100 + turn, first, first + CALLS_PER_ATTEMPT);
    }
    let suffix_preparation_ms = elapsed_ms(started);
    let suffix = &runtime.journal.ledger()[before_suffix_entries..];
    assert_eq!(
        suffix
            .iter()
            .filter(|entry| matches!(entry, SemanticLedgerEntry::CanonicalToolIntentRecorded { intent, .. }
                if workspace_read_path(intent, runtime.workspace.binding().workspace_id())
                    .is_some_and(|path| path.as_str() == INPUT)))
            .count(),
        ANCESTRY_SUFFIX_CALLS
    );
    assert_eq!(
        suffix
            .iter()
            .filter(
                |entry| matches!(entry, SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                outcome: CanonicalToolOutcome::Effect(effect), ..
            } if effect.outcome == EffectOutcome::Applied)
            )
            .count(),
        ANCESTRY_SUFFIX_CALLS
    );
    drop(runtime);

    let after_shallow = ancestry_cell(
        work_dir,
        &descriptor,
        &shallow_id,
        (1, "after"),
        &prefix,
        &mut expected_context,
    );
    let after_deep = ancestry_cell(
        work_dir,
        &descriptor,
        &deep_id,
        (8, "after"),
        &prefix,
        &mut expected_context,
    );
    let after_storage = ancestry_storage_stats(work_dir, &physical_sessions);

    json!({
        "status": "ok",
        "fixture": "ancestry_control",
        "fixture_version": 1,
        "package_version": env!("CARGO_PKG_VERSION"),
        "debug_assertions": cfg!(debug_assertions),
        "build_label": std::env::var("CODEPURSUIT_PERF_BUILD_LABEL").ok(),
        "provider": {"kind": "fixture", "model": "fixture-model", "terminal": "completed"},
        "workspace_id": WORKSPACE,
        "workspace_input": INPUT,
        "workspace_input_bytes": INPUT_TEXT.len(),
        "instruction_policy": "agents",
        "root_session_id": parent_id.as_str(),
        "prefix_calls": ANCESTRY_PREFIX_CALLS,
        "parent_suffix_calls": ANCESTRY_SUFFIX_CALLS,
        "calls_per_suffix_turn": CALLS_PER_ATTEMPT,
        "file_read_execution": "serial, including production parallel dispatch pairs",
        "effective_ledger_entries": prefix.len(),
        "prefix_read_identities": identities,
        "deep_ancestor_session_ids": deep_ancestors.iter().map(SessionId::as_str).collect::<Vec<_>>(),
        "preparation_ms": {"initial": initial_preparation_ms, "parent_suffix": suffix_preparation_ms},
        "preparation_scope": "initial includes workspace, prefix, sentinel Turns and forks; parent_suffix includes root reopen and 1000 completed reads; excludes statistics and result serialization",
        "storage_before": before_storage,
        "storage_after": after_storage,
        "storage_scope": "physical SQLite rows and JSON payload bytes by session, not decoded-row instrumentation",
        "timing_scope": "each open only; runtime open includes journal open; semantic checks and object destruction are outside the timer; journal opens precede runtime opens in each cell",
        "cache": "same process and current OS cache, including fixture preparation and earlier opens; first is not disk-cold",
        "cells": [before_shallow, before_deep, after_shallow, after_deep],
    })
}

fn ancestry_start_turn(
    runtime: &mut SessionRuntime,
    turn_index: usize,
    input: String,
) -> ModelAttemptId {
    let shape = HistoryShape::FixedTurns;
    let RuntimeStep::ProviderDispatch {
        attempt_id,
        request,
    } = runtime
        .start_turn_step(
            CommandId::new(fixture_id("history-baseline-start", turn_index, shape)).unwrap(),
            TurnId::new(fixture_id("history-baseline-turn", turn_index, shape)).unwrap(),
            input,
            Vec::new(),
        )
        .unwrap()
    else {
        panic!("the ancestry fixture Turn must dispatch");
    };
    assert_prepare_request(&request, shape);
    attempt_id
}

fn ancestry_text_turn(runtime: &mut SessionRuntime, turn_index: usize) {
    let attempt_id = ancestry_start_turn(
        runtime,
        turn_index,
        format!("ancestry-sentinel-{turn_index}"),
    );
    complete_text_turn(runtime, attempt_id, turn_index, HistoryShape::FixedTurns);
}

fn ancestry_read_turn(runtime: &mut SessionRuntime, turn_index: usize, first: usize, end: usize) {
    let attempt_id = ancestry_start_turn(
        runtime,
        turn_index,
        "Read the fixture file repeatedly.".to_owned(),
    );
    let mut step = runtime
        .complete_provider_step(attempt_id.clone(), Ok(read_events(&attempt_id, first, end)))
        .unwrap();
    let mut settled = 0;
    loop {
        step = match step {
            RuntimeStep::EffectDispatch(dispatch) => {
                let (attempt, call, digest, effect, result) = execute_read(runtime, &dispatch);
                settled += 1;
                runtime
                    .complete_effect_step(attempt, call, digest, effect, Ok(result))
                    .unwrap()
            }
            RuntimeStep::ParallelEffectDispatch(dispatches) => {
                assert_eq!(dispatches.len(), 2);
                let completions = dispatches
                    .iter()
                    .map(|dispatch| execute_read(runtime, dispatch))
                    .collect::<Vec<_>>();
                settled += completions.len();
                for (attempt, call, digest, effect, result) in completions {
                    runtime
                        .record_parallel_effect_result_step(
                            attempt,
                            call,
                            digest,
                            effect,
                            Ok(result),
                        )
                        .unwrap();
                }
                runtime.advance_parallel_effect_batch_step().unwrap()
            }
            RuntimeStep::ProviderDispatch {
                attempt_id,
                request,
            } => {
                assert_eq!(settled, end - first);
                assert_prepare_request(&request, HistoryShape::FixedTurns);
                complete_text_turn(runtime, attempt_id, turn_index, HistoryShape::FixedTurns);
                break;
            }
            other => panic!("unexpected ancestry read dispatch step: {other:?}"),
        };
    }
}

fn ancestry_fork_before(
    runtime: &mut SessionRuntime,
    turn_index: usize,
    prefix: &[SemanticLedgerEntry],
) {
    let turn_id = TurnId::new(fixture_id(
        "history-baseline-turn",
        turn_index,
        HistoryShape::FixedTurns,
    ))
    .unwrap();
    let request = runtime
        .fork_requests()
        .into_iter()
        .find(|request| request.turn_id == turn_id)
        .unwrap();
    assert_eq!(request.ledger_index, prefix.len());
    let parent_id = runtime.projection().session_id().clone();
    runtime.fork_before_request(&request).unwrap();
    assert_eq!(
        runtime.journal.lineage().unwrap().parent_session_id(),
        &parent_id
    );
    assert_eq!(runtime.journal.ledger(), prefix);
}

fn ancestry_prefix_identities(prefix: &[SemanticLedgerEntry]) -> Vec<Value> {
    let mut identities = Vec::new();
    let workspace_id = WorkspaceId::new(WORKSPACE).unwrap();
    for entry in prefix {
        if let SemanticLedgerEntry::CanonicalToolIntentRecorded {
            turn_id,
            attempt_id,
            tool_call_id,
            intent,
            ..
        } = entry
        {
            assert_eq!(
                workspace_read_path(intent, &workspace_id).unwrap().as_str(),
                INPUT
            );
            assert_eq!(
                tool_call_id.as_str(),
                format!("history-baseline-call-{}", identities.len())
            );
            assert_eq!(intent.tool_call_id(), tool_call_id);
            assert_eq!(prefix.iter().filter(|entry| matches!(entry,
                SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                    turn_id: outcome_turn, attempt_id: outcome_attempt, tool_call_id: outcome_call,
                    intent_digest, outcome: CanonicalToolOutcome::Effect(effect),
                } if outcome_turn == turn_id && outcome_attempt == attempt_id && outcome_call == tool_call_id
                    && intent_digest == intent.digest() && effect.outcome == EffectOutcome::Applied
            )).count(), 1);
            identities.push(json!({"turn_id": turn_id.as_str(), "attempt_id": attempt_id.as_str(), "tool_call_id": tool_call_id.as_str()}));
        }
    }
    assert_eq!(identities.len(), ANCESTRY_PREFIX_CALLS);
    assert_eq!(identities[0]["attempt_id"], identities[1]["attempt_id"]);
    assert!(prefix.iter().any(|entry| matches!(entry, SemanticLedgerEntry::FinalAssistantItemCommitted { text, .. } if text == "Reads completed.")));
    identities
}

fn ancestry_cell(
    work_dir: &Path,
    descriptor: &SessionDescriptor,
    session_id: &SessionId,
    cell: (usize, &str),
    prefix: &[SemanticLedgerEntry],
    expected_context: &mut Option<codepursuit_core::CompiledContext>,
) -> Value {
    let (depth, phase) = cell;
    let mut journal_samples = Vec::new();
    for sample in 0..=ANCESTRY_WARM_OPENS {
        let started = Instant::now();
        let journal =
            SqliteRuntimeJournal::open(work_dir.join("runtime.db"), session_id.clone()).unwrap();
        journal_samples.push(elapsed_ms(started));
        if sample == ANCESTRY_WARM_OPENS {
            assert_eq!(journal.ledger(), prefix);
        }
    }
    let mut runtime_samples = Vec::new();
    let mut context_bytes = 0;
    let mut context_fragments = 0;
    for sample in 0..=ANCESTRY_WARM_OPENS {
        let started = Instant::now();
        let runtime = open_runtime_for_session(work_dir, descriptor, session_id.clone());
        runtime_samples.push(elapsed_ms(started));
        if sample != ANCESTRY_WARM_OPENS {
            continue;
        }
        assert_eq!(runtime.journal.ledger(), prefix);
        let directories = runtime.successful_workspace_read_directories();
        assert_eq!(
            directories,
            BTreeSet::from([WorkspaceRelativePathV1::new("nested").unwrap()])
        );
        assert_eq!(
            directories,
            successful_workspace_read_directories(
                runtime.journal.ledger(),
                runtime.workspace.binding().workspace_id()
            )
        );
        let (_, compiler) = runtime
            .prepare_workspace_context(runtime.current_descriptor(), None)
            .unwrap();
        let epoch = runtime.projection().context_epoch();
        assert_eq!(epoch.0, depth as u64);
        let compiled = compiler.compile(epoch, runtime.journal.ledger()).unwrap();
        assert_nested_rule(&compiled);
        if let Some(expected) = expected_context.as_ref() {
            assert_eq!(compiled.fragments(), expected.fragments());
            assert_eq!(compiled.total_bytes(), expected.total_bytes());
            assert_eq!(compiled.image_bytes(), expected.image_bytes());
        } else {
            *expected_context = Some(compiled.clone());
        }
        context_bytes = compiled.total_bytes();
        context_fragments = compiled.fragments().len();
    }
    json!({
        "phase": phase, "depth": depth, "session_id": session_id.as_str(),
        "context_epoch": depth, "context_bytes": context_bytes, "context_fragments": context_fragments,
        "cached_and_rebuilt_directories": ["nested"],
        "journal_open": ancestry_open_samples(journal_samples),
        "runtime_open": ancestry_open_samples(runtime_samples),
    })
}

fn ancestry_open_samples(samples: Vec<f64>) -> Value {
    let mut warm = samples[1..].to_vec();
    warm.sort_by(f64::total_cmp);
    json!({"first_ms": samples[0], "warm_samples_ms": &samples[1..], "warm_median_ms": warm[warm.len() / 2]})
}

fn ancestry_storage_stats(work_dir: &Path, sessions: &[SessionId]) -> Vec<Value> {
    let connection = Connection::open_with_flags(
        work_dir.join("runtime.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    sessions.iter().map(|session_id| {
        let (ledger_rows, ledger_bytes): (i64, i64) = connection.query_row(
            "SELECT COUNT(*), COALESCE(SUM(length(CAST(payload_json AS BLOB))), 0) FROM semantic_ledger WHERE session_id = ?1",
            [session_id.as_str()], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        let (event_rows, event_bytes): (i64, i64) = connection.query_row(
            "SELECT COUNT(*), COALESCE(SUM(length(CAST(payload_json AS BLOB))), 0) FROM execution_events WHERE session_id = ?1",
            [session_id.as_str()], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        json!({"session_id": session_id.as_str(), "ledger_rows": ledger_rows, "ledger_payload_bytes": ledger_bytes,
               "event_rows": event_rows, "event_payload_bytes": event_bytes})
    }).collect()
}
