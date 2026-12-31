use crate::{ClockError, DeterministicClock, DeterministicIds, IdError};
use codepursuit_core::{
    ExecutionEventRecord, ExecutionTransaction, JournalCommit, Reduction, ReplayError,
    ReplayedRuntimeState, RuntimeJournal, RuntimePortError, SemanticLedgerEntry, SessionState,
    replay_records,
};
use codepursuit_protocol::{CommandId, EventSequence, Revision, TurnId};
use std::error::Error;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalFailpoint {
    BeforePublish,
    BeforeToolIntentPublish,
    BeforeToolAuthorizationPublish,
    BeforeToolApprovalResolutionPublish,
    BeforeEffectPreparePublish,
    BeforeEffectStartPublish,
    AfterEffectStartPublish,
    BeforeEffectOutcomePublish,
    BeforeToolOutcomePublish,
    BeforeProviderTransportPublish,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FakeJournalError {
    InjectedFailure(JournalFailpoint),
    RevisionConflict {
        expected: Revision,
        actual: Revision,
    },
    CommandIdConflict {
        command_id: CommandId,
    },
    EventWithoutTurn,
    SequenceExhausted,
    Clock(ClockError),
    Id(IdError),
    Replay(ReplayError),
}

impl fmt::Display for FakeJournalError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InjectedFailure(failpoint) => {
                write!(formatter, "injected journal failure at {failpoint:?}")
            }
            Self::RevisionConflict { expected, actual } => write!(
                formatter,
                "journal revision conflict: expected {}, got {}",
                expected.0, actual.0
            ),
            Self::CommandIdConflict { command_id } => write!(
                formatter,
                "command ID {} was already committed with different content",
                command_id.as_str()
            ),
            Self::EventWithoutTurn => write!(formatter, "recovery event has no turn identity"),
            Self::SequenceExhausted => write!(formatter, "journal event sequence is exhausted"),
            Self::Clock(error) => write!(formatter, "journal clock failed: {error}"),
            Self::Id(error) => write!(formatter, "journal ID generation failed: {error}"),
            Self::Replay(error) => write!(formatter, "journal replay failed: {error}"),
        }
    }
}

impl Error for FakeJournalError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Clock(error) => Some(error),
            Self::Id(error) => Some(error),
            Self::Replay(error) => Some(error),
            _ => None,
        }
    }
}

impl From<ClockError> for FakeJournalError {
    fn from(error: ClockError) -> Self {
        Self::Clock(error)
    }
}

impl From<IdError> for FakeJournalError {
    fn from(error: IdError) -> Self {
        Self::Id(error)
    }
}

impl From<ReplayError> for FakeJournalError {
    fn from(error: ReplayError) -> Self {
        Self::Replay(error)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeJournal {
    initial: SessionState,
    projection: SessionState,
    records: Vec<ExecutionTransaction>,
    ledger: Vec<SemanticLedgerEntry>,
    clock: DeterministicClock,
    ids: DeterministicIds,
    failpoint: Option<JournalFailpoint>,
}

impl FakeJournal {
    pub fn new(initial: SessionState, clock: DeterministicClock, ids: DeterministicIds) -> Self {
        Self {
            projection: initial.clone(),
            initial,
            records: Vec::new(),
            ledger: Vec::new(),
            clock,
            ids,
            failpoint: None,
        }
    }

    pub fn from_durable_records(
        initial: SessionState,
        records: Vec<ExecutionTransaction>,
        clock: DeterministicClock,
        ids: DeterministicIds,
    ) -> Result<Self, FakeJournalError> {
        let replayed = replay_records(&initial, &records)?;
        Ok(Self {
            initial,
            projection: replayed.projection,
            records,
            ledger: replayed.ledger,
            clock,
            ids,
            failpoint: None,
        })
    }

    pub fn projection(&self) -> &SessionState {
        &self.projection
    }

    pub fn records(&self) -> &[ExecutionTransaction] {
        &self.records
    }

    pub fn ledger(&self) -> &[SemanticLedgerEntry] {
        &self.ledger
    }

    pub fn arm_failpoint(&mut self, failpoint: JournalFailpoint) {
        self.failpoint = Some(failpoint);
    }

    pub fn replay(&self) -> Result<ReplayedRuntimeState, ReplayError> {
        replay_records(&self.initial, &self.records)
    }

    pub fn commit(
        &mut self,
        command_id: CommandId,
        expected_revision: Revision,
        reduction: Reduction,
        ledger_delta: Vec<SemanticLedgerEntry>,
    ) -> Result<JournalCommit, FakeJournalError> {
        if let Some((index, existing)) = self
            .records
            .iter()
            .enumerate()
            .find(|(_, record)| record.command_id() == &command_id)
        {
            if Self::matches_existing(existing, expected_revision, &reduction, &ledger_delta) {
                let committed = replay_records(&self.initial, &self.records[..=index])?;
                if committed.projection == *reduction.state() {
                    return Ok(JournalCommit::AlreadyCommitted);
                }
            }
            return Err(FakeJournalError::CommandIdConflict { command_id });
        }

        if expected_revision != self.projection.revision() {
            return Err(FakeJournalError::RevisionConflict {
                expected: expected_revision,
                actual: self.projection.revision(),
            });
        }
        let next_revision = reduction.state().revision();

        let mut staged_clock = self.clock.clone();
        let mut staged_ids = self.ids.clone();
        let mut staged_events = Vec::with_capacity(reduction.events().len());
        let mut next_sequence = self
            .records
            .iter()
            .rev()
            .find_map(|record| record.events().last())
            .map_or(Ok(1), |event| {
                event
                    .sequence()
                    .0
                    .checked_add(1)
                    .ok_or(FakeJournalError::SequenceExhausted)
            })?;
        let mut current_turn = self.projection.current_turn().map(|turn| turn.id().clone());

        for event in reduction.events() {
            if let codepursuit_core::ReducerEvent::TurnStarted { turn_id } = event {
                current_turn = Some(turn_id.clone());
            }
            let turn_id: TurnId = current_turn
                .clone()
                .ok_or(FakeJournalError::EventWithoutTurn)?;
            let sequence = EventSequence(next_sequence);
            next_sequence = next_sequence
                .checked_add(1)
                .ok_or(FakeJournalError::SequenceExhausted)?;
            staged_events.push(ExecutionEventRecord::new(
                staged_ids.next_event_id()?,
                self.projection.session_id().clone(),
                turn_id,
                sequence,
                staged_clock.next_timestamp()?,
                event.clone(),
            ));
        }

        let transaction = ExecutionTransaction::new(
            command_id,
            expected_revision,
            next_revision,
            staged_events,
            ledger_delta,
        );

        let injected = match self.failpoint {
            Some(JournalFailpoint::BeforePublish) => Some(JournalFailpoint::BeforePublish),
            Some(JournalFailpoint::BeforeToolIntentPublish)
                if reduction.events().iter().any(|event| {
                    matches!(
                        event,
                        codepursuit_core::ReducerEvent::ToolIntentRecorded { .. }
                    )
                }) =>
            {
                Some(JournalFailpoint::BeforeToolIntentPublish)
            }
            Some(JournalFailpoint::BeforeToolAuthorizationPublish)
                if reduction.events().iter().any(|event| {
                    matches!(
                        event,
                        codepursuit_core::ReducerEvent::ToolAuthorizationResolved { .. }
                    )
                }) =>
            {
                Some(JournalFailpoint::BeforeToolAuthorizationPublish)
            }
            Some(JournalFailpoint::BeforeToolApprovalResolutionPublish)
                if reduction.events().iter().any(|event| {
                    matches!(
                        event,
                        codepursuit_core::ReducerEvent::ToolApprovalResolved { .. }
                    )
                }) =>
            {
                Some(JournalFailpoint::BeforeToolApprovalResolutionPublish)
            }
            Some(JournalFailpoint::BeforeEffectPreparePublish)
                if reduction.events().iter().any(|event| {
                    matches!(
                        event,
                        codepursuit_core::ReducerEvent::ToolEffectPrepared { .. }
                    )
                }) =>
            {
                Some(JournalFailpoint::BeforeEffectPreparePublish)
            }
            Some(JournalFailpoint::BeforeEffectStartPublish)
                if reduction.events().iter().any(|event| {
                    matches!(
                        event,
                        codepursuit_core::ReducerEvent::ToolEffectExecutionStarted { .. }
                    )
                }) =>
            {
                Some(JournalFailpoint::BeforeEffectStartPublish)
            }
            Some(JournalFailpoint::BeforeProviderTransportPublish)
                if reduction.events().iter().any(|event| {
                    matches!(
                        event,
                        codepursuit_core::ReducerEvent::ProviderTransportEnded { .. }
                    )
                }) =>
            {
                Some(JournalFailpoint::BeforeProviderTransportPublish)
            }
            Some(JournalFailpoint::BeforeEffectOutcomePublish)
                if reduction.events().iter().any(|event| {
                    matches!(
                        event,
                        codepursuit_core::ReducerEvent::ToolEffectOutcomeRecorded { .. }
                    )
                }) =>
            {
                Some(JournalFailpoint::BeforeEffectOutcomePublish)
            }
            Some(JournalFailpoint::BeforeToolOutcomePublish)
                if reduction.events().iter().any(|event| {
                    matches!(
                        event,
                        codepursuit_core::ReducerEvent::ToolOutcomeCommitted { .. }
                    )
                }) =>
            {
                Some(JournalFailpoint::BeforeToolOutcomePublish)
            }
            _ => None,
        };
        if let Some(failpoint) = injected {
            self.failpoint = None;
            return Err(FakeJournalError::InjectedFailure(failpoint));
        }

        let fail_after_publish = self.failpoint == Some(JournalFailpoint::AfterEffectStartPublish)
            && reduction.events().iter().any(|event| {
                matches!(
                    event,
                    codepursuit_core::ReducerEvent::ToolEffectExecutionStarted { .. }
                )
            });

        let next_projection = reduction.into_state();
        self.ledger.extend(transaction.ledger().iter().cloned());
        self.records.push(transaction);
        self.projection = next_projection;
        self.clock = staged_clock;
        self.ids = staged_ids;
        if fail_after_publish {
            self.failpoint = None;
            return Err(FakeJournalError::InjectedFailure(
                JournalFailpoint::AfterEffectStartPublish,
            ));
        }
        Ok(JournalCommit::Committed)
    }

    fn matches_existing(
        existing: &ExecutionTransaction,
        expected_revision: Revision,
        reduction: &Reduction,
        ledger_delta: &[SemanticLedgerEntry],
    ) -> bool {
        existing.base_revision() == expected_revision
            && existing.next_revision() == reduction.state().revision()
            && existing.ledger() == ledger_delta
            && existing.events().len() == reduction.events().len()
            && existing
                .events()
                .iter()
                .map(ExecutionEventRecord::event)
                .eq(reduction.events().iter())
    }
}

impl RuntimeJournal for FakeJournal {
    fn projection(&self) -> &SessionState {
        self.projection()
    }

    fn ledger(&self) -> &[SemanticLedgerEntry] {
        self.ledger()
    }

    fn commit(
        &mut self,
        command_id: CommandId,
        expected_revision: Revision,
        reduction: Reduction,
        ledger_delta: Vec<SemanticLedgerEntry>,
    ) -> Result<JournalCommit, RuntimePortError> {
        FakeJournal::commit(self, command_id, expected_revision, reduction, ledger_delta)
            .map_err(|error| RuntimePortError::new(error.to_string()))
    }
}
