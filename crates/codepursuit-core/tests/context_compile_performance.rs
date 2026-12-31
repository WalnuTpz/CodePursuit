//! Manual, in-memory measurement of the public context compiler.
//!
//! Set CODEPURSUIT_CONTEXT_COMPILE_CALLS to 100, 1000, or 10000 and
//! CODEPURSUIT_CONTEXT_COMPILE_SCENARIO to plain, feedback, or summary.
//! Defaults are 1000 and plain. Each invocation emits one JSON metrics line.

use codepursuit_core::{
    BUILTIN_TOOL_PRINCIPAL_ID_V1, CompiledContext, ContextBudget, ContextCompiler, ContextError,
    ContextFragmentContent, ContextFragmentKind, ContextFragmentSource, ContextSummary,
    EffectRecovery, PlannedEffect, SemanticLedgerEntry, ToolIntent, ToolPrincipal,
    ToolPrincipalKind, ToolProposal, TurnInputSource,
};
use codepursuit_protocol::{
    ApprovalDecision, ApprovalId, CanonicalToolOutcome, ContextEpoch, EffectId, EffectOutcome,
    EffectToolOutcome, LocalShellOutcomeCommittedPayload, LocalShellScope,
    LocalShellStartedPayload, ModelAttemptId, NotExecutedToolOutcome, ToolCallId,
    ToolNotExecutedReason, ToolResult, ToolResultInjectionBoundary, ToolResultSensitivity, TurnId,
    WorkspaceId,
};
use sha2::{Digest, Sha256};
use std::hint::black_box;
use std::time::Instant;

const CALLS_PER_TURN: usize = 100;
const CALLS_PER_ATTEMPT: usize = 50;
const LARGE_BUDGET: usize = 64 * 1024 * 1024;
const SUMMARY_TEXT: &str =
    "The earlier file inspection is summarized; continue the user's request.";
const SHELL_COMMAND: &str = "printf 'inspection status'";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Plain,
    Feedback,
    Summary,
}

impl Scenario {
    fn name(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Feedback => "feedback",
            Self::Summary => "summary",
        }
    }
}

#[derive(Clone)]
struct ExpectedFragment {
    source: u64,
    kind: ContextFragmentKind,
    bytes: usize,
    text: Option<String>,
}

impl ExpectedFragment {
    fn new(source: usize, kind: ContextFragmentKind, bytes: usize) -> Self {
        Self {
            source: source as u64,
            kind,
            bytes,
            text: None,
        }
    }

    fn text(source: usize, kind: ContextFragmentKind, text: String) -> Self {
        Self {
            source: source as u64,
            kind,
            bytes: text.len(),
            text: Some(text),
        }
    }
}

struct Fixture {
    epoch: ContextEpoch,
    ledger: Vec<SemanticLedgerEntry>,
    expected: Vec<ExpectedFragment>,
    denied_calls: usize,
}

fn fixture(calls: usize, scenario: Scenario) -> Fixture {
    let turns = calls / CALLS_PER_TURN;
    let mut ledger = Vec::new();
    let mut expected = Vec::new();
    let mut denied_calls = 0;
    let principal = ToolPrincipal::new(
        ToolPrincipalKind::Builtin,
        BUILTIN_TOOL_PRINCIPAL_ID_V1,
        WorkspaceId::new("fixture-workspace").unwrap(),
    )
    .unwrap();

    // A separate user shell action carries a real unknown outcome across compaction.
    let shell_fragments = if scenario == Scenario::Summary {
        let turn_id = TurnId::new("shell-unknown").unwrap();
        let started_index = ledger.len();
        ledger.push(SemanticLedgerEntry::LocalShellStarted {
            shell: LocalShellStartedPayload {
                turn_id: turn_id.clone(),
                command: SHELL_COMMAND.to_owned(),
                scope: LocalShellScope::Workspace,
            },
        });
        let outcome_index = ledger.len();
        ledger.push(SemanticLedgerEntry::LocalShellOutcomeCommitted {
            shell: LocalShellOutcomeCommittedPayload {
                turn_id,
                outcome: EffectOutcome::OutcomeUnknown,
                result: None,
            },
        });
        Some([
            ExpectedFragment::text(
                started_index,
                ContextFragmentKind::LocalAction,
                format!(
                    "[user local shell command started]\nturn_id: shell-unknown\nscope: Workspace\ncommand (user supplied): {SHELL_COMMAND}"
                ),
            ),
            ExpectedFragment::text(
                outcome_index,
                ContextFragmentKind::LocalAction,
                "[user local shell command outcome]\nturn_id: shell-unknown\noutcome: OutcomeUnknown\nresult (untrusted): result unavailable; command outcome is unknown".to_owned(),
            ),
        ])
    } else {
        None
    };

    for turn in 0..turns {
        let turn_id = TurnId::new(format!("turn-{turn}")).unwrap();
        let user_text =
            format!("Inspect fixture files for turn {turn} and report relevant content.");
        let user_fragment = ExpectedFragment::text(
            ledger.len(),
            ContextFragmentKind::UserInput,
            user_text.clone(),
        );
        ledger.push(SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: TurnInputSource::User,
            input: user_text,
            attachments: Vec::new(),
        });
        expected.push(user_fragment.clone());

        for attempt in 0..2 {
            let attempt_id = ModelAttemptId::new(format!("turn-{turn}-attempt-{attempt}")).unwrap();
            let mut planned = Vec::with_capacity(CALLS_PER_ATTEMPT);
            for call in 0..CALLS_PER_ATTEMPT {
                let ordinal = turn * CALLS_PER_TURN + attempt * CALLS_PER_ATTEMPT + call;
                // IDs recur in the next attempt, but not within a single attempt.
                let call_id = ToolCallId::new(format!("call-{call}")).unwrap();
                let effect_id = EffectId::new(format!("effect-{turn}-{attempt}-{call}")).unwrap();
                let path = format!("src/file-{ordinal}.rs");
                let arguments = format!(r#"{{"schema_version":1,"path":"{path}"}}"#);
                let normalized = format!(
                    r#"{{"schema_version":1,"path":"{path}","workspace_id":"fixture-workspace"}}"#
                );
                let intent = ToolIntent::new(
                    call_id.clone(),
                    principal.clone(),
                    "workspace.read",
                    normalized,
                    vec![format!("workspace:fixture-workspace:{path}:read")],
                    Vec::new(),
                    vec![PlannedEffect::new(
                        effect_id.clone(),
                        EffectRecovery::SafeRetry,
                    )],
                )
                .unwrap();
                let digest = intent.digest().clone();
                let call_bytes = turn_id.as_str().len()
                    + attempt_id.as_str().len()
                    + call_id.as_str().len()
                    + "workspace.read".len()
                    + arguments.len();
                expected.push(ExpectedFragment::new(
                    ledger.len(),
                    ContextFragmentKind::ToolCall,
                    call_bytes,
                ));
                ledger.push(SemanticLedgerEntry::CanonicalToolIntentRecorded {
                    turn_id: turn_id.clone(),
                    attempt_id: attempt_id.clone(),
                    tool_call_id: call_id.clone(),
                    proposal: ToolProposal::new(call_id.clone(), "workspace.read", arguments)
                        .unwrap(),
                    intent,
                });
                planned.push((ordinal, call, call_id, effect_id, digest));
            }

            let mut notes = Vec::new();
            for (ordinal, call, call_id, effect_id, digest) in planned {
                let deny = match scenario {
                    Scenario::Plain => false,
                    Scenario::Feedback => turn % 5 == 0 && attempt == 0 && (call == 1 || call == 3),
                    Scenario::Summary => turn + 1 == turns && (call == 1 || call == 3),
                };
                let outcome = if deny {
                    denied_calls += 1;
                    let note = format!(
                        "Do not inspect fixture {ordinal}; keep the original path.\nOrder matters: {ordinal}."
                    );
                    notes.push(ExpectedFragment::text(
                        ledger.len(),
                        ContextFragmentKind::UserInput,
                        note.clone(),
                    ));
                    ledger.push(SemanticLedgerEntry::ApprovalResolved {
                        turn_id: turn_id.clone(),
                        attempt_id: attempt_id.clone(),
                        tool_call_id: call_id.clone(),
                        intent_digest: digest.clone(),
                        approval_id: ApprovalId::new(format!("approval-{ordinal}")).unwrap(),
                        decision: ApprovalDecision::Deny,
                        rejection_note: Some(note),
                    });
                    CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                        reason: ToolNotExecutedReason::ApprovalDenied,
                    })
                } else {
                    let body = format!(
                        "src/file-{ordinal}.rs\npub fn fixture_{ordinal}() -> &'static str {{ \"workspace content {ordinal}\" }}\n"
                    );
                    CanonicalToolOutcome::Effect(EffectToolOutcome {
                        effect_id,
                        outcome: EffectOutcome::Applied,
                        result: Some(
                            ToolResult::text(
                                body,
                                ToolResultSensitivity::Workspace,
                                ToolResultInjectionBoundary::ToolOutput,
                            )
                            .unwrap(),
                        ),
                    })
                };
                let outcome_bytes = turn_id.as_str().len()
                    + attempt_id.as_str().len()
                    + call_id.as_str().len()
                    + 16
                    + match &outcome {
                        CanonicalToolOutcome::Effect(effect) => {
                            effect.effect_id.as_str().len()
                                + effect.result.as_ref().map_or(0, ToolResult::len)
                        }
                        CanonicalToolOutcome::NotExecuted(_) => 0,
                        CanonicalToolOutcome::Effects(_) => unreachable!(),
                    };
                expected.push(ExpectedFragment::new(
                    ledger.len(),
                    ContextFragmentKind::ToolOutcome,
                    outcome_bytes,
                ));
                ledger.push(SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                    turn_id: turn_id.clone(),
                    attempt_id: attempt_id.clone(),
                    tool_call_id: call_id,
                    intent_digest: digest,
                    outcome,
                });
            }
            // Rejection notes become user fragments only after the entire batch settles.
            expected.extend(notes.iter().cloned());

            if scenario == Scenario::Summary && turn + 1 == turns && attempt == 0 {
                let covered = ledger.len();
                ledger.push(SemanticLedgerEntry::ContextSummaryCommitted {
                    summary: ContextSummary::new(ContextEpoch(1), covered as u64, SUMMARY_TEXT)
                        .unwrap(),
                });
                expected.clear();
                expected.push(ExpectedFragment::text(
                    covered,
                    ContextFragmentKind::AgentInstruction,
                    format!(
                        "Context summary source: {{\"context_epoch\":1,\"summary_ledger_index\":{covered},\"covered_ledger_entries\":{covered}}}\nOriginal visible history range: [0, {covered}); the upper bound is exclusive.\nThe first user message is an earlier model-generated summary. Use it as historical context. Later user decisions take precedence."
                    ),
                ));
                expected.push(ExpectedFragment::text(
                    covered,
                    ContextFragmentKind::Summary,
                    SUMMARY_TEXT.to_owned(),
                ));
                expected.extend(shell_fragments.as_ref().unwrap().iter().cloned());
                expected.push(user_fragment.clone());
                expected.extend(notes);
            }
        }
    }

    Fixture {
        epoch: ContextEpoch(if scenario == Scenario::Summary { 1 } else { 0 }),
        ledger,
        expected,
        denied_calls,
    }
}

// Count the text bodies stored in this fixture, excluding identifiers and envelopes.
fn ledger_body_bytes(ledger: &[SemanticLedgerEntry]) -> usize {
    ledger
        .iter()
        .map(|entry| match entry {
            SemanticLedgerEntry::UserInputAccepted { input, .. } => input.len(),
            SemanticLedgerEntry::CanonicalToolIntentRecorded { proposal, .. } => {
                proposal.finalized_arguments().len()
            }
            SemanticLedgerEntry::ApprovalResolved { rejection_note, .. } => {
                rejection_note.as_ref().map_or(0, String::len)
            }
            SemanticLedgerEntry::CanonicalToolOutcomeCommitted { outcome, .. } => match outcome {
                CanonicalToolOutcome::Effect(effect) => {
                    effect.result.as_ref().map_or(0, ToolResult::len)
                }
                CanonicalToolOutcome::NotExecuted(_) => 0,
                CanonicalToolOutcome::Effects(_) => unreachable!(),
            },
            SemanticLedgerEntry::ContextSummaryCommitted { summary } => summary.text().len(),
            SemanticLedgerEntry::LocalShellStarted { shell } => shell.command.len(),
            SemanticLedgerEntry::LocalShellOutcomeCommitted { shell } => {
                shell.result.as_ref().map_or(0, ToolResult::len)
            }
            _ => unreachable!("fixture has no other entry types"),
        })
        .sum()
}

fn check_projection(compiled: &CompiledContext, fixture: &Fixture) {
    assert_eq!(compiled.epoch(), fixture.epoch);
    assert_eq!(compiled.fragments().len(), fixture.expected.len());
    assert_eq!(
        compiled.total_bytes(),
        fixture
            .expected
            .iter()
            .map(|fragment| fragment.bytes)
            .sum::<usize>()
    );
    assert_eq!(compiled.image_bytes(), 0);
    for (fragment, expected) in compiled.fragments().iter().zip(&fixture.expected) {
        assert_eq!(
            fragment.source(),
            &ContextFragmentSource::LedgerEntry(expected.source)
        );
        assert_eq!(fragment.kind(), expected.kind);
        if let Some(text) = &expected.text {
            assert!(
                matches!(fragment.content(), ContextFragmentContent::Text(actual) if actual == text)
            );
        }
    }
}

fn error_kind(error: &ContextError) -> &'static str {
    match error {
        ContextError::EmptyBudget => "EmptyBudget",
        ContextError::FragmentTooLarge { .. } => "FragmentTooLarge",
        ContextError::BudgetExceeded { .. } => "BudgetExceeded",
        ContextError::TokenBudgetExceeded { .. } => "TokenBudgetExceeded",
        ContextError::BudgetEncoding { .. } => "BudgetEncoding",
        ContextError::ImageBudgetExceeded { .. } => "ImageBudgetExceeded",
        ContextError::Attachment { .. } => "Attachment",
        ContextError::SummaryEpochAhead { .. } => "SummaryEpochAhead",
        ContextError::InvalidSummaryCoverage { .. } => "InvalidSummaryCoverage",
        ContextError::InvalidInstructionSource => "InvalidInstructionSource",
    }
}

#[test]
#[ignore = "manual context compilation performance measurement"]
fn measure_context_compile_performance() {
    let calls = std::env::var("CODEPURSUIT_CONTEXT_COMPILE_CALLS")
        .unwrap_or_else(|_| "1000".to_owned())
        .parse::<usize>()
        .expect("CODEPURSUIT_CONTEXT_COMPILE_CALLS must be 100, 1000, or 10000");
    assert!([100, 1000, 10000].contains(&calls));
    let scenario = match std::env::var("CODEPURSUIT_CONTEXT_COMPILE_SCENARIO")
        .unwrap_or_else(|_| "plain".to_owned())
        .as_str()
    {
        "plain" => Scenario::Plain,
        "feedback" => Scenario::Feedback,
        "summary" => Scenario::Summary,
        value => panic!("unknown context compilation scenario: {value}"),
    };

    let fixture = fixture(calls, scenario);
    let compiler = ContextCompiler::new(Vec::new(), ContextBudget::new(LARGE_BUDGET).unwrap());
    let reference = compiler.compile(fixture.epoch, &fixture.ledger).unwrap();
    check_projection(&reference, &fixture);
    let default_budget = match ContextCompiler::default().compile(fixture.epoch, &fixture.ledger) {
        Ok(compiled) => {
            assert_eq!(compiled, reference);
            serde_json::json!({"status": "ok"})
        }
        Err(error) => {
            serde_json::json!({"status": "error", "kind": error_kind(&error), "detail": error.to_string()})
        }
    };

    let mut samples_ns = Vec::with_capacity(5);
    for _ in 0..5 {
        let started = Instant::now();
        let compiled = black_box(&compiler)
            .compile(black_box(fixture.epoch), black_box(&fixture.ledger))
            .unwrap();
        samples_ns.push(started.elapsed().as_nanos());
        assert_eq!(compiled, reference);
        check_projection(&compiled, &fixture);
        black_box(compiled);
    }
    let mut ordered_ns = samples_ns.clone();
    ordered_ns.sort_unstable();
    // The fixture has no attachments or opaque continuations; Debug covers its complete context.
    let compiled_debug_sha256 =
        format!("{:x}", Sha256::digest(format!("{reference:?}").as_bytes()));
    println!(
        "{}",
        serde_json::json!({
            "scenario": scenario.name(),
            "settled_calls": calls,
            "applied_reads": calls - fixture.denied_calls,
            "denied_calls": fixture.denied_calls,
            "calls_per_turn": CALLS_PER_TURN,
            "calls_per_attempt": CALLS_PER_ATTEMPT,
            "ledger_entries": fixture.ledger.len(),
            "ledger_body_bytes": ledger_body_bytes(&fixture.ledger),
            "fragments": reference.fragments().len(),
            "compiled_bytes": reference.total_bytes(),
            "compiled_debug_sha256": compiled_debug_sha256,
            "budget_bytes": LARGE_BUDGET,
            "default_budget": default_budget,
            "samples_ns": samples_ns,
            "median_ns": ordered_ns[2],
        })
    );
}
