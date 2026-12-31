use codepursuit_core::{
    AuthorizationDecision, EffectRecovery, JournalCommit, PlannedEffect, ProviderTerminal,
    Reduction, RuntimeDriver, RuntimeJournal, RuntimePortError, SemanticLedgerEntry, SessionState,
    TurnTerminalState,
};
use codepursuit_protocol::{
    ApprovalDecision, AssistantItemId, CommandId, DURABLE_EVENT_SCHEMA_VERSION, EffectId,
    EffectOutcome, ModelAttemptId, Revision, SessionId, TimestampSource, ToolCallId, TurnId,
};
use codepursuit_testkit::{
    DeterministicClock, DeterministicIds, FakeEffectExecutor, FakeEffectStep, FakeJournal,
    FakeToolPlanner, FixtureProvider, FixtureProviderEvent, FixtureProviderExchange,
    FixtureProviderRequest, RecordingAuthorizer, ScriptedApproval,
};

macro_rules! id {
    ($kind:ident, $value:literal) => {
        $kind::new($value).unwrap()
    };
}

#[derive(Debug, Clone)]
struct Boundary {
    records: Vec<codepursuit_core::ExecutionTransaction>,
    projection: SessionState,
    ledger: Vec<SemanticLedgerEntry>,
}

struct TracingJournal {
    inner: FakeJournal,
    boundaries: Vec<Boundary>,
}

impl TracingJournal {
    fn new(initial: SessionState) -> Self {
        Self {
            inner: FakeJournal::new(
                initial,
                DeterministicClock::new(10_000, 1, id!(TimestampSource, "replay-live-clock"))
                    .unwrap(),
                DeterministicIds::new("replay-live-journal").unwrap(),
            ),
            boundaries: Vec::new(),
        }
    }
}

impl RuntimeJournal for TracingJournal {
    fn projection(&self) -> &SessionState {
        self.inner.projection()
    }

    fn ledger(&self) -> &[SemanticLedgerEntry] {
        self.inner.ledger()
    }

    fn commit(
        &mut self,
        command_id: CommandId,
        expected_revision: Revision,
        reduction: Reduction,
        ledger_delta: Vec<SemanticLedgerEntry>,
    ) -> Result<JournalCommit, RuntimePortError> {
        let outcome = RuntimeJournal::commit(
            &mut self.inner,
            command_id,
            expected_revision,
            reduction,
            ledger_delta,
        )?;
        if outcome == JournalCommit::Committed {
            self.boundaries.push(Boundary {
                records: self.inner.records().to_vec(),
                projection: self.inner.projection().clone(),
                ledger: self.inner.ledger().to_vec(),
            });
        }
        Ok(outcome)
    }
}

fn typed_id<T>(
    value: String,
    constructor: impl FnOnce(String) -> Result<T, codepursuit_protocol::InvalidIdentifier>,
) -> T {
    constructor(value).unwrap()
}

fn happy_path_with_effects(prefix: &str, effect_count: usize) -> (SessionState, TracingJournal) {
    assert!(effect_count > 0);
    let initial = SessionState::new(typed_id(format!("{prefix}-session"), SessionId::new));
    let attempt_1 = typed_id(format!("{prefix}-attempt-1"), ModelAttemptId::new);
    let attempt_2 = typed_id(format!("{prefix}-attempt-2"), ModelAttemptId::new);
    let tool_call_id = typed_id(format!("{prefix}-call"), ToolCallId::new);
    let assistant_item_id = typed_id(format!("{prefix}-assistant"), AssistantItemId::new);
    let effects: Vec<PlannedEffect> = (1..=effect_count)
        .map(|ordinal| {
            PlannedEffect::new(
                typed_id(format!("{prefix}-effect-{ordinal}"), EffectId::new),
                EffectRecovery::ManualRecovery,
            )
        })
        .collect();
    let mut provider = FixtureProvider::new(vec![
        FixtureProviderExchange {
            expected_request: FixtureProviderRequest::Start {
                attempt_id: attempt_1.clone(),
            },
            events: vec![
                FixtureProviderEvent::ToolCallStarted {
                    attempt_id: attempt_1.clone(),
                    tool_call_id: tool_call_id.clone(),
                    name: "read_file".to_owned(),
                },
                FixtureProviderEvent::ToolArgumentsDelta {
                    attempt_id: attempt_1.clone(),
                    tool_call_id: tool_call_id.clone(),
                    fragment: "{\"path\":\"README.md\"}".to_owned(),
                },
                FixtureProviderEvent::ToolCallFinalized {
                    attempt_id: attempt_1.clone(),
                    tool_call_id: tool_call_id.clone(),
                    arguments: "{\"path\":\"README.md\"}".to_owned(),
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
                    terminal: ProviderTerminal::completed(),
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
                    terminal: ProviderTerminal::completed(),
                },
            ],
        },
    ]);
    let mut planner = FakeToolPlanner::ordered(
        "read_file",
        "{\"path\":\"README.md\"}",
        vec!["workspace:README.md".to_owned()],
        Vec::new(),
        effects.clone(),
    );
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut executor = FakeEffectExecutor::scripted(
        effects
            .iter()
            .map(|_| FakeEffectStep::returned(EffectOutcome::Applied, "not durable"))
            .collect(),
    );
    let mut runtime_ids = DeterministicIds::new(prefix).unwrap();
    let mut journal = TracingJournal::new(initial.clone());

    assert_eq!(
        RuntimeDriver::default()
            .run_turn(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut runtime_ids,
                typed_id(format!("{prefix}-turn"), TurnId::new),
                "read README",
            )
            .unwrap(),
        TurnTerminalState::Committed
    );
    (initial, journal)
}

fn happy_path() -> (SessionState, TracingJournal) {
    happy_path_with_effects("replay", 1)
}

fn fresh_journal(
    initial: SessionState,
    records: Vec<codepursuit_core::ExecutionTransaction>,
    prefix: &str,
) -> FakeJournal {
    FakeJournal::from_durable_records(
        initial,
        records,
        DeterministicClock::new(
            20_000,
            1,
            TimestampSource::new(format!("{prefix}-clock")).unwrap(),
        )
        .unwrap(),
        DeterministicIds::new(format!("{prefix}-journal")).unwrap(),
    )
    .unwrap()
}

#[test]
fn every_durable_transaction_prefix_reopens_to_the_live_semantic_snapshot() {
    let (initial, live) = happy_path();
    assert_eq!(live.boundaries.len(), 15);

    for (index, boundary) in live.boundaries.iter().enumerate() {
        let reopened = fresh_journal(
            initial.clone(),
            boundary.records.clone(),
            &format!("prefix-{index}"),
        );
        assert_eq!(reopened.records(), boundary.records);
        assert_eq!(reopened.projection(), &boundary.projection);
        assert_eq!(reopened.ledger(), boundary.ledger);

        let before = reopened.clone();
        let first = reopened.replay().unwrap();
        let second = reopened.replay().unwrap();
        assert_eq!(first, second);
        assert_eq!(reopened, before);
    }
}

#[test]
fn every_ordered_effect_transaction_prefix_reopens_to_the_live_semantic_snapshot() {
    let (initial, live) = happy_path_with_effects("multi-replay", 3);
    assert_eq!(live.boundaries.len(), 21);

    for (index, boundary) in live.boundaries.iter().enumerate() {
        let reopened = fresh_journal(
            initial.clone(),
            boundary.records.clone(),
            &format!("multi-prefix-{index}"),
        );
        assert_eq!(reopened.records(), boundary.records);
        assert_eq!(reopened.projection(), &boundary.projection);
        assert_eq!(reopened.ledger(), boundary.ledger);

        let before = reopened.clone();
        let first = reopened.replay().unwrap();
        let second = reopened.replay().unwrap();
        assert_eq!(first, second);
        assert_eq!(reopened, before);
    }
    assert!(live.inner.records().iter().any(|transaction| {
        transaction.events().iter().any(|record| {
            record
                .durable_event_envelope()
                .is_some_and(|envelope| envelope.schema_version == DURABLE_EVENT_SCHEMA_VERSION)
        })
    }));
}

#[test]
fn turn_commit_started_restart_emits_one_terminal_and_second_recovery_is_a_noop() {
    let (initial, live) = happy_path();
    let boundary = live
        .boundaries
        .iter()
        .find(|boundary| {
            matches!(
                boundary
                    .records
                    .last()
                    .unwrap()
                    .events()
                    .last()
                    .unwrap()
                    .event(),
                codepursuit_core::ReducerEvent::TurnCommitStarted
            )
        })
        .unwrap();
    let mut journal = fresh_journal(initial, boundary.records.clone(), "commit-recovery");
    let mut provider = FixtureProvider::new(Vec::new());
    let mut planner = FakeToolPlanner::single(
        "unused",
        "{}",
        Vec::new(),
        Vec::new(),
        id!(EffectId, "unused-effect"),
        EffectRecovery::ManualRecovery,
    );
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Denied);
    let mut approval = ScriptedApproval::new(ApprovalDecision::Deny);
    let mut executor = FakeEffectExecutor::single(EffectOutcome::Failed, "unused");
    let mut ids = DeterministicIds::new("commit-recovery-runtime").unwrap();

    assert_eq!(
        RuntimeDriver::default()
            .recover_turn(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut ids,
            )
            .unwrap(),
        TurnTerminalState::Committed
    );
    assert_eq!(journal.records().len(), boundary.records.len() + 1);
    assert!(matches!(
        journal.records().last().unwrap().events()[0].event(),
        codepursuit_core::ReducerEvent::TurnCommitted
    ));
    assert!(provider.transcript().is_empty());
    assert_eq!(planner.call_count(), 0);
    assert!(authorizer.observed().is_empty());
    assert!(approval.observed().is_empty());
    assert_eq!(executor.call_count(), 0);

    let once = journal.clone();
    let mut second_ids = DeterministicIds::new("commit-recovery-again").unwrap();
    assert_eq!(
        RuntimeDriver::default()
            .recover_turn(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut second_ids,
            )
            .unwrap(),
        TurnTerminalState::Committed
    );
    assert_eq!(journal, once);
}
