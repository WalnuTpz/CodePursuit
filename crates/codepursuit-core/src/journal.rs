use crate::reducer::{apply_replayed_event, set_replayed_revision};
use crate::{
    AssistantContinuation, ContextSummary, InputAttachment, IntentDigest,
    ProviderOutputObservationMetadata, ReducerError, ReducerEvent, ResponseRejection, SessionState,
    ToolIntent, ToolProposal,
};
use codepursuit_protocol::{
    ApprovalDecision, ApprovalId, AssistantItemId, CANONICAL_DIGEST_INPUT_VERSION_V1,
    CanonicalToolOutcome, CommandId, DURABLE_EVENT_SCHEMA_VERSION, DurableEventEnvelope, EventId,
    EventSequence, EventTimestamp, LocalShellOutcomeCommittedPayload, LocalShellStartedPayload,
    ModelAttemptId, ReviewOutcomeCommittedPayload, ReviewStartedPayload, Revision, SessionId,
    ToolCallId, TurnId,
};
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SemanticLedgerEntry {
    UserInputAccepted {
        turn_id: TurnId,
        source: TurnInputSource,
        input: String,
        attachments: Vec<InputAttachment>,
    },
    ProviderResponseRejectionRecorded {
        turn_id: TurnId,
        attempt_id: ModelAttemptId,
        rejection: ResponseRejection,
    },
    ProviderOutputObserved {
        turn_id: TurnId,
        attempt_id: ModelAttemptId,
        observation: ProviderOutputObservationMetadata,
    },
    FinalAssistantItemCommitted {
        turn_id: TurnId,
        attempt_id: ModelAttemptId,
        assistant_item_id: AssistantItemId,
        text: String,
        continuation: Option<AssistantContinuation>,
    },
    CanonicalToolIntentRecorded {
        turn_id: TurnId,
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        proposal: ToolProposal,
        intent: ToolIntent,
    },
    ToolProposalRejected {
        turn_id: TurnId,
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        proposal: ToolProposal,
        message: String,
    },
    ApprovalResolved {
        turn_id: TurnId,
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
        approval_id: ApprovalId,
        decision: ApprovalDecision,
        rejection_note: Option<String>,
    },
    CanonicalToolOutcomeCommitted {
        turn_id: TurnId,
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
        outcome: CanonicalToolOutcome,
    },
    ContextSummaryCommitted {
        summary: ContextSummary,
    },
    ReviewStarted {
        review: ReviewStartedPayload,
    },
    ReviewOutcomeCommitted {
        review: ReviewOutcomeCommittedPayload,
    },
    LocalShellStarted {
        shell: LocalShellStartedPayload,
    },
    LocalShellOutcomeCommitted {
        shell: LocalShellOutcomeCommittedPayload,
    },
}

/// The accepted Turn's origin. Goal turns are durable internal continuation
/// turns and must not be presented or replayed as newly typed user requests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TurnInputSource {
    #[default]
    User,
    Goal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionEventRecord {
    event_id: EventId,
    session_id: SessionId,
    turn_id: TurnId,
    sequence: EventSequence,
    timestamp: EventTimestamp,
    event: ReducerEvent,
}

impl ExecutionEventRecord {
    pub fn new(
        event_id: EventId,
        session_id: SessionId,
        turn_id: TurnId,
        sequence: EventSequence,
        timestamp: EventTimestamp,
        event: ReducerEvent,
    ) -> Self {
        Self {
            event_id,
            session_id,
            turn_id,
            sequence,
            timestamp,
            event,
        }
    }

    pub fn event_id(&self) -> &EventId {
        &self.event_id
    }

    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    pub fn turn_id(&self) -> &TurnId {
        &self.turn_id
    }

    pub fn sequence(&self) -> EventSequence {
        self.sequence
    }

    pub fn timestamp(&self) -> &EventTimestamp {
        &self.timestamp
    }

    pub fn event(&self) -> &ReducerEvent {
        &self.event
    }

    pub fn durable_event_envelope(&self) -> Option<DurableEventEnvelope> {
        let event = self.event.durable_event()?;
        Some(DurableEventEnvelope {
            schema_version: DURABLE_EVENT_SCHEMA_VERSION,
            event_id: self.event_id.clone(),
            session_id: self.session_id.clone(),
            turn_id: self.turn_id.clone(),
            sequence: self.sequence,
            timestamp: self.timestamp.clone(),
            canonical_digest_input_version: CANONICAL_DIGEST_INPUT_VERSION_V1,
            event,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionTransaction {
    command_id: CommandId,
    base_revision: Revision,
    next_revision: Revision,
    events: Vec<ExecutionEventRecord>,
    ledger: Vec<SemanticLedgerEntry>,
}

impl ExecutionTransaction {
    pub fn new(
        command_id: CommandId,
        base_revision: Revision,
        next_revision: Revision,
        events: Vec<ExecutionEventRecord>,
        ledger: Vec<SemanticLedgerEntry>,
    ) -> Self {
        Self {
            command_id,
            base_revision,
            next_revision,
            events,
            ledger,
        }
    }

    pub fn command_id(&self) -> &CommandId {
        &self.command_id
    }

    pub fn base_revision(&self) -> Revision {
        self.base_revision
    }

    pub fn next_revision(&self) -> Revision {
        self.next_revision
    }

    pub fn events(&self) -> &[ExecutionEventRecord] {
        &self.events
    }

    pub fn ledger(&self) -> &[SemanticLedgerEntry] {
        &self.ledger
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayedRuntimeState {
    pub projection: SessionState,
    pub ledger: Vec<SemanticLedgerEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayError {
    EmptyTransaction {
        command_id: CommandId,
    },
    DuplicateCommandId {
        command_id: CommandId,
    },
    DuplicateEventId {
        event_id: EventId,
    },
    SequenceConflict {
        expected: EventSequence,
        actual: EventSequence,
    },
    RevisionConflict {
        expected: Revision,
        actual: Revision,
    },
    InvalidNextRevision {
        base: Revision,
        next: Revision,
    },
    RevisionExhausted,
    SessionMismatch {
        expected: SessionId,
        actual: SessionId,
    },
    TurnMismatch {
        expected: TurnId,
        actual: TurnId,
    },
    EventWithoutTurn,
    InvalidEvent {
        sequence: EventSequence,
        source: ReducerError,
    },
    LedgerEventMismatch {
        command_id: CommandId,
    },
    ReviewLifecycleMismatch {
        turn_id: TurnId,
    },
    LocalShellLifecycleMismatch {
        turn_id: TurnId,
    },
}

impl fmt::Display for ReplayError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyTransaction { command_id } => {
                write!(
                    formatter,
                    "command {} has no recovery events",
                    command_id.as_str()
                )
            }
            Self::DuplicateCommandId { command_id } => {
                write!(
                    formatter,
                    "command {} appears more than once",
                    command_id.as_str()
                )
            }
            Self::DuplicateEventId { event_id } => {
                write!(
                    formatter,
                    "event ID {} appears more than once",
                    event_id.as_str()
                )
            }
            Self::SequenceConflict { expected, actual } => write!(
                formatter,
                "event sequence conflict: expected {}, got {}",
                expected.0, actual.0
            ),
            Self::RevisionConflict { expected, actual } => write!(
                formatter,
                "transaction base revision conflict: expected {}, got {}",
                expected.0, actual.0
            ),
            Self::InvalidNextRevision { base, next } => write!(
                formatter,
                "transaction revision must advance exactly once from {} to {}, got {}",
                base.0,
                base.0.saturating_add(1),
                next.0
            ),
            Self::RevisionExhausted => write!(formatter, "session revision is exhausted"),
            Self::SessionMismatch { expected, actual } => write!(
                formatter,
                "execution record session mismatch: expected {}, got {}",
                expected.as_str(),
                actual.as_str()
            ),
            Self::TurnMismatch { expected, actual } => write!(
                formatter,
                "execution record turn mismatch: expected {}, got {}",
                expected.as_str(),
                actual.as_str()
            ),
            Self::EventWithoutTurn => write!(formatter, "execution event has no active turn"),
            Self::InvalidEvent { sequence, source } => {
                write!(
                    formatter,
                    "invalid event at sequence {}: {source}",
                    sequence.0
                )
            }
            Self::LedgerEventMismatch { command_id } => write!(
                formatter,
                "semantic ledger delta does not match command {} events",
                command_id.as_str()
            ),
            Self::ReviewLifecycleMismatch { turn_id } => write!(
                formatter,
                "local review {} has an invalid started/outcome lifecycle",
                turn_id.as_str()
            ),
            Self::LocalShellLifecycleMismatch { turn_id } => write!(
                formatter,
                "local shell {} has an invalid started/outcome/recovery lifecycle",
                turn_id.as_str()
            ),
        }
    }
}

impl Error for ReplayError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidEvent { source, .. } => Some(source),
            _ => None,
        }
    }
}

pub fn replay_records(
    initial: &SessionState,
    transactions: &[ExecutionTransaction],
) -> Result<ReplayedRuntimeState, ReplayError> {
    let mut projection = initial.clone();
    let mut ledger = Vec::with_capacity(transactions.iter().map(|tx| tx.ledger.len()).sum());
    let mut next_sequence = EventSequence(1);
    let mut command_ids = HashSet::with_capacity(transactions.len());
    let mut event_ids = HashSet::with_capacity(transactions.iter().map(|tx| tx.events.len()).sum());
    let mut proposals = HashMap::new();
    let mut reviews: HashMap<TurnId, ReviewStartedPayload> = HashMap::new();

    for transaction in transactions {
        if transaction.events.is_empty() {
            return Err(ReplayError::EmptyTransaction {
                command_id: transaction.command_id.clone(),
            });
        }
        if !command_ids.insert(&transaction.command_id) {
            return Err(ReplayError::DuplicateCommandId {
                command_id: transaction.command_id.clone(),
            });
        }
        if transaction.base_revision != projection.revision() {
            return Err(ReplayError::RevisionConflict {
                expected: projection.revision(),
                actual: transaction.base_revision,
            });
        }
        let expected_next = projection
            .revision()
            .0
            .checked_add(1)
            .ok_or(ReplayError::RevisionExhausted)?;
        if transaction.next_revision != Revision(expected_next) {
            return Err(ReplayError::InvalidNextRevision {
                base: transaction.base_revision,
                next: transaction.next_revision,
            });
        }

        for record in &transaction.events {
            if record.sequence != next_sequence {
                return Err(ReplayError::SequenceConflict {
                    expected: next_sequence,
                    actual: record.sequence,
                });
            }
            if !event_ids.insert(&record.event_id) {
                return Err(ReplayError::DuplicateEventId {
                    event_id: record.event_id.clone(),
                });
            }
            if record.session_id != *projection.session_id() {
                return Err(ReplayError::SessionMismatch {
                    expected: projection.session_id().clone(),
                    actual: record.session_id.clone(),
                });
            }

            if let ReducerEvent::ToolProposalRecorded {
                attempt_id,
                proposal,
            } = &record.event
            {
                proposals.insert(
                    (attempt_id.clone(), proposal.tool_call_id().clone()),
                    proposal.clone(),
                );
            }
            if let ReducerEvent::HookIntentRecorded {
                attempt_id, intent, ..
            } = &record.event
            {
                proposals.insert(
                    (attempt_id.clone(), intent.tool_call_id().clone()),
                    hook_intent_proposal(intent),
                );
            }

            let expected_turn = match &record.event {
                ReducerEvent::TurnStarted { turn_id } => turn_id,
                ReducerEvent::ReviewStarted { review } => {
                    if reviews
                        .insert(review.turn_id.clone(), review.clone())
                        .is_some()
                        || record.turn_id != review.turn_id
                    {
                        return Err(ReplayError::ReviewLifecycleMismatch {
                            turn_id: review.turn_id.clone(),
                        });
                    }
                    &review.turn_id
                }
                ReducerEvent::ReviewOutcomeCommitted { review } => {
                    let Some(started_turn) = reviews
                        .get(&review.turn_id)
                        .map(|started| started.turn_id.clone())
                    else {
                        return Err(ReplayError::ReviewLifecycleMismatch {
                            turn_id: review.turn_id.clone(),
                        });
                    };
                    if record.turn_id != review.turn_id || review.turn_id != started_turn {
                        return Err(ReplayError::ReviewLifecycleMismatch {
                            turn_id: review.turn_id.clone(),
                        });
                    }
                    reviews.remove(&review.turn_id);
                    &review.turn_id
                }
                ReducerEvent::LocalShellStarted { shell } => &shell.turn_id,
                ReducerEvent::LocalShellOutcomeCommitted { shell } => &shell.turn_id,
                _ => projection
                    .current_turn()
                    .map(|turn| turn.id())
                    .ok_or(ReplayError::EventWithoutTurn)?,
            };
            if record.turn_id != *expected_turn {
                return Err(ReplayError::TurnMismatch {
                    expected: expected_turn.clone(),
                    actual: record.turn_id.clone(),
                });
            }

            apply_replayed_event(&mut projection, &record.event).map_err(|source| {
                ReplayError::InvalidEvent {
                    sequence: record.sequence,
                    source,
                }
            })?;
            next_sequence = EventSequence(
                next_sequence
                    .0
                    .checked_add(1)
                    .ok_or(ReplayError::RevisionExhausted)?,
            );
        }
        validate_semantic_ledger(transaction, &proposals)?;
        set_replayed_revision(&mut projection, transaction.next_revision);
        ledger.extend(transaction.ledger.iter().cloned());
    }

    Ok(ReplayedRuntimeState { projection, ledger })
}

fn hook_intent_proposal(intent: &ToolIntent) -> ToolProposal {
    ToolProposal::new(
        intent.tool_call_id().clone(),
        intent.normalized_operation().to_owned(),
        intent.normalized_arguments().to_owned(),
    )
    .expect("validated Hook intent fields form an internal Tool proposal")
}

fn validate_semantic_ledger(
    transaction: &ExecutionTransaction,
    proposals: &HashMap<(ModelAttemptId, ToolCallId), ToolProposal>,
) -> Result<(), ReplayError> {
    let mismatch = || ReplayError::LedgerEventMismatch {
        command_id: transaction.command_id.clone(),
    };
    for (index, record) in transaction.events.iter().enumerate() {
        if let ReducerEvent::ProviderContinuationSelected { attempt_id, .. } = &record.event
            && !index
                .checked_sub(1)
                .and_then(|i| transaction.events.get(i))
                .is_some_and(|previous| {
                    previous.turn_id == record.turn_id
                        && matches!(&previous.event, ReducerEvent::ModelAttemptStarted {
                            attempt_id: started,
                        } if started == attempt_id)
                })
        {
            return Err(mismatch());
        }
        if let ReducerEvent::ProviderContinuationOffered { attempt_id, .. } = &record.event {
            let outcome = index.checked_sub(1).and_then(|i| transaction.events.get(i));
            let transport = index.checked_sub(2).and_then(|i| transaction.events.get(i));
            let detail_index = index.checked_sub(3);
            let detail_index = detail_index.and_then(|i| {
                if matches!(
                    &transaction.events[i].event,
                    ReducerEvent::ProviderOutputObserved { .. }
                ) {
                    i.checked_sub(1)
                } else {
                    Some(i)
                }
            });
            let detail = detail_index.and_then(|i| transaction.events.get(i));
            let has_final_usage = transaction.events[..index].iter().any(|prior| {
                prior.turn_id == record.turn_id
                    && matches!(&prior.event, ReducerEvent::ProviderUsageRecorded {
                        attempt_id: observed, usage,
                    } if observed == attempt_id
                        && usage.finality() == crate::UsageFinality::Final
                        && usage.output_tokens().is_some_and(|output| output > 0))
            });
            if !outcome.is_some_and(|previous| {
                previous.turn_id == record.turn_id
                    && matches!(&previous.event, ReducerEvent::ModelAttemptTerminalRecorded {
                        attempt_id: observed, outcome: crate::ModelAttemptOutcome::Incomplete,
                    } if observed == attempt_id)
            }) || !transport.is_some_and(|previous| {
                previous.turn_id == record.turn_id
                    && matches!(&previous.event, ReducerEvent::ProviderTransportEnded {
                        attempt_id: observed,
                    } if observed == attempt_id)
            }) || !detail.is_some_and(|previous| {
                previous.turn_id == record.turn_id
                    && matches!(&previous.event, ReducerEvent::ProviderTerminalDetailRecorded {
                        attempt_id: observed, terminal,
                    } if observed == attempt_id
                        && terminal.outcome() == crate::ModelAttemptOutcome::Incomplete)
            }) || !has_final_usage
            {
                return Err(mismatch());
            }
        }
        if let ReducerEvent::ProviderOutputObserved { attempt_id, .. } = &record.event {
            let terminal = index.checked_sub(1).and_then(|i| transaction.events.get(i));
            let transport = transaction.events.get(index + 1);
            let outcome = transaction.events.get(index + 2);
            if !terminal.is_some_and(|previous| {
                previous.turn_id == record.turn_id
                    && matches!(&previous.event, ReducerEvent::ProviderTerminalDetailRecorded {
                        attempt_id: previous_attempt, terminal,
                    } if previous_attempt == attempt_id
                        && terminal.outcome() != crate::ModelAttemptOutcome::Completed)
            }) || !transport.is_some_and(|next| {
                next.turn_id == record.turn_id
                    && matches!(&next.event, ReducerEvent::ProviderTransportEnded {
                        attempt_id: next_attempt,
                    } if next_attempt == attempt_id)
            }) || !outcome.is_some_and(|next| {
                next.turn_id == record.turn_id
                    && matches!(&next.event, ReducerEvent::ModelAttemptTerminalRecorded {
                        attempt_id: next_attempt, ..
                    } if next_attempt == attempt_id)
            }) {
                return Err(mismatch());
            }
        }
        if matches!(record.event, ReducerEvent::TurnInputAccepted { .. })
            && !transaction.events.get(index + 1).is_some_and(|next| {
                next.turn_id == record.turn_id
                    && matches!(next.event, ReducerEvent::ModelAttemptStarted { .. })
            })
        {
            return Err(mismatch());
        }
        if let ReducerEvent::LocalShellOutcomeCommitted { shell } = &record.event
            && shell.outcome == codepursuit_protocol::EffectOutcome::OutcomeUnknown
            && !transaction.events.get(index + 1).is_some_and(|next| {
                next.turn_id == record.turn_id
                    && matches!(next.event, ReducerEvent::RecoveryRequired)
            })
        {
            return Err(ReplayError::LocalShellLifecycleMismatch {
                turn_id: shell.turn_id.clone(),
            });
        }
    }
    let mut actual = transaction.ledger.iter();
    for record in &transaction.events {
        let expected = match &record.event {
            ReducerEvent::TurnStarted { .. } => {
                match actual.next() {
                    Some(SemanticLedgerEntry::UserInputAccepted { turn_id, .. })
                        if turn_id == &record.turn_id => {}
                    _ => return Err(mismatch()),
                }
                continue;
            }
            ReducerEvent::TurnInputAccepted { .. } => {
                match actual.next() {
                    Some(SemanticLedgerEntry::UserInputAccepted { turn_id, .. })
                        if turn_id == &record.turn_id => {}
                    _ => return Err(mismatch()),
                }
                continue;
            }
            ReducerEvent::ProviderResponseRejectionRecorded {
                attempt_id,
                rejection,
            } => Some(SemanticLedgerEntry::ProviderResponseRejectionRecorded {
                turn_id: record.turn_id.clone(),
                attempt_id: attempt_id.clone(),
                rejection: *rejection,
            }),
            ReducerEvent::ProviderOutputObserved {
                attempt_id,
                observation,
            } => Some(SemanticLedgerEntry::ProviderOutputObserved {
                turn_id: record.turn_id.clone(),
                attempt_id: attempt_id.clone(),
                observation: observation.metadata(),
            }),
            ReducerEvent::AssistantItemCommitted { attempt_id, item } => {
                Some(SemanticLedgerEntry::FinalAssistantItemCommitted {
                    turn_id: record.turn_id.clone(),
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: item.assistant_item_id().clone(),
                    text: item.text().to_owned(),
                    continuation: item.continuation().cloned(),
                })
            }
            ReducerEvent::ToolIntentRecorded {
                attempt_id,
                tool_call_id,
                intent,
            } => {
                let proposal = proposals
                    .get(&(attempt_id.clone(), tool_call_id.clone()))
                    .ok_or_else(mismatch)?;
                Some(SemanticLedgerEntry::CanonicalToolIntentRecorded {
                    turn_id: record.turn_id.clone(),
                    attempt_id: attempt_id.clone(),
                    tool_call_id: tool_call_id.clone(),
                    proposal: proposal.clone(),
                    intent: intent.clone(),
                })
            }
            ReducerEvent::HookIntentRecorded {
                attempt_id,
                tool_call_id,
                intent,
                ..
            } => Some(SemanticLedgerEntry::CanonicalToolIntentRecorded {
                turn_id: record.turn_id.clone(),
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                proposal: hook_intent_proposal(intent),
                intent: intent.clone(),
            }),
            ReducerEvent::ToolProposalRejected {
                attempt_id,
                tool_call_id,
                message,
            } => {
                let proposal = proposals
                    .get(&(attempt_id.clone(), tool_call_id.clone()))
                    .ok_or_else(mismatch)?;
                Some(SemanticLedgerEntry::ToolProposalRejected {
                    turn_id: record.turn_id.clone(),
                    attempt_id: attempt_id.clone(),
                    tool_call_id: tool_call_id.clone(),
                    proposal: proposal.clone(),
                    message: message.clone(),
                })
            }
            ReducerEvent::ToolApprovalResolved {
                attempt_id,
                tool_call_id,
                intent_digest,
                approval_id,
                decision,
                rejection_note,
            } => Some(SemanticLedgerEntry::ApprovalResolved {
                turn_id: record.turn_id.clone(),
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent_digest.clone(),
                approval_id: approval_id.clone(),
                decision: *decision,
                rejection_note: rejection_note.clone(),
            }),
            ReducerEvent::ToolOutcomeCommitted {
                attempt_id,
                tool_call_id,
                intent_digest,
                outcome,
            } => Some(SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                turn_id: record.turn_id.clone(),
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent_digest.clone(),
                outcome: outcome.clone(),
            }),
            ReducerEvent::ContextCompacted { summary } => {
                Some(SemanticLedgerEntry::ContextSummaryCommitted {
                    summary: summary.clone(),
                })
            }
            ReducerEvent::ReviewStarted { review } => Some(SemanticLedgerEntry::ReviewStarted {
                review: review.clone(),
            }),
            ReducerEvent::ReviewOutcomeCommitted { review } => {
                Some(SemanticLedgerEntry::ReviewOutcomeCommitted {
                    review: review.clone(),
                })
            }
            ReducerEvent::LocalShellStarted { shell } => {
                Some(SemanticLedgerEntry::LocalShellStarted {
                    shell: shell.clone(),
                })
            }
            ReducerEvent::LocalShellOutcomeCommitted { shell } => {
                Some(SemanticLedgerEntry::LocalShellOutcomeCommitted {
                    shell: shell.clone(),
                })
            }
            _ => None,
        };
        if let Some(expected) = expected
            && actual.next() != Some(&expected)
        {
            return Err(mismatch());
        }
    }
    if actual.next().is_some() {
        return Err(mismatch());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_protocol::TimestampSource;

    #[test]
    fn continuation_facts_require_their_source_transaction() {
        use crate::{
            ProviderContinuationCheckpoint, ProviderContinuationInput, ProviderContinuationOffer,
            ProviderTerminal, ProviderUsage, UsageFinality, UsageSource,
        };

        let turn_id = TurnId::new("continuation-turn").unwrap();
        let first = ModelAttemptId::new("continuation-first").unwrap();
        let next = ModelAttemptId::new("continuation-next").unwrap();
        let event = |sequence, event| {
            ExecutionEventRecord::new(
                EventId::new(format!("continuation-event-{sequence}")).unwrap(),
                SessionId::new("continuation-session").unwrap(),
                turn_id.clone(),
                EventSequence(sequence),
                EventTimestamp {
                    unix_milliseconds: 0,
                    source: TimestampSource::new("test").unwrap(),
                },
                event,
            )
        };
        let usage = ProviderUsage::new(
            UsageSource::ProviderReported,
            UsageFinality::Final,
            Some(3),
            Some(2),
            None,
            None,
            Some(5),
        )
        .unwrap();
        let mut offer_tx = ExecutionTransaction::new(
            CommandId::new("continuation-offer-command").unwrap(),
            Revision(0),
            Revision(1),
            vec![
                event(
                    1,
                    ReducerEvent::ProviderUsageRecorded {
                        attempt_id: first.clone(),
                        usage,
                    },
                ),
                event(
                    2,
                    ReducerEvent::ProviderTerminalDetailRecorded {
                        attempt_id: first.clone(),
                        terminal: ProviderTerminal::incomplete("CONTINUATION").unwrap(),
                    },
                ),
                event(
                    3,
                    ReducerEvent::ProviderTransportEnded {
                        attempt_id: first.clone(),
                    },
                ),
                event(
                    4,
                    ReducerEvent::ModelAttemptTerminalRecorded {
                        attempt_id: first.clone(),
                        outcome: crate::ModelAttemptOutcome::Incomplete,
                    },
                ),
                event(
                    5,
                    ReducerEvent::ProviderContinuationOffered {
                        attempt_id: first.clone(),
                        offer: ProviderContinuationOffer {
                            original_input: Some(
                                ProviderContinuationInput::new("input".to_owned()).unwrap(),
                            ),
                            checkpoint: ProviderContinuationCheckpoint::new(
                                "checkpoint".to_owned(),
                            )
                            .unwrap(),
                        },
                    },
                ),
            ],
            Vec::new(),
        );
        assert!(validate_semantic_ledger(&offer_tx, &HashMap::new()).is_ok());
        offer_tx.events.remove(0);
        assert!(validate_semantic_ledger(&offer_tx, &HashMap::new()).is_err());

        let mut selection_tx = ExecutionTransaction::new(
            CommandId::new("continuation-selection-command").unwrap(),
            Revision(1),
            Revision(2),
            vec![
                event(
                    6,
                    ReducerEvent::ModelAttemptStarted {
                        attempt_id: next.clone(),
                    },
                ),
                event(
                    7,
                    ReducerEvent::ProviderContinuationSelected {
                        attempt_id: next,
                        checkpoint_attempt_id: first,
                    },
                ),
            ],
            Vec::new(),
        );
        assert!(validate_semantic_ledger(&selection_tx, &HashMap::new()).is_ok());
        selection_tx.events.remove(0);
        assert!(validate_semantic_ledger(&selection_tx, &HashMap::new()).is_err());
    }

    #[test]
    fn observation_ledger_is_bound_to_the_same_terminal_transaction() {
        use crate::{ObservedAssistantItem, ProviderOutputObservation, ProviderTerminal};

        let turn_id = TurnId::new("observation-turn").unwrap();
        let attempt_id = ModelAttemptId::new("observation-attempt").unwrap();
        let observation = ProviderOutputObservation::new(
            vec![
                ObservedAssistantItem::new(AssistantItemId::new("item").unwrap(), "text", 4)
                    .unwrap(),
            ],
            0,
            0,
        )
        .unwrap();
        let event = |sequence, event| {
            ExecutionEventRecord::new(
                EventId::new(format!("observation-event-{sequence}")).unwrap(),
                SessionId::new("observation-session").unwrap(),
                turn_id.clone(),
                EventSequence(sequence),
                EventTimestamp {
                    unix_milliseconds: 0,
                    source: TimestampSource::new("test").unwrap(),
                },
                event,
            )
        };
        let mut transaction = ExecutionTransaction::new(
            CommandId::new("observation-command").unwrap(),
            Revision(0),
            Revision(1),
            vec![
                event(
                    1,
                    ReducerEvent::ProviderTerminalDetailRecorded {
                        attempt_id: attempt_id.clone(),
                        terminal: ProviderTerminal::abnormal_eof(),
                    },
                ),
                event(
                    2,
                    ReducerEvent::ProviderOutputObserved {
                        attempt_id: attempt_id.clone(),
                        observation: observation.clone(),
                    },
                ),
                event(
                    3,
                    ReducerEvent::ProviderTransportEnded {
                        attempt_id: attempt_id.clone(),
                    },
                ),
                event(
                    4,
                    ReducerEvent::ModelAttemptTerminalRecorded {
                        attempt_id: attempt_id.clone(),
                        outcome: crate::ModelAttemptOutcome::OutcomeUnknown,
                    },
                ),
            ],
            vec![SemanticLedgerEntry::ProviderOutputObserved {
                turn_id: turn_id.clone(),
                attempt_id: attempt_id.clone(),
                observation: observation.metadata(),
            }],
        );
        let proposals = HashMap::new();
        assert!(validate_semantic_ledger(&transaction, &proposals).is_ok());
        transaction.ledger.clear();
        assert!(matches!(
            validate_semantic_ledger(&transaction, &proposals),
            Err(ReplayError::LedgerEventMismatch { .. })
        ));
        transaction
            .ledger
            .push(SemanticLedgerEntry::ProviderOutputObserved {
                turn_id,
                attempt_id,
                observation: observation.metadata(),
            });
        transaction.events.remove(0);
        assert!(matches!(
            validate_semantic_ledger(&transaction, &proposals),
            Err(ReplayError::LedgerEventMismatch { .. })
        ));
    }

    #[test]
    fn response_rejection_ledger_matches_its_recorded_event() {
        let turn_id = TurnId::new("rejected-turn").unwrap();
        let attempt_id = ModelAttemptId::new("rejected-attempt").unwrap();
        let rejection = ResponseRejection::ReplayCapacityExceeded {
            actual_bytes: 262_699,
            limit_bytes: 262_144,
        };
        let event = ExecutionEventRecord::new(
            EventId::new("rejection-event").unwrap(),
            SessionId::new("rejection-session").unwrap(),
            turn_id.clone(),
            EventSequence(0),
            EventTimestamp {
                unix_milliseconds: 0,
                source: TimestampSource::new("test").unwrap(),
            },
            ReducerEvent::ProviderResponseRejectionRecorded {
                attempt_id: attempt_id.clone(),
                rejection,
            },
        );
        let fact = SemanticLedgerEntry::ProviderResponseRejectionRecorded {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            rejection,
        };
        let mut transaction = ExecutionTransaction::new(
            CommandId::new("rejection-command").unwrap(),
            Revision(0),
            Revision(1),
            vec![event],
            vec![fact],
        );
        let proposals = HashMap::new();
        assert!(validate_semantic_ledger(&transaction, &proposals).is_ok());
        for wrong_ledger in [
            Vec::new(),
            vec![SemanticLedgerEntry::ProviderResponseRejectionRecorded {
                turn_id: TurnId::new("different-turn").unwrap(),
                attempt_id: attempt_id.clone(),
                rejection,
            }],
            vec![SemanticLedgerEntry::ProviderResponseRejectionRecorded {
                turn_id: turn_id.clone(),
                attempt_id: ModelAttemptId::new("different-attempt").unwrap(),
                rejection,
            }],
            vec![SemanticLedgerEntry::ProviderResponseRejectionRecorded {
                turn_id: turn_id.clone(),
                attempt_id: attempt_id.clone(),
                rejection: ResponseRejection::ReplayCapacityExceeded {
                    actual_bytes: 262_700,
                    limit_bytes: 262_144,
                },
            }],
        ] {
            transaction.ledger = wrong_ledger;
            assert!(matches!(
                validate_semantic_ledger(&transaction, &proposals),
                Err(ReplayError::LedgerEventMismatch { .. })
            ));
        }
    }
}
