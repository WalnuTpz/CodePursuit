use codepursuit_core::{TurnInputSource, USER_ASK_OPERATION};
use codepursuit_protocol::{
    CanonicalToolOutcome, EffectOutcome, ToolResultContent, ToolResultSensitivity,
};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use codepursuit_core::{
    ExecutionTransaction, MAX_CONTEXT_FRAGMENT_BYTES, ReducerEvent, SemanticLedgerEntry,
};
use codepursuit_protocol::{AssistantItemId, ModelAttemptId, SessionId, TurnId};
use codepursuit_storage::SessionCollaborationMode;

use crate::session::{BuiltinToolPolicy, SessionRuntime};

#[derive(Debug)]
pub(crate) struct PreparedImplementation {
    pub input: String,
    pub source: String,
}

pub(crate) enum PlanCommand {
    List { before: Option<usize> },
    Show { number: usize },
    Implement { number: Option<usize> },
}

pub(crate) fn parse(value: &str) -> Result<Option<PlanCommand>, String> {
    const USAGE: &str = "Use /plan list [BEFORE], /plan show N or /plan implement [N]. Use an answer number from /plan list.";
    let mut words = value.split_whitespace();
    let command = match words.next() {
        Some(command @ ("list" | "show" | "implement")) => command,
        _ => return Ok(None),
    };
    let number = words
        .next()
        .map(|word| word.parse::<usize>().ok().filter(|&n| n > 0).ok_or(USAGE))
        .transpose()?;
    if words.next().is_some() {
        return Err(USAGE.to_owned());
    }
    Ok(Some(match command {
        "list" => PlanCommand::List { before: number },
        "show" => PlanCommand::Show {
            number: number.ok_or(USAGE)?,
        },
        _ => PlanCommand::Implement { number },
    }))
}

pub(crate) fn list(runtime: &SessionRuntime, before: Option<usize>) -> Result<String, String> {
    let answers = answers(runtime.projection().session_id(), runtime.records());
    let end = before.map_or(answers.len(), |n| n.saturating_sub(1));
    if end == 0 || end > answers.len() {
        return Err(
            "No completed answers in this range. Use /plan list for recent answers.".to_owned(),
        );
    }
    let start = end.saturating_sub(10);
    let mut output = String::from("Completed answers in this Session");
    for (offset, answer) in answers[start..end].iter().enumerate().rev() {
        let mut chars = answer
            .items
            .iter()
            .flat_map(|(_, text)| text.trim().chars().chain([' ']));
        let preview = chars
            .by_ref()
            .take(120)
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect::<String>();
        let more = if chars.next().is_some() { "…" } else { "" };
        let _ = write!(
            output,
            "\n  {}  {}{more}",
            start + offset + 1,
            preview.trim_end()
        );
    }
    if start > 0 {
        let _ = write!(output, "\nOlder answers  /plan list {}", start + 1);
    }
    output.push_str("\nReview with /plan show N. Prepare a draft with /plan implement N.");
    Ok(output)
}

/// Prepare user-editable input without changing the Session or its journal.
pub(crate) fn prepare(
    runtime: &SessionRuntime,
    number: Option<usize>,
) -> Result<PreparedImplementation, String> {
    if runtime.collaboration_mode() != SessionCollaborationMode::Plan
        || !matches!(
            runtime.builtin_tool_policy(),
            BuiltinToolPolicy::Coding | BuiltinToolPolicy::ReadOnly
        )
    {
        return Err("/plan implement is available in the main Session's Plan mode".to_owned());
    }
    if runtime.collaboration_mode_change_blocked() {
        return Err(
            "finish the active Turn, approval, question, or unresolved effect first".to_owned(),
        );
    }
    if runtime
        .goal_is_active()
        .map_err(|error| error.to_string())?
    {
        return Err("pause the active Goal before using /plan implement".to_owned());
    }

    let session = runtime.projection().session_id();
    let answers = answers(session, runtime.records());
    let Some(number) = number else {
        let answer = answers
            .last()
            .ok_or_else(|| "no completed answer is available for /plan implement".to_owned())?;
        return render(session, answer);
    };
    let selected = number
        .checked_sub(1)
        .and_then(|i| answers.get(i))
        .ok_or_else(|| {
            format!("No answer numbered {number}. Use /plan list to choose a completed answer.")
        })?;
    let mut draft = render(session, selected)?;
    append_decisions(
        &mut draft.input,
        runtime.records(),
        selected,
        &answers[number..],
    )?;
    Ok(draft)
}

struct Answer<'a> {
    turn_id: TurnId,
    attempt_id: ModelAttemptId,
    items: Vec<(&'a AssistantItemId, &'a str)>,
}

// A Turn can publish intermediate messages before tools run. Only its final
// accepted attempt supplies an answer. Compression leaves those records intact.
fn answers<'a>(session_id: &SessionId, records: &'a [ExecutionTransaction]) -> Vec<Answer<'a>> {
    let mut committed = HashSet::new();
    let mut answers = Vec::new();
    for transaction in records.iter().rev() {
        for record in transaction.events() {
            if record.session_id() == session_id
                && matches!(record.event(), ReducerEvent::TurnCommitted)
            {
                committed.insert(record.turn_id());
            }
        }
        for entry in transaction.ledger().iter().rev() {
            let SemanticLedgerEntry::FinalAssistantItemCommitted {
                turn_id,
                attempt_id,
                assistant_item_id,
                text,
                ..
            } = entry
            else {
                continue;
            };
            if committed.remove(turn_id) {
                answers.push(Answer {
                    turn_id: turn_id.clone(),
                    attempt_id: attempt_id.clone(),
                    items: Vec::new(),
                });
            }
            if let Some(answer) = answers.last_mut()
                && answer.turn_id == *turn_id
                && answer.attempt_id == *attempt_id
            {
                answer.items.push((assistant_item_id, text.as_str()));
            }
        }
    }
    answers.retain(|answer| answer.items.iter().any(|(_, t)| !t.trim().is_empty()));
    answers.reverse();
    for answer in &mut answers {
        answer.items.reverse();
    }
    answers
}

fn append_decisions(
    input: &mut String,
    records: &[ExecutionTransaction],
    selected: &Answer<'_>,
    following: &[Answer<'_>],
) -> Result<(), String> {
    input.push_str("\n\nDiscussion in order. Later user decisions override the plan and earlier requests. Assistant replies are historical context only.");
    let mut started = false;
    let mut questions = HashMap::new();
    let mut replies = following.iter().peekable();
    for entry in records.iter().flat_map(ExecutionTransaction::ledger) {
        match entry {
            SemanticLedgerEntry::UserInputAccepted {
                source,
                turn_id,
                input: text,
                ..
            } => {
                started |= *turn_id == selected.turn_id;
                if started && *source == TurnInputSource::User {
                    let _ = write!(input, "\n\nUser ({})\n{text}", turn_id.as_str());
                }
            }
            SemanticLedgerEntry::CanonicalToolIntentRecorded { intent, .. }
                if started && intent.normalized_operation() == USER_ASK_OPERATION =>
            {
                questions.insert(intent.digest(), intent);
            }
            SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                intent_digest,
                outcome: CanonicalToolOutcome::Effect(effect),
                ..
            } if let Some(intent) = questions.remove(intent_digest)
                && effect.outcome == EffectOutcome::Applied
                && let Some(result) = effect.result.as_ref()
                && result.sensitivity() != ToolResultSensitivity::Sensitive
                && let ToolResultContent::Text(text) = result.content() =>
            {
                let question = crate::tools::pending_user_question(intent)
                    .map_err(|error| error.to_string())?;
                let _ = write!(input, "\n\nQuestion\n{}", question.question());
                for (index, choice) in question.choices().into_iter().flatten().enumerate() {
                    let _ = write!(input, "\n{}. {choice}", index + 1);
                }
                let _ = write!(input, "\nUser answer\n{text}");
            }
            SemanticLedgerEntry::FinalAssistantItemCommitted {
                turn_id,
                attempt_id,
                ..
            } => {
                started |= *turn_id == selected.turn_id && *attempt_id == selected.attempt_id;
                if let Some(answer) =
                    replies.next_if(|a| a.turn_id == *turn_id && a.attempt_id == *attempt_id)
                {
                    let _ = write!(input, "\n\nAssistant ({})", turn_id.as_str());
                    for (_, text) in &answer.items {
                        let _ = write!(input, "\n{text}");
                    }
                }
            }
            _ => {}
        }
        check_size(input)?;
    }
    Ok(())
}

fn render(session_id: &SessionId, answer: &Answer<'_>) -> Result<PreparedImplementation, String> {
    let item_ids = answer
        .items
        .iter()
        .map(|(id, _)| id.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let source = format!(
        "Session: {}; Turn: {}; attempt: {}; items: {}",
        session_id.as_str(),
        answer.turn_id.as_str(),
        answer.attempt_id.as_str(),
        item_ids,
    );
    let mut input = format!(
        "Implement the following plan, preserving the agreed scope and constraints. Resolve remaining questions where necessary.\n\nSource: {source}\n\n"
    );
    for (index, (_, text)) in answer.items.iter().enumerate() {
        if index > 0 {
            input.push_str("\n\n");
        }
        input.push_str(text);
    }
    check_size(&input)?;
    Ok(PreparedImplementation { input, source })
}

fn check_size(input: &str) -> Result<(), String> {
    if input.len() > MAX_CONTEXT_FRAGMENT_BYTES {
        return Err(format!(
            "the implementation draft is {} bytes, exceeding the {}-byte input limit; refine the plan before preparing it",
            input.len(),
            MAX_CONTEXT_FRAGMENT_BYTES,
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{SessionApproval, WorkspaceInstructionPolicy};
    use codepursuit_core::{
        AccountProfileIdentity, AssistantContinuation, ProviderApiSurfaceV1, ProviderEndpointV1,
        ProviderEvent, ProviderKind, ProviderModelIdentity, ProviderTargetV1, ProviderTerminal,
        ProviderTransportOptionsFingerprint, RuntimeProgress, RuntimeStep, TurnTerminalState,
    };
    use codepursuit_protocol::{CommandId, WorkspaceId};
    use codepursuit_storage::SessionDescriptor;

    struct Fixture {
        runtime: SessionRuntime,
        _directory: tempfile::TempDir,
    }

    fn fixture() -> Fixture {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let descriptor = SessionDescriptor::new(
            ProviderTargetV1::new(
                ProviderKind::new("fixture").unwrap(),
                ProviderEndpointV1::new("https://fixture.invalid", "/v1", "fixture-target")
                    .unwrap(),
                AccountProfileIdentity::Anonymous,
                ProviderApiSurfaceV1::new("fixture", "v1").unwrap(),
                ProviderModelIdentity::new("fixture-model").unwrap(),
                ProviderTransportOptionsFingerprint::new("fixture-transport").unwrap(),
            ),
            "{}",
        )
        .unwrap()
        .with_collaboration_mode(SessionCollaborationMode::Plan);
        let runtime = SessionRuntime::create(
            directory.path().join("runtime.db"),
            &workspace,
            SessionId::new("plan-implementation-session").unwrap(),
            WorkspaceId::new("plan-implementation-workspace").unwrap(),
            &descriptor,
            BuiltinToolPolicy::Coding,
            SessionApproval::AllowOnce,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        Fixture {
            runtime,
            _directory: directory,
        }
    }

    fn start(runtime: &mut SessionRuntime, label: &str) -> ModelAttemptId {
        let RuntimeStep::ProviderDispatch { attempt_id, .. } = runtime
            .start_turn_step(
                CommandId::new(format!("{label}-command")).unwrap(),
                TurnId::new(format!("{label}-turn")).unwrap(),
                "make a plan".to_owned(),
                Vec::new(),
            )
            .unwrap()
        else {
            panic!("the fixture Turn must dispatch");
        };
        attempt_id
    }

    fn complete(runtime: &mut SessionRuntime, attempt_id: &ModelAttemptId, items: &[(&str, &str)]) {
        let mut events = Vec::new();
        let mut item_ids = Vec::new();
        for (name, text) in items {
            let id = AssistantItemId::new(*name).unwrap();
            events.push(ProviderEvent::AssistantItemStarted {
                attempt_id: attempt_id.clone(),
                assistant_item_id: id.clone(),
            });
            events.push(ProviderEvent::AssistantTextDelta {
                attempt_id: attempt_id.clone(),
                assistant_item_id: id.clone(),
                fragment: (*text).to_owned(),
            });
            events.push(ProviderEvent::AssistantContinuation {
                attempt_id: attempt_id.clone(),
                assistant_item_id: id.clone(),
                continuation: AssistantContinuation::new("private-native-continuation".to_owned()),
            });
            events.push(ProviderEvent::AssistantItemFinalized {
                attempt_id: attempt_id.clone(),
                assistant_item_id: id.clone(),
            });
            item_ids.push(id);
        }
        events.extend([
            ProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: item_ids,
                tool_call_ids: Vec::new(),
            },
            ProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            ProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::completed(),
            },
        ]);
        assert!(matches!(
            runtime.complete_provider_step(attempt_id.clone(), Ok(events)),
            Ok(RuntimeStep::Blocked(RuntimeProgress::Terminal(
                TurnTerminalState::Committed
            )))
        ));
    }

    #[test]
    fn plan_implementation_preserves_last_committed_answer_items_and_identity() {
        let mut fixture = fixture();
        let earlier = start(&mut fixture.runtime, "earlier");
        complete(
            &mut fixture.runtime,
            &earlier,
            &[("old-item", "old answer")],
        );
        let attempt = start(&mut fixture.runtime, "selected");
        complete(
            &mut fixture.runtime,
            &attempt,
            &[
                ("first-item", "First item\n  preserve spacing"),
                ("second-item", "第二项\n"),
            ],
        );

        let failed = start(&mut fixture.runtime, "failed");
        let partial_id = AssistantItemId::new("unaccepted-partial").unwrap();
        let partial = vec![
            ProviderEvent::AssistantItemStarted {
                attempt_id: failed.clone(),
                assistant_item_id: partial_id.clone(),
            },
            ProviderEvent::AssistantTextDelta {
                attempt_id: failed.clone(),
                assistant_item_id: partial_id,
                fragment: "unaccepted partial output".to_owned(),
            },
            ProviderEvent::TransportEnded {
                attempt_id: failed.clone(),
            },
            ProviderEvent::Terminal {
                attempt_id: failed.clone(),
                terminal: ProviderTerminal::abnormal_eof(),
            },
        ];
        assert!(matches!(
            fixture.runtime.complete_provider_step(failed, Ok(partial)),
            Ok(RuntimeStep::Blocked(RuntimeProgress::Terminal(
                TurnTerminalState::Failed
            )))
        ));
        let before = fixture.runtime.records().to_vec();
        let prepared = prepare(&fixture.runtime, None).unwrap();
        assert_eq!(
            prepared.source,
            format!(
                "Session: plan-implementation-session; Turn: selected-turn; attempt: {}; items: first-item, second-item",
                attempt.as_str()
            )
        );
        assert!(prepared.input.contains(&prepared.source));
        assert!(
            prepared
                .input
                .ends_with("First item\n  preserve spacing\n\n第二项\n")
        );
        assert!(!prepared.input.contains("old answer"));
        assert!(!prepared.input.contains("unaccepted partial output"));
        assert!(!prepared.input.contains("private-native-continuation"));
        assert_eq!(fixture.runtime.records(), before.as_slice());
        assert_eq!(
            fixture.runtime.collaboration_mode(),
            SessionCollaborationMode::Plan
        );
    }

    #[test]
    fn numbered_plan_keeps_original_items_and_subsequent_decisions_after_revisions() {
        let mut fixture = fixture();
        let base = start(&mut fixture.runtime, "base");
        complete(
            &mut fixture.runtime,
            &base,
            &[
                ("original", "Ship a new parser."),
                ("test", "Check malformed input."),
            ],
        );
        for (number, reply) in [
            "Explain the parser.",
            "Preserve diagnostics.",
            "Cancel the parser change. Only improve diagnostics.",
        ]
        .iter()
        .enumerate()
        {
            let label = format!("followup-{number}");
            let RuntimeStep::ProviderDispatch { attempt_id, .. } = fixture
                .runtime
                .start_turn_step(
                    CommandId::new(format!("{label}-command")).unwrap(),
                    TurnId::new(format!("{label}-turn")).unwrap(),
                    reply.to_string(),
                    Vec::new(),
                )
                .unwrap()
            else {
                panic!("expected dispatch")
            };
            complete(
                &mut fixture.runtime,
                &attempt_id,
                &[(&label, &format!("Response {number}"))],
            );
        }
        let before = fixture.runtime.records().to_vec();
        assert!(
            list(&fixture.runtime, None)
                .unwrap()
                .contains("1  Ship a new parser.")
        );
        assert!(
            !list(&fixture.runtime, Some(3))
                .unwrap()
                .contains("Response 1")
        );
        assert!(prepare(&fixture.runtime, Some(5)).is_err());
        let draft = prepare(&fixture.runtime, Some(1)).unwrap();
        assert!(draft.source.contains("original, test"));
        let mut cursor = draft.input.as_str();
        for text in [
            "Ship a new parser.",
            "Check malformed input.",
            "Explain the parser.",
            "Response 0",
            "Preserve diagnostics.",
            "Response 1",
            "Cancel the parser change. Only improve diagnostics.",
            "Response 2",
        ] {
            assert_eq!(draft.input.matches(text).count(), 1);
            cursor = cursor.split_once(text).unwrap().1;
        }
        assert!(!draft.input.contains("private-native-continuation"));
        assert_eq!(fixture.runtime.records(), before);
        assert_eq!(
            fixture.runtime.collaboration_mode(),
            SessionCollaborationMode::Plan
        );
        assert!(
            prepare(&fixture.runtime, None)
                .unwrap()
                .input
                .ends_with("Response 2")
        );
    }

    #[test]
    fn numbered_plan_retains_choices_for_a_short_answer() {
        let mut fixture = fixture();
        let runtime = &mut fixture.runtime;
        let attempt_id = start(runtime, "format");
        let call = codepursuit_protocol::ToolCallId::new("format-question").unwrap();
        let arguments = serde_json::json!({
            "question":"Which output format?", "choices":["NDJSON", "JSON array"]
        })
        .to_string();
        let events = vec![
            ProviderEvent::ToolCallStarted {
                attempt_id: attempt_id.clone(),
                tool_call_id: call.clone(),
                name: crate::USER_ASK_OPERATION.to_owned(),
            },
            ProviderEvent::ToolArgumentsDelta {
                attempt_id: attempt_id.clone(),
                tool_call_id: call.clone(),
                fragment: arguments.clone(),
            },
            ProviderEvent::ToolCallFinalized {
                attempt_id: attempt_id.clone(),
                tool_call_id: call.clone(),
                arguments,
            },
            ProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: Vec::new(),
                tool_call_ids: vec![call.clone()],
            },
            ProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            ProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::completed(),
            },
        ];
        assert!(matches!(
            runtime
                .complete_provider_step(attempt_id.clone(), Ok(events))
                .unwrap(),
            RuntimeStep::Blocked(RuntimeProgress::UserInteractionPending { .. })
        ));
        let pending = runtime
            .product_view()
            .runtime
            .turn
            .unwrap()
            .pending_interaction
            .unwrap();
        let RuntimeStep::ProviderDispatch {
            attempt_id: next_attempt,
            ..
        } = runtime
            .user_response_step(
                CommandId::new("format-answer").unwrap(),
                call,
                codepursuit_core::IntentDigest::new(pending.intent_digest).unwrap(),
                "2".to_owned(),
            )
            .unwrap()
        else {
            panic!("the actual user answer must continue its Turn");
        };

        complete(
            runtime,
            &next_attempt,
            &[("format-plan", "Use the selected output.")],
        );
        let draft = prepare(runtime, Some(1)).unwrap();
        assert!(
            draft
                .input
                .contains("Which output format?\n1. NDJSON\n2. JSON array\nUser answer\n2")
        );
    }

    #[test]
    fn plan_selection_requires_a_number_from_the_session() {
        assert!(matches!(
            parse("implement 2"),
            Ok(Some(PlanCommand::Implement { number: Some(2) }))
        ));
        assert!(matches!(
            parse("show 1"),
            Ok(Some(PlanCommand::Show { number: 1 }))
        ));
        assert!(matches!(
            parse("list 11"),
            Ok(Some(PlanCommand::List { before: Some(11) }))
        ));
        for invalid in ["list 0", "show", "show 1 2", "implement invalid"] {
            assert!(parse(invalid).is_err(), "{invalid}");
        }
        assert!(matches!(parse("off"), Ok(None)));
    }

    #[test]
    fn plan_implementation_rejects_empty_and_active_turns() {
        let mut fixture = fixture();
        assert!(
            prepare(&fixture.runtime, None)
                .unwrap_err()
                .contains("no completed answer")
        );
        let attempt = start(&mut fixture.runtime, "blank");
        assert!(
            prepare(&fixture.runtime, None)
                .unwrap_err()
                .contains("active Turn")
        );
        complete(&mut fixture.runtime, &attempt, &[("blank-item", " \n\t")]);
        assert!(
            prepare(&fixture.runtime, None)
                .unwrap_err()
                .contains("no completed answer")
        );
    }

    #[test]
    fn plan_implementation_requires_active_goal_to_be_paused() {
        let mut fixture = fixture();
        let attempt = start(&mut fixture.runtime, "goal");
        complete(&mut fixture.runtime, &attempt, &[("goal-item", "The plan")]);
        fixture.runtime.set_goal("finish the work", None).unwrap();
        let before = fixture.runtime.records().to_vec();
        assert!(
            prepare(&fixture.runtime, None)
                .unwrap_err()
                .contains("pause the active Goal")
        );
        assert!(fixture.runtime.goal_is_active().unwrap());
        assert_eq!(fixture.runtime.records(), before.as_slice());
        fixture.runtime.pause_goal("user paused it").unwrap();
        assert!(
            prepare(&fixture.runtime, None)
                .unwrap()
                .input
                .ends_with("The plan")
        );
    }

    #[test]
    fn plan_implementation_counts_header_and_utf8_against_input_limit() {
        fn answer<'a>(item: &'a AssistantItemId, text: &'a str) -> Answer<'a> {
            Answer {
                turn_id: TurnId::new("boundary-turn").unwrap(),
                attempt_id: ModelAttemptId::new("boundary-attempt").unwrap(),
                items: vec![(item, text)],
            }
        }
        let session = SessionId::new("boundary-session").unwrap();
        let item_id = AssistantItemId::new("boundary-item").unwrap();
        let prefix_bytes = render(&session, &answer(&item_id, "x"))
            .unwrap()
            .input
            .len()
            - 1;
        let exact = format!(
            "{}界",
            "x".repeat(MAX_CONTEXT_FRAGMENT_BYTES - prefix_bytes - 3)
        );
        let prepared = render(&session, &answer(&item_id, &exact)).unwrap();
        assert_eq!(prepared.input.len(), MAX_CONTEXT_FRAGMENT_BYTES);
        assert!(prepared.input.ends_with(&exact));
        let over = format!("{exact}x");
        let error = render(&session, &answer(&item_id, &over)).unwrap_err();
        assert!(error.contains(&format!("{} bytes", MAX_CONTEXT_FRAGMENT_BYTES + 1)));
        assert!(error.contains(&format!("{}-byte input limit", MAX_CONTEXT_FRAGMENT_BYTES)));
    }
}
