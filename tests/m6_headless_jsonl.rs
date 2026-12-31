use codepursuit::{
    BuiltinToolPolicy, CancellableProviderPort, DispatchCancellation, INTERFACE_PROTOCOL_V1,
    InterfaceEnvelope, InterfaceQuery, ItemSelector, Product, ProductConfig, RuntimeCommand,
    SessionApproval, SessionRuntime, WORKSPACE_MOVE_OPERATION, WORKSPACE_PATCH_OPERATION,
    WORKSPACE_WRITE_OPERATION, WorkspaceInstructionPolicy, encode_command_jsonl,
    encode_query_jsonl, serve_headless,
};
use codepursuit_core::{
    AccountProfileIdentity, ExpectedWorkspaceBaseV1, IntentDigest, ProviderApiSurfaceV1,
    ProviderCancellationOutcome, ProviderEndpointV1, ProviderKind, ProviderModelIdentity,
    ProviderPort, ProviderRequest, ProviderTargetV1, ProviderTerminal,
    ProviderTransportOptionsFingerprint, RuntimePortError, RuntimePortErrorKind, TurnLifecycle,
    TurnTerminalState, WorkspaceRelativePathV1,
};
use codepursuit_platform::{ManagedWorkspace, ProcessCancellation, WorkspaceLineWindow};
use codepursuit_protocol::{
    ApprovalId, AssistantItemId, CommandId, EventSequence, ModelAttemptId, Revision, SessionId,
    ToolCallId, TurnId, WorkspaceId,
};
use codepursuit_storage::{SessionDescriptor, SqliteRuntimeJournal};
use codepursuit_testkit::{
    FixtureProvider, FixtureProviderEvent, FixtureProviderExchange, FixtureProviderRequest,
};
use std::io::{BufReader, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-m6-headless-jsonl-{}-{}",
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

struct FlushRecordingWriter {
    bytes: Vec<u8>,
    flushed: Arc<AtomicBool>,
}

impl FlushRecordingWriter {
    fn new(flushed: Arc<AtomicBool>) -> Self {
        Self {
            bytes: Vec::new(),
            flushed,
        }
    }
}

impl Write for FlushRecordingWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.bytes.extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.flushed.store(true, Ordering::SeqCst);
        Ok(())
    }
}

struct DisconnectAfterAckWriter {
    bytes: Vec<u8>,
    ack_flushed: Arc<AtomicBool>,
}

impl Write for DisconnectAfterAckWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        if self.ack_flushed.load(Ordering::SeqCst) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "client disconnected after the acknowledgement",
            ));
        }
        self.bytes.extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.ack_flushed.store(true, Ordering::SeqCst);
        Ok(())
    }
}

#[derive(Clone, Default)]
struct TestCancellation(Arc<AtomicBool>);

impl DispatchCancellation for TestCancellation {
    fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

struct FlushAwareFixtureProvider {
    fixture: FixtureProvider,
    output_flushed: Arc<AtomicBool>,
    sent: bool,
}

impl FlushAwareFixtureProvider {
    fn new(exchange: FixtureProviderExchange, output_flushed: Arc<AtomicBool>) -> Self {
        Self {
            fixture: FixtureProvider::new(vec![exchange]),
            output_flushed,
            sent: false,
        }
    }
}

impl ProviderPort for FlushAwareFixtureProvider {
    fn send(
        &mut self,
        request: ProviderRequest,
    ) -> Result<Vec<FixtureProviderEvent>, RuntimePortError> {
        assert!(
            self.output_flushed.load(Ordering::SeqCst),
            "ACK was not flushed before Provider send"
        );
        self.sent = true;
        ProviderPort::send(&mut self.fixture, request)
    }

    fn cancel(
        &mut self,
        attempt_id: &ModelAttemptId,
    ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
        ProviderPort::cancel(&mut self.fixture, attempt_id)
    }
}

impl CancellableProviderPort for FlushAwareFixtureProvider {
    type Cancellation = TestCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        TestCancellation::default()
    }
}

struct ChannelReader {
    receiver: mpsc::Receiver<Vec<u8>>,
    eof: mpsc::Sender<()>,
    current: Vec<u8>,
    offset: usize,
}

impl ChannelReader {
    fn new(receiver: mpsc::Receiver<Vec<u8>>, eof: mpsc::Sender<()>) -> Self {
        Self {
            receiver,
            eof,
            current: Vec::new(),
            offset: 0,
        }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        while self.offset == self.current.len() {
            match self.receiver.recv() {
                Ok(bytes) => {
                    self.current = bytes;
                    self.offset = 0;
                }
                Err(_) => {
                    let _ = self.eof.send(());
                    return Ok(0);
                }
            }
        }
        let count = output.len().min(self.current.len() - self.offset);
        output[..count].copy_from_slice(&self.current[self.offset..self.offset + count]);
        self.offset += count;
        Ok(count)
    }
}

#[derive(Default)]
struct FlushedCommands(Mutex<Vec<String>>);

impl FlushedCommands {
    fn contains(&self, command_id: &str) -> bool {
        self.0
            .lock()
            .unwrap()
            .iter()
            .any(|flushed| flushed == command_id)
    }
}

struct ChannelWriter {
    bytes: Vec<u8>,
    envelopes: mpsc::Sender<InterfaceEnvelope>,
    pending_acknowledgements: Vec<String>,
    flushed_commands: Arc<FlushedCommands>,
}

impl ChannelWriter {
    fn new(
        envelopes: mpsc::Sender<InterfaceEnvelope>,
        flushed_commands: Arc<FlushedCommands>,
    ) -> Self {
        Self {
            bytes: Vec::new(),
            envelopes,
            pending_acknowledgements: Vec::new(),
            flushed_commands,
        }
    }

    fn forward_complete_lines(&mut self) {
        while let Some(end) = self.bytes.iter().position(|byte| *byte == b'\n') {
            let line = self.bytes.drain(..=end).collect::<Vec<_>>();
            let envelope: InterfaceEnvelope = serde_json::from_slice(&line).unwrap();
            if envelope.kind == "command.ack"
                && let Some(command_id) = envelope.payload["command_id"].as_str()
            {
                self.pending_acknowledgements.push(command_id.to_owned());
            }
            self.envelopes.send(envelope).unwrap();
        }
    }
}

impl Write for ChannelWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.bytes.extend_from_slice(buffer);
        self.forward_complete_lines();
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.flushed_commands
            .0
            .lock()
            .unwrap()
            .append(&mut self.pending_acknowledgements);
        Ok(())
    }
}

#[derive(Default)]
struct DispatchGate {
    cancelled: bool,
    released: bool,
}

struct BlockingProviderState {
    database: PathBuf,
    session_id: SessionId,
    start_command_id: String,
    interrupt_command_id: String,
    flushed_commands: Arc<FlushedCommands>,
    gate: Mutex<DispatchGate>,
    changed: Condvar,
    cancellation_observed: AtomicBool,
    interrupt_was_durable: AtomicBool,
    interrupt_ack_was_flushed: AtomicBool,
}

impl BlockingProviderState {
    fn release(&self) {
        self.gate.lock().unwrap().released = true;
        self.changed.notify_all();
    }

    fn was_cancelled(&self) -> bool {
        self.gate.lock().unwrap().cancelled
    }
}

struct ReleaseOnDrop(Arc<BlockingProviderState>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}

#[derive(Clone)]
struct BlockingCancellation(Arc<BlockingProviderState>);

impl DispatchCancellation for BlockingCancellation {
    fn cancel(&self) {
        let interrupt_was_durable =
            SqliteRuntimeJournal::open(&self.0.database, self.0.session_id.clone())
                .ok()
                .is_some_and(|journal| {
                    journal
                        .projection()
                        .current_turn()
                        .is_some_and(|turn| turn.lifecycle() == TurnLifecycle::Interrupting)
                });
        self.0
            .interrupt_was_durable
            .store(interrupt_was_durable, Ordering::SeqCst);
        self.0.interrupt_ack_was_flushed.store(
            self.0
                .flushed_commands
                .contains(&self.0.interrupt_command_id),
            Ordering::SeqCst,
        );
        self.0.gate.lock().unwrap().cancelled = true;
        self.0.changed.notify_all();
    }
}

struct BlockingProvider {
    expected_attempt_id: ModelAttemptId,
    state: Arc<BlockingProviderState>,
    started: mpsc::SyncSender<()>,
}

impl ProviderPort for BlockingProvider {
    fn send(
        &mut self,
        request: ProviderRequest,
    ) -> Result<Vec<FixtureProviderEvent>, RuntimePortError> {
        assert!(
            self.state
                .flushed_commands
                .contains(&self.state.start_command_id),
            "Start ACK was not flushed before Provider send"
        );
        let attempt_id = request.attempt_id().clone();
        assert_eq!(attempt_id, self.expected_attempt_id);
        self.started.send(()).unwrap();
        let mut gate = self.state.gate.lock().unwrap();
        while !gate.cancelled && !gate.released {
            gate = self.state.changed.wait(gate).unwrap();
        }
        if gate.cancelled {
            self.state
                .cancellation_observed
                .store(true, Ordering::SeqCst);
            return Err(RuntimePortError::with_kind(
                RuntimePortErrorKind::ProviderDispatchOutcomeUnknown,
                "local transport aborted with Provider outcome unknown",
            ));
        }
        drop(gate);
        Ok(final_exchange(&attempt_id).events)
    }

    fn cancel(
        &mut self,
        _attempt_id: &ModelAttemptId,
    ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
        Ok(ProviderCancellationOutcome::OutcomeUnknown)
    }
}

impl CancellableProviderPort for BlockingProvider {
    type Cancellation = BlockingCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        BlockingCancellation(Arc::clone(&self.state))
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

fn final_exchange(attempt_id: &ModelAttemptId) -> FixtureProviderExchange {
    final_exchange_with_text(
        attempt_id,
        AssistantItemId::new("headless-assistant").unwrap(),
        "headless complete",
    )
}

fn final_exchange_with_text(
    attempt_id: &ModelAttemptId,
    assistant_item_id: AssistantItemId,
    text: &str,
) -> FixtureProviderExchange {
    FixtureProviderExchange {
        expected_request: FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        events: vec![
            FixtureProviderEvent::AssistantItemStarted {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
            },
            FixtureProviderEvent::AssistantTextDelta {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
                fragment: text.to_owned(),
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

fn managed_write_exchange(
    attempt_id: &ModelAttemptId,
    tool_call_id: &ToolCallId,
) -> FixtureProviderExchange {
    let arguments = serde_json::json!({
        "schema_version": 1,
        "path": "preview.txt",
        "content": "proposed text\n",
    })
    .to_string();
    managed_tool_exchange(
        attempt_id,
        tool_call_id,
        WORKSPACE_WRITE_OPERATION,
        arguments,
    )
}

fn managed_tool_exchange(
    attempt_id: &ModelAttemptId,
    tool_call_id: &ToolCallId,
    operation: &str,
    arguments: String,
) -> FixtureProviderExchange {
    FixtureProviderExchange {
        expected_request: FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        events: vec![
            FixtureProviderEvent::ToolCallStarted {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                name: operation.to_owned(),
            },
            FixtureProviderEvent::ToolArgumentsDelta {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                fragment: arguments.clone(),
            },
            FixtureProviderEvent::ToolCallFinalized {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                arguments,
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

fn envelopes(bytes: &[u8]) -> Vec<InterfaceEnvelope> {
    std::str::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn run<P: CancellableProviderPort>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    input: String,
) -> Vec<InterfaceEnvelope> {
    run_with_flush(runtime, provider, input, Arc::new(AtomicBool::new(false)))
}

fn run_with_flush<P: CancellableProviderPort>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    input: String,
    flushed: Arc<AtomicBool>,
) -> Vec<InterfaceEnvelope> {
    let input = Cursor::new(input.into_bytes());
    let mut output = FlushRecordingWriter::new(flushed);
    serve_headless(runtime, provider, input, &mut output).unwrap();
    envelopes(&output.bytes)
}

fn run_query<P: CancellableProviderPort>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    query: &InterfaceQuery,
) -> Vec<InterfaceEnvelope> {
    let cursor = runtime.cursor();
    run_query_at_cursor(runtime, provider, query, cursor)
}

fn run_query_at_cursor<P: CancellableProviderPort>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    query: &InterfaceQuery,
    cursor: EventSequence,
) -> Vec<InterfaceEnvelope> {
    let turn_id = runtime
        .projection()
        .current_turn()
        .expect("query tests have a current Turn")
        .id()
        .clone();
    let request = encode_query_jsonl(
        runtime.projection().session_id().clone(),
        turn_id,
        cursor,
        query,
    )
    .unwrap();
    run(runtime, provider, request)
}

fn entry_contract_runtime(directory: &TestDirectory, session_id: &SessionId) -> SessionRuntime {
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    SessionRuntime::create(
        directory.path().join("runtime.db"),
        &workspace_root,
        session_id.clone(),
        WorkspaceId::new("entry-contract-workspace").unwrap(),
        &SessionDescriptor::new(target(), "{}").unwrap(),
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap()
}

#[test]
fn rejected_response_snapshot_is_observable_after_journal_reopen() {
    use codepursuit_core::{
        JournalCommit, ReducerAction, ReducerCommand, ResponseRejection, SemanticLedgerEntry,
        TurnInputSource, reduce,
    };

    let directory = TestDirectory::new();
    let session_id = SessionId::new("headless-response-capacity").unwrap();
    let turn_id = TurnId::new("headless-capacity-turn").unwrap();
    let attempt_id = ModelAttemptId::new("headless-capacity-attempt").unwrap();
    let rejection = ResponseRejection::ReplayCapacityExceeded {
        actual_bytes: 300_000,
        limit_bytes: 262_144,
    };
    drop(entry_contract_runtime(&directory, &session_id));
    let mut journal =
        SqliteRuntimeJournal::open(directory.path().join("runtime.db"), session_id.clone())
            .unwrap();
    let commit = |journal: &mut SqliteRuntimeJournal, command: &str, action, ledger| {
        let revision = journal.projection().revision();
        let reduction = reduce(
            journal.projection(),
            ReducerCommand {
                expected_revision: revision,
                action,
            },
        )
        .unwrap();
        assert_eq!(
            journal
                .commit(
                    CommandId::new(command).unwrap(),
                    revision,
                    reduction,
                    ledger
                )
                .unwrap(),
            JournalCommit::Committed
        );
    };
    commit(
        &mut journal,
        "headless-capacity-turn-command",
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: TurnInputSource::User,
            input: "complete the task".to_owned(),
            attachments: Vec::new(),
        }],
    );
    commit(
        &mut journal,
        "headless-capacity-attempt-command",
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
        Vec::new(),
    );
    commit(
        &mut journal,
        "headless-capacity-rejection-command",
        ReducerAction::RecordRejectedProviderBatch {
            attempt_id: attempt_id.clone(),
            usage: Vec::new(),
            diagnostics: Vec::new(),
            terminal: ProviderTerminal::completed(),
            rejection,
        },
        vec![SemanticLedgerEntry::ProviderResponseRejectionRecorded {
            turn_id,
            attempt_id: attempt_id.clone(),
            rejection,
        }],
    );
    let cursor = journal.last_event_sequence();
    drop(journal);

    let mut reopened = SessionRuntime::open(
        directory.path().join("runtime.db"),
        directory.path().join("workspace"),
        session_id.clone(),
        WorkspaceId::new("entry-contract-workspace").unwrap(),
        &SessionDescriptor::new(target(), "{}").unwrap(),
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let mut provider = FlushAwareFixtureProvider::new(
        final_exchange(&attempt_id),
        Arc::new(AtomicBool::new(false)),
    );
    let expected = serde_json::json!({
        "attempt_id": attempt_id.as_str(),
        "outcome": "completed",
        "response_rejection": {
            "kind": "replay_capacity_exceeded",
            "actual_bytes": 300_000,
            "limit_bytes": 262_144,
        }
    });
    for (index, observe_cursor) in [cursor, EventSequence(0)].into_iter().enumerate() {
        let observe = RuntimeCommand::Observe {
            command_id: CommandId::new(format!("headless-capacity-observe-{index}")).unwrap(),
        };
        let input =
            encode_command_jsonl(session_id.clone(), None, observe_cursor, &observe).unwrap();
        let frames = run(&mut reopened, &mut provider, input);
        let snapshot = frames
            .iter()
            .rev()
            .find(|frame| frame.kind == "snapshot")
            .unwrap();
        assert_eq!(snapshot.payload["turn"]["state"], "failed");
        assert_eq!(snapshot.payload["current_attempt_observation"], expected);
        assert!(!frames.iter().any(|frame| frame.kind == "problem"));
    }
    assert!(!provider.sent, "Observe after reopen must not dispatch");
    assert!(provider.fixture.transcript().is_empty());
    drop(reopened);
}

#[test]
fn not_sent_snapshot_survives_reopen_and_observe_does_not_dispatch() {
    use codepursuit_core::{
        JournalCommit, ProviderDispatchNotStarted, ReducerAction, ReducerCommand,
        SemanticLedgerEntry, TurnInputSource, reduce,
    };

    let directory = TestDirectory::new();
    let session_id = SessionId::new("headless-not-sent").unwrap();
    let turn_id = TurnId::new("headless-not-sent-turn").unwrap();
    let attempt_id = ModelAttemptId::new("headless-not-sent-attempt").unwrap();
    drop(entry_contract_runtime(&directory, &session_id));
    let mut journal =
        SqliteRuntimeJournal::open(directory.path().join("runtime.db"), session_id.clone())
            .unwrap();
    let commit = |journal: &mut SqliteRuntimeJournal, command: &str, action, ledger| {
        let revision = journal.projection().revision();
        let reduction = reduce(
            journal.projection(),
            ReducerCommand {
                expected_revision: revision,
                action,
            },
        )
        .unwrap();
        assert_eq!(
            journal
                .commit(
                    CommandId::new(command).unwrap(),
                    revision,
                    reduction,
                    ledger
                )
                .unwrap(),
            JournalCommit::Committed
        );
    };
    commit(
        &mut journal,
        "not-sent-turn",
        ReducerAction::StartTurn {
            turn_id: turn_id.clone(),
        },
        vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id,
            source: TurnInputSource::User,
            input: "complete the task".to_owned(),
            attachments: Vec::new(),
        }],
    );
    commit(
        &mut journal,
        "not-sent-attempt",
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
        Vec::new(),
    );
    commit(
        &mut journal,
        "not-sent-failed",
        ReducerAction::RecordProviderDispatchNotStartedAndFail {
            attempt_id: attempt_id.clone(),
            dispatch_not_started: ProviderDispatchNotStarted::new("local budget gate", false)
                .unwrap(),
        },
        Vec::new(),
    );
    let prices = directory.path().join("prices.json");
    std::fs::write(&prices, r#"[{"model":"fixture","input":2,"output":8}]"#).unwrap();
    let report = codepursuit::UsageReport::read(&journal, Some(&prices)).unwrap();
    let text = report.to_string();
    assert!(text.contains("1 not sent"), "{text}");
    assert!(!text.contains("estimated USD"), "{text}");
    let json = report.to_json();
    assert_eq!(json["requests"][0]["status"], "not_sent");
    assert!(json["requests"][0]["estimated_usd"].is_null());

    let expected = serde_json::json!({
        "attempt_id": attempt_id.as_str(), "outcome": null,
        "dispatch_not_started": {"reason":"local budget gate", "truncated":false}
    });
    let current = codepursuit::runtime_snapshot(journal.projection());
    assert_eq!(
        serde_json::to_value(current).unwrap()["current_attempt_observation"],
        expected
    );
    let cursor = journal.last_event_sequence();
    drop(journal);

    let mut reopened = SessionRuntime::open(
        directory.path().join("runtime.db"),
        directory.path().join("workspace"),
        session_id.clone(),
        WorkspaceId::new("entry-contract-workspace").unwrap(),
        &SessionDescriptor::new(target(), "{}").unwrap(),
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let mut provider = FlushAwareFixtureProvider::new(
        final_exchange(&attempt_id),
        Arc::new(AtomicBool::new(false)),
    );
    let view = serde_json::to_value(reopened.product_view()).unwrap();
    assert_eq!(view["runtime"]["turn"]["state"], "failed");
    assert_eq!(view["current_attempt"]["outcome"], serde_json::Value::Null);
    assert_eq!(
        view["current_attempt"]["dispatch_not_started"],
        expected["dispatch_not_started"]
    );
    assert_eq!(view["current_attempt"]["usage"], serde_json::json!([]));
    for (index, observe_cursor) in [cursor, EventSequence(0)].into_iter().enumerate() {
        let observe = RuntimeCommand::Observe {
            command_id: CommandId::new(format!("not-sent-observe-{index}")).unwrap(),
        };
        let input =
            encode_command_jsonl(session_id.clone(), None, observe_cursor, &observe).unwrap();
        let frames = run(&mut reopened, &mut provider, input);
        let snapshot = frames
            .iter()
            .rev()
            .find(|frame| frame.kind == "snapshot")
            .unwrap();
        assert_eq!(snapshot.payload["turn"]["state"], "failed");
        assert_eq!(snapshot.payload["current_attempt_observation"], expected);
    }
    assert!(!provider.sent);
    assert!(provider.fixture.transcript().is_empty());
}

const B161_PRIMARY_ID: &str = "b161-primary";
const B161_LINKED_ID: &str = "b161-linked";
const B161_PRIMARY_CONTENT: &str = "primary marker\n";
const B161_LINKED_CONTENT: &str = "linked marker\n";

struct LinkedPreviewFixture {
    // Drop Product and its open database/workspace handles before the directory.
    product: Product,
    directory: TestDirectory,
    primary: PathBuf,
    linked: PathBuf,
    session_id: SessionId,
}

impl LinkedPreviewFixture {
    fn new() -> Self {
        let directory = TestDirectory::new();
        let primary = directory.path().join("primary");
        let linked = directory.path().join("linked");
        std::fs::create_dir(&primary).unwrap();
        std::fs::create_dir(&linked).unwrap();
        std::fs::write(primary.join("same.txt"), B161_PRIMARY_CONTENT).unwrap();
        std::fs::write(linked.join("same.txt"), B161_LINKED_CONTENT).unwrap();
        let session_id = SessionId::new("b161-preview-session").unwrap();
        let config = serde_json::json!({
            "schema_version": 2,
            "database_path": directory.path().join("session.db"),
            "workspace_root": primary,
            "workspace_id": B161_PRIMARY_ID,
            "linked_workspace": {"workspace_id": B161_LINKED_ID, "root": linked},
            "session_id": session_id.as_str(),
            "provider": {
                "kind": "custom", "origin": "http://127.0.0.1:1", "base_path": "/v1",
                "destination_fingerprint": "b161-fixture", "account_profile": "b161-fixture",
                "api_revision": "2026-10-22", "model": "b161-scripted",
                "transport_options_fingerprint": "b161-fixture",
                "api_surface": "chat_completions"
            },
            "builtin_policy": "coding", "approval_policy": "interactive",
            "instruction_policy": "disabled", "egress": {"expires_at_unix_ms": u64::MAX}
        })
        .to_string();
        let product = Product::open_or_create(
            ProductConfig::from_json(&config).unwrap(),
            ProcessCancellation::default(),
            |_| {},
        )
        .unwrap();
        Self {
            product,
            directory,
            primary,
            linked,
            session_id,
        }
    }

    fn start(
        &mut self,
        operation: &str,
        arguments: serde_json::Value,
    ) -> FlushAwareFixtureProvider {
        let attempt_id =
            ModelAttemptId::new(format!("{}:runtime:0:attempt:1", self.session_id.as_str()))
                .unwrap();
        let tool_call_id = ToolCallId::new("b161-preview-call").unwrap();
        let flushed = Arc::new(AtomicBool::new(false));
        let mut provider = FlushAwareFixtureProvider::new(
            managed_tool_exchange(&attempt_id, &tool_call_id, operation, arguments.to_string()),
            Arc::clone(&flushed),
        );
        let turn_id = TurnId::new("b161-preview-turn").unwrap();
        let start = RuntimeCommand::StartTurn {
            attachments: Vec::new(),
            command_id: CommandId::new("b161-preview-start").unwrap(),
            expected_revision: Revision(0),
            turn_id: turn_id.clone(),
            input: "review the proposed workspace change".to_owned(),
        };
        run_with_flush(
            self.product.parts_mut().0,
            &mut provider,
            encode_command_jsonl(
                self.session_id.clone(),
                Some(turn_id),
                EventSequence(0),
                &start,
            )
            .unwrap(),
            flushed,
        );
        assert!(provider.sent);
        provider
    }

    fn preview(&mut self, provider: &mut FlushAwareFixtureProvider) -> serde_json::Value {
        let database = self.directory.path().join("session.db");
        let connection = rusqlite::Connection::open_with_flags(
            database,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let durable_counts = || {
            connection
                .query_row(
                    "SELECT (SELECT count(*) FROM runtime_commands), \
                            (SELECT count(*) FROM execution_events), \
                            (SELECT count(*) FROM semantic_ledger)",
                    [],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, i64>(2)?,
                        ))
                    },
                )
                .unwrap()
        };
        let cas_path = self.directory.path().join("session.db.cas/objects");
        let cas_objects = || {
            let mut entries = std::fs::read_dir(&cas_path)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>();
            entries.sort();
            entries
        };
        let counts_before = durable_counts();
        let cas_before = cas_objects();
        let runtime = self.product.parts_mut().0;
        let pending = runtime.projection().current_turn().unwrap().attempts()[0].tool_calls()[0]
            .approval()
            .expect("the real managed tool call is pending approval")
            .clone();
        let cursor = runtime.cursor();
        let revision = runtime.projection().revision();
        let response = run_query(
            runtime,
            provider,
            &InterfaceQuery::PreviewApproval {
                command_id: CommandId::new("b161-preview-query").unwrap(),
                expected_revision: revision,
                approval_id: pending.approval_id().clone(),
                intent_digest: pending.intent_digest().clone(),
            },
        );
        assert_eq!(response.len(), 1);
        assert_eq!(response[0].kind, "approval.preview");
        assert_eq!(response[0].payload["revision"], revision.0);
        assert_eq!(runtime.cursor(), cursor);
        assert_eq!(runtime.projection().revision(), revision);
        assert_eq!(durable_counts(), counts_before);
        assert_eq!(cas_objects(), cas_before);
        response[0].payload["managed_preview"].clone()
    }
}

fn b161_read_version(root: &Path) -> String {
    let workspace =
        ManagedWorkspace::open(root, WorkspaceId::new(B161_LINKED_ID).unwrap()).unwrap();
    let source = WorkspaceRelativePathV1::new("same.txt").unwrap();
    let ExpectedWorkspaceBaseV1::Existing { identity, content } =
        workspace.inspect_expected_base(&source).unwrap()
    else {
        panic!("the linked source exists");
    };
    WorkspaceLineWindow::read_version_for_snapshot(
        workspace.binding(),
        &source,
        &identity,
        content.digest(),
    )
}

fn b161_patch_arguments() -> serde_json::Value {
    serde_json::json!({
        "schema_version": 1,
        "workspace_id": B161_LINKED_ID,
        "path": "same.txt",
        "edits": [{"old_text": "linked marker", "new_text": "updated marker"}],
    })
}

fn receive_until(
    receiver: &mpsc::Receiver<InterfaceEnvelope>,
    observed: &mut Vec<InterfaceEnvelope>,
    matches: impl Fn(&InterfaceEnvelope) -> bool,
) -> InterfaceEnvelope {
    loop {
        let envelope = receiver
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|error| panic!("headless output stalled: {error}; {observed:#?}"));
        let matched = matches(&envelope);
        observed.push(envelope.clone());
        if matched {
            return envelope;
        }
    }
}

#[test]
fn malformed_input_lines_do_not_prevent_the_next_observe() {
    let directory = TestDirectory::new();
    let session_id = SessionId::new("entry-recovery-session").unwrap();
    let mut runtime = entry_contract_runtime(&directory, &session_id);
    let attempt_id =
        ModelAttemptId::new(format!("{}:runtime:0:attempt:1", session_id.as_str())).unwrap();
    let mut provider = FlushAwareFixtureProvider::new(
        final_exchange(&attempt_id),
        Arc::new(AtomicBool::new(false)),
    );
    let cursor = runtime.cursor();
    let observe = |id| {
        encode_command_jsonl(
            session_id.clone(),
            None,
            cursor,
            &RuntimeCommand::Observe {
                command_id: CommandId::new(id).unwrap(),
            },
        )
        .unwrap()
    };

    let mut input = b"{\"protocol\":\"\xff\"}\n".to_vec();
    input.extend_from_slice(observe("after-invalid-utf8").as_bytes());
    input.extend_from_slice(b"{\"kind\":\n");
    input.extend_from_slice(observe("after-invalid-json").as_bytes());
    input.extend_from_slice(&vec![b'x'; codepursuit::MAX_INTERFACE_JSONL_BYTES + 1]);
    input.push(b'\n');
    input.extend_from_slice(observe("after-oversized-line").as_bytes());

    let mut output = Vec::new();
    serve_headless(&mut runtime, &mut provider, Cursor::new(input), &mut output).unwrap();
    let output = envelopes(&output);
    assert_eq!(
        output
            .iter()
            .map(|frame| frame.kind.as_str())
            .collect::<Vec<_>>(),
        [
            "problem",
            "command.ack",
            "snapshot",
            "problem",
            "command.ack",
            "snapshot",
            "problem",
            "command.ack",
            "snapshot",
        ]
    );
    assert_eq!(output[0].payload["code"], "interface.invalid_json");
    assert!(
        output[0].payload["message"]
            .as_str()
            .unwrap()
            .contains("not valid UTF-8")
    );
    assert_eq!(output[1].payload["command_id"], "after-invalid-utf8");
    assert_eq!(output[2].previous_event_sequence, Some(EventSequence(0)));
    assert_eq!(output[3].payload["code"], "interface.invalid_json");
    assert_eq!(output[4].payload["command_id"], "after-invalid-json");
    assert_eq!(output[6].payload["code"], "interface.message_too_large");
    assert_eq!(output[7].payload["command_id"], "after-oversized-line");
}

#[test]
fn unknown_kinds_follow_protocol_and_sequence_checks_before_dispatch() {
    let directory = TestDirectory::new();
    let session_id = SessionId::new("entry-unknown-session").unwrap();
    let mut runtime = entry_contract_runtime(&directory, &session_id);
    let attempt_id =
        ModelAttemptId::new(format!("{}:runtime:0:attempt:1", session_id.as_str())).unwrap();
    let mut provider = FlushAwareFixtureProvider::new(
        final_exchange(&attempt_id),
        Arc::new(AtomicBool::new(false)),
    );

    let mut unknown = InterfaceEnvelope {
        protocol: INTERFACE_PROTOCOL_V1.to_owned(),
        kind: "notification.future".to_owned(),
        required: false,
        session_id: SessionId::new("another-session").unwrap(),
        turn_id: None,
        sequence: None,
        previous_event_sequence: None,
        cursor: EventSequence(runtime.cursor().0 + 1),
        payload: serde_json::json!({"future": true}),
    };
    let mut frames = vec![unknown.clone()];
    unknown.protocol = "future-protocol".to_owned();
    unknown.sequence = Some(EventSequence(1));
    frames.push(unknown.clone());
    unknown.protocol = INTERFACE_PROTOCOL_V1.to_owned();
    frames.push(unknown.clone());
    unknown.sequence = None;
    unknown.required = true;
    frames.push(unknown.clone());
    unknown.kind = "command.future".to_owned();
    unknown.required = false;
    frames.push(unknown);

    let mut input = String::new();
    for frame in frames {
        input.push_str(&serde_json::to_string(&frame).unwrap());
        input.push('\n');
    }
    input.push_str(
        &encode_command_jsonl(
            session_id,
            None,
            runtime.cursor(),
            &RuntimeCommand::Observe {
                command_id: CommandId::new("after-unknown-kinds").unwrap(),
            },
        )
        .unwrap(),
    );
    let output = run(&mut runtime, &mut provider, input);
    assert_eq!(
        output
            .iter()
            .map(|frame| frame.kind.as_str())
            .collect::<Vec<_>>(),
        [
            "problem",
            "problem",
            "problem",
            "problem",
            "command.ack",
            "snapshot"
        ]
    );
    assert_eq!(output[0].payload["code"], "interface.unsupported_protocol");
    assert_eq!(output[1].payload["code"], "interface.invalid_envelope");
    assert!(
        output[1].payload["message"]
            .as_str()
            .unwrap()
            .contains("commands cannot carry a durable sequence")
    );
    assert_eq!(output[2].payload["code"], "interface.unknown_required_kind");
    assert!(
        output[2].payload["message"]
            .as_str()
            .unwrap()
            .contains("notification.future")
    );
    assert_eq!(output[3].payload["code"], "interface.unknown_required_kind");
    assert!(
        output[3].payload["message"]
            .as_str()
            .unwrap()
            .contains("command.future")
    );
    assert_eq!(output[4].payload["command_id"], "after-unknown-kinds");
}

#[test]
fn query_and_command_entry_errors_preserve_validation_order() {
    let directory = TestDirectory::new();
    let session_id = SessionId::new("entry-order-session").unwrap();
    let mut runtime = entry_contract_runtime(&directory, &session_id);
    let attempt_id =
        ModelAttemptId::new(format!("{}:runtime:0:attempt:1", session_id.as_str())).unwrap();
    let flushed = Arc::new(AtomicBool::new(false));
    let mut provider =
        FlushAwareFixtureProvider::new(final_exchange(&attempt_id), Arc::clone(&flushed));
    let turn_id = TurnId::new("entry-order-turn").unwrap();
    let start = RuntimeCommand::StartTurn {
        command_id: CommandId::new("entry-order-start").unwrap(),
        expected_revision: Revision(0),
        turn_id: turn_id.clone(),
        input: "create a current turn".to_owned(),
        attachments: Vec::new(),
    };
    run_with_flush(
        &mut runtime,
        &mut provider,
        encode_command_jsonl(
            session_id.clone(),
            Some(turn_id.clone()),
            EventSequence(0),
            &start,
        )
        .unwrap(),
        flushed,
    );
    assert!(provider.sent);
    assert_eq!(runtime.projection().current_turn().unwrap().id(), &turn_id);
    let cursor = runtime.cursor();
    let revision = runtime.projection().revision();
    assert!(cursor.0 > 0);

    let mut query = InterfaceEnvelope {
        protocol: "future-protocol".to_owned(),
        kind: "command.read_item".to_owned(),
        required: false,
        session_id: SessionId::new("another-session").unwrap(),
        turn_id: Some(TurnId::new("another-turn").unwrap()),
        sequence: Some(EventSequence(1)),
        previous_event_sequence: None,
        cursor: EventSequence(cursor.0 + 1),
        payload: serde_json::json!({}),
    };
    let mut cases = vec![(query.clone(), "interface.unsupported_protocol", None)];
    query.protocol = INTERFACE_PROTOCOL_V1.to_owned();
    cases.push((
        query.clone(),
        "interface.invalid_envelope",
        Some("queries must be marked required"),
    ));
    query.required = true;
    cases.push((
        query.clone(),
        "interface.invalid_envelope",
        Some("queries cannot carry a durable sequence"),
    ));
    query.sequence = None;
    cases.push((query.clone(), "interface.session_mismatch", None));
    query.session_id = session_id.clone();
    cases.push((query.clone(), "interface.cursor_ahead", None));
    query.cursor = EventSequence(0);
    cases.push((query.clone(), "interface.cursor_stale", None));
    query.cursor = cursor;
    cases.push((query.clone(), "interface.turn_mismatch", None));
    query.turn_id = Some(turn_id);
    cases.push((query.clone(), "interface.invalid_json", None));
    query.previous_event_sequence = Some(EventSequence(0));
    cases.push((
        query.clone(),
        "interface.invalid_envelope",
        Some("previous_event_sequence"),
    ));
    query.previous_event_sequence = None;

    let mut preview = query.clone();
    preview.kind = "command.preview_approval".to_owned();
    preview.required = false;
    preview.sequence = Some(EventSequence(1));
    cases.push((
        preview,
        "interface.invalid_envelope",
        Some("queries must be marked required"),
    ));

    let mut command = query;
    command.kind = "command.observe".to_owned();
    command.protocol = "future-protocol".to_owned();
    command.required = false;
    command.sequence = Some(EventSequence(1));
    command.session_id = SessionId::new("another-session").unwrap();
    command.cursor = EventSequence(cursor.0 + 1);
    command.turn_id = None;
    cases.push((command.clone(), "interface.unsupported_protocol", None));
    command.protocol = INTERFACE_PROTOCOL_V1.to_owned();
    cases.push((
        command.clone(),
        "interface.invalid_envelope",
        Some("commands cannot carry a durable sequence"),
    ));
    command.sequence = None;
    cases.push((command.clone(), "interface.invalid_json", None));
    command.payload = serde_json::json!({"command_id": "entry-order-observe"});
    cases.push((
        command.clone(),
        "interface.invalid_envelope",
        Some("commands must be marked required"),
    ));
    command.required = true;
    cases.push((command.clone(), "interface.session_mismatch", None));
    command.session_id = session_id;
    cases.push((command, "interface.cursor_ahead", None));

    let mut input = String::new();
    for (frame, _, _) in &cases {
        input.push_str(&serde_json::to_string(frame).unwrap());
        input.push('\n');
    }
    let output = run(&mut runtime, &mut provider, input);
    assert_eq!(output.len(), cases.len());
    for (response, (request, code, detail)) in output.iter().zip(&cases) {
        assert_eq!(response.kind, "problem", "{request:?}");
        assert_eq!(response.payload["code"], *code, "{request:?}");
        if let Some(detail) = detail {
            assert!(
                response.payload["message"]
                    .as_str()
                    .unwrap()
                    .contains(*detail),
                "{request:?}: {}",
                response.payload
            );
        }
    }
    assert_eq!(runtime.cursor(), cursor);
    assert_eq!(runtime.projection().revision(), revision);
}

#[test]
fn jsonl_ack_flushes_before_execution_and_observe_replays_from_cursor() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new("jsonl-session").unwrap();
    let workspace_id = WorkspaceId::new("jsonl-workspace").unwrap();
    let descriptor = SessionDescriptor::new(target(), r#"{"mode":"headless"}"#).unwrap();
    let mut runtime = SessionRuntime::create(
        &database,
        &workspace_root,
        session_id.clone(),
        workspace_id,
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let attempt_id =
        ModelAttemptId::new(format!("{}:runtime:0:attempt:1", session_id.as_str())).unwrap();
    let provider_flush = Arc::new(AtomicBool::new(false));
    let mut provider =
        FlushAwareFixtureProvider::new(final_exchange(&attempt_id), provider_flush.clone());
    let turn_id = TurnId::new("jsonl-turn").unwrap();
    let command = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("jsonl-start").unwrap(),
        expected_revision: Revision(0),
        turn_id: turn_id.clone(),
        input: "answer once".to_owned(),
    };
    let request = encode_command_jsonl(
        session_id.clone(),
        Some(turn_id),
        EventSequence(0),
        &command,
    )
    .unwrap();
    let input = Cursor::new(request.into_bytes());
    let mut output = FlushRecordingWriter::new(provider_flush);
    serve_headless(&mut runtime, &mut provider, input, &mut output).unwrap();
    assert!(provider.sent);
    let first = envelopes(&output.bytes);
    let mut previous = EventSequence(0);
    for frame in &first {
        if matches!(frame.kind.as_str(), "event.durable" | "snapshot") {
            assert_eq!(
                frame.previous_event_sequence,
                Some(previous),
                "{}",
                frame.kind
            );
            if let Some(sequence) = frame.sequence {
                previous = sequence;
            }
        }
    }
    let acknowledgement = first
        .iter()
        .position(|envelope| envelope.kind == "command.ack")
        .unwrap();
    let first_durable = first
        .iter()
        .position(|envelope| envelope.kind == "event.durable")
        .unwrap();
    assert!(acknowledgement < first_durable);
    let current_cursor = first
        .iter()
        .rev()
        .find(|envelope| envelope.kind == "snapshot")
        .unwrap()
        .cursor;

    let backlog = RuntimeCommand::Observe {
        command_id: CommandId::new("jsonl-observe-backlog").unwrap(),
    };
    let backlog = run(
        &mut runtime,
        &mut provider,
        encode_command_jsonl(session_id.clone(), None, EventSequence(0), &backlog).unwrap(),
    );
    assert_eq!(backlog[0].kind, "command.ack");
    assert!(
        backlog
            .iter()
            .any(|envelope| envelope.kind == "event.durable")
    );

    assert!(
        backlog
            .iter()
            .filter(|frame| frame.sequence.is_some())
            .eq(first.iter().filter(|frame| frame.sequence.is_some()))
    );
    let gap = backlog
        .windows(2)
        .position(|pair| {
            pair[0].sequence.is_some()
                && pair[1].sequence.is_some()
                && pair[0].cursor.0 + 1 < pair[1].cursor.0
        })
        .expect("the provider wrote internal records between public events");
    let before_gap = backlog[gap].cursor;
    for cursor in [before_gap, EventSequence(before_gap.0 + 1)] {
        let observe = RuntimeCommand::Observe {
            command_id: CommandId::new(format!("observe-{}", cursor.0)).unwrap(),
        };
        let replay = run(
            &mut runtime,
            &mut provider,
            encode_command_jsonl(session_id.clone(), None, cursor, &observe).unwrap(),
        );
        assert_eq!(&replay[1..], &backlog[gap + 1..]);
    }

    let current = RuntimeCommand::Observe {
        command_id: CommandId::new("jsonl-observe-current").unwrap(),
    };
    let current = run(
        &mut runtime,
        &mut provider,
        encode_command_jsonl(session_id.clone(), None, current_cursor, &current).unwrap(),
    );
    assert_eq!(current[0].kind, "command.ack");
    assert!(
        !current
            .iter()
            .any(|envelope| envelope.kind == "event.durable")
    );
    assert!(current.iter().any(|envelope| envelope.kind == "snapshot"));
    assert_eq!(
        current.last().unwrap().previous_event_sequence,
        Some(previous)
    );

    let unknown_required = InterfaceEnvelope {
        protocol: INTERFACE_PROTOCOL_V1.to_owned(),
        kind: "command.future_required".to_owned(),
        required: true,
        session_id,
        turn_id: None,
        sequence: None,
        previous_event_sequence: None,
        cursor: current_cursor,
        payload: serde_json::json!({}),
    };
    let malformed = format!("{}\n", serde_json::to_string(&unknown_required).unwrap());
    let problem = run(&mut runtime, &mut provider, malformed);
    assert_eq!(problem.len(), 1);
    assert_eq!(problem[0].kind, "problem");
    assert_eq!(
        problem[0].payload["code"],
        "interface.unknown_required_kind"
    );
}

#[test]
fn output_disconnect_after_ack_does_not_abandon_the_accepted_turn() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    let session_id = SessionId::new("jsonl-output-disconnect-session").unwrap();
    let descriptor = SessionDescriptor::new(target(), r#"{"mode":"headless"}"#).unwrap();
    let mut runtime = SessionRuntime::create(
        directory.path().join("runtime.db"),
        &workspace_root,
        session_id.clone(),
        WorkspaceId::new("jsonl-output-disconnect-workspace").unwrap(),
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let attempt_id =
        ModelAttemptId::new(format!("{}:runtime:0:attempt:1", session_id.as_str())).unwrap();
    let ack_flushed = Arc::new(AtomicBool::new(false));
    let mut provider =
        FlushAwareFixtureProvider::new(final_exchange(&attempt_id), Arc::clone(&ack_flushed));
    let turn_id = TurnId::new("jsonl-output-disconnect-turn").unwrap();
    let command = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("jsonl-output-disconnect-start").unwrap(),
        expected_revision: Revision(0),
        turn_id: turn_id.clone(),
        input: "finish after output disconnects".to_owned(),
    };
    let input = Cursor::new(
        encode_command_jsonl(session_id, Some(turn_id), EventSequence(0), &command)
            .unwrap()
            .into_bytes(),
    );
    let mut output = DisconnectAfterAckWriter {
        bytes: Vec::new(),
        ack_flushed,
    };

    assert!(serve_headless(&mut runtime, &mut provider, input, &mut output).is_err());
    assert!(provider.sent);
    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Committed)
    );
}

#[test]
fn item_read_pages_committed_content_at_exact_utf8_boundaries_without_mutation() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    let session_id = SessionId::new("query-read-session").unwrap();
    let mut runtime = SessionRuntime::create(
        directory.path().join("runtime.db"),
        &workspace_root,
        session_id.clone(),
        WorkspaceId::new("query-read-workspace").unwrap(),
        &SessionDescriptor::new(target(), "{}").unwrap(),
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let attempt_id =
        ModelAttemptId::new(format!("{}:runtime:0:attempt:1", session_id.as_str())).unwrap();
    let provider_flush = Arc::new(AtomicBool::new(false));
    let mut provider = FlushAwareFixtureProvider::new(
        final_exchange_with_text(
            &attempt_id,
            AssistantItemId::new("query-read-assistant").unwrap(),
            "response 🧭 stays complete",
        ),
        Arc::clone(&provider_flush),
    );
    let turn_id = TurnId::new("query-read-turn").unwrap();
    let start = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("query-read-start").unwrap(),
        expected_revision: Revision(0),
        turn_id: turn_id.clone(),
        input: "write an answer".to_owned(),
    };
    run_with_flush(
        &mut runtime,
        &mut provider,
        encode_command_jsonl(session_id, Some(turn_id), EventSequence(0), &start).unwrap(),
        provider_flush,
    );
    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Committed)
    );
    let cursor = runtime.cursor();
    let revision = runtime.projection().revision();
    let selector = ItemSelector::Assistant {
        assistant_item_id: AssistantItemId::new("query-read-assistant").unwrap(),
    };
    assert!(cursor.0 > 0);
    let query = InterfaceQuery::ReadItem {
        command_id: CommandId::new("query-read-stale-cursor").unwrap(),
        item: selector.clone(),
        offset: 0,
        limit: 16_384,
    };
    let stale = run_query_at_cursor(&mut runtime, &mut provider, &query, EventSequence(0));
    assert_eq!(stale.len(), 1);
    assert_eq!(stale[0].kind, "problem");
    assert_eq!(stale[0].cursor, cursor);
    assert_eq!(stale[0].payload["code"], "interface.cursor_stale");
    assert!(
        stale[0].payload["message"]
            .as_str()
            .unwrap()
            .contains(&cursor.0.to_string())
    );

    let complete = run_query(
        &mut runtime,
        &mut provider,
        &InterfaceQuery::ReadItem {
            command_id: CommandId::new("query-read-complete").unwrap(),
            item: selector.clone(),
            offset: 0,
            limit: 16_384,
        },
    );
    assert_eq!(complete.len(), 1);
    assert_eq!(complete[0].kind, "item.read");
    assert_eq!(complete[0].payload["command_id"], "query-read-complete");
    assert_eq!(complete[0].payload["item"]["kind"], "assistant");
    assert_eq!(complete[0].payload["offset"], 0);
    assert!(complete[0].payload["done"].as_bool().unwrap());
    let serialized = complete[0].payload["content"].as_str().unwrap();
    let content: serde_json::Value = serde_json::from_str(serialized).unwrap();
    assert_eq!(content["kind"], "assistant");
    assert_eq!(content["value"]["text"], "response 🧭 stays complete");
    let scalar_offset = serialized.find('🧭').unwrap() as u64;

    for (command_id, offset, limit, code) in [
        (
            "query-read-split-scalar",
            scalar_offset,
            1,
            "interface.invalid_item_read_limit",
        ),
        (
            "query-read-invalid-offset",
            scalar_offset + 1,
            4,
            "interface.invalid_item_read_offset",
        ),
        (
            "query-read-zero-limit",
            scalar_offset,
            0,
            "interface.invalid_item_read_limit",
        ),
        (
            "query-read-large-limit",
            scalar_offset,
            16_385,
            "interface.invalid_item_read_limit",
        ),
    ] {
        let response = run_query(
            &mut runtime,
            &mut provider,
            &InterfaceQuery::ReadItem {
                command_id: CommandId::new(command_id).unwrap(),
                item: selector.clone(),
                offset,
                limit,
            },
        );
        assert_eq!(response.len(), 1);
        assert_eq!(response[0].kind, "problem");
        assert_eq!(response[0].payload["code"], code);
    }

    let scalar = run_query(
        &mut runtime,
        &mut provider,
        &InterfaceQuery::ReadItem {
            command_id: CommandId::new("query-read-scalar").unwrap(),
            item: selector,
            offset: scalar_offset,
            limit: 4,
        },
    );
    assert_eq!(scalar[0].kind, "item.read");
    assert_eq!(scalar[0].payload["content"], "🧭");
    assert_eq!(scalar[0].payload["next_offset"], scalar_offset + 4);
    assert!(!scalar[0].payload["done"].as_bool().unwrap());

    let missing = run_query(
        &mut runtime,
        &mut provider,
        &InterfaceQuery::ReadItem {
            command_id: CommandId::new("query-read-uncommitted-tool").unwrap(),
            item: ItemSelector::Tool {
                attempt_id,
                tool_call_id: ToolCallId::new("not-committed").unwrap(),
            },
            offset: 0,
            limit: 16_384,
        },
    );
    assert_eq!(missing[0].kind, "problem");
    assert_eq!(missing[0].payload["code"], "interface.item_not_found");
    assert_eq!(runtime.cursor(), cursor);
    assert_eq!(runtime.projection().revision(), revision);
}

#[test]
fn approval_preview_requires_the_current_pending_approval_revision_and_digest() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    let session_id = SessionId::new("query-preview-session").unwrap();
    let mut runtime = SessionRuntime::create(
        directory.path().join("runtime.db"),
        &workspace_root,
        session_id.clone(),
        WorkspaceId::new("query-preview-workspace").unwrap(),
        &SessionDescriptor::new(target(), "{}").unwrap(),
        BuiltinToolPolicy::Coding,
        SessionApproval::RequireResponse,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let attempt_id =
        ModelAttemptId::new(format!("{}:runtime:0:attempt:1", session_id.as_str())).unwrap();
    let tool_call_id = ToolCallId::new("query-preview-write").unwrap();
    let provider_flush = Arc::new(AtomicBool::new(false));
    let mut provider = FlushAwareFixtureProvider::new(
        managed_write_exchange(&attempt_id, &tool_call_id),
        Arc::clone(&provider_flush),
    );
    let turn_id = TurnId::new("query-preview-turn").unwrap();
    let start = RuntimeCommand::StartTurn {
        attachments: Vec::new(),
        command_id: CommandId::new("query-preview-start").unwrap(),
        expected_revision: Revision(0),
        turn_id: turn_id.clone(),
        input: "propose a file edit".to_owned(),
    };
    run_with_flush(
        &mut runtime,
        &mut provider,
        encode_command_jsonl(session_id, Some(turn_id), EventSequence(0), &start).unwrap(),
        provider_flush,
    );
    let pending = runtime.projection().current_turn().unwrap().attempts()[0].tool_calls()[0]
        .approval()
        .expect("RequireResponse leaves the write pending")
        .clone();
    let expected_revision = runtime.projection().revision();
    let correct_id = pending.approval_id().clone();
    let correct_digest = pending.intent_digest().clone();

    let wrong_digest = run_query(
        &mut runtime,
        &mut provider,
        &InterfaceQuery::PreviewApproval {
            command_id: CommandId::new("query-preview-wrong-digest").unwrap(),
            expected_revision,
            approval_id: correct_id.clone(),
            intent_digest: IntentDigest::new("wrong-digest").unwrap(),
        },
    );
    assert_eq!(wrong_digest[0].kind, "problem");
    assert_eq!(
        wrong_digest[0].payload["code"],
        "interface.approval_not_pending"
    );

    let wrong_approval = run_query(
        &mut runtime,
        &mut provider,
        &InterfaceQuery::PreviewApproval {
            command_id: CommandId::new("query-preview-wrong-approval").unwrap(),
            expected_revision,
            approval_id: ApprovalId::new("not-current-approval").unwrap(),
            intent_digest: correct_digest.clone(),
        },
    );
    assert_eq!(wrong_approval[0].kind, "problem");
    assert_eq!(
        wrong_approval[0].payload["code"],
        "interface.approval_not_pending"
    );

    let stale_revision = run_query(
        &mut runtime,
        &mut provider,
        &InterfaceQuery::PreviewApproval {
            command_id: CommandId::new("query-preview-stale-revision").unwrap(),
            expected_revision: Revision(expected_revision.0 - 1),
            approval_id: correct_id.clone(),
            intent_digest: correct_digest.clone(),
        },
    );
    assert_eq!(stale_revision[0].kind, "problem");
    assert_eq!(
        stale_revision[0].payload["code"],
        "interface.revision_conflict"
    );

    let cursor = runtime.cursor();
    let revision = runtime.projection().revision();
    let preview = run_query(
        &mut runtime,
        &mut provider,
        &InterfaceQuery::PreviewApproval {
            command_id: CommandId::new("query-preview-current").unwrap(),
            expected_revision: revision,
            approval_id: correct_id,
            intent_digest: correct_digest,
        },
    );
    assert_eq!(preview.len(), 1);
    assert_eq!(preview[0].kind, "approval.preview");
    assert_eq!(preview[0].payload["command_id"], "query-preview-current");
    assert_eq!(preview[0].payload["revision"], revision.0);
    assert_eq!(preview[0].payload["managed_preview"]["status"], "text");
    assert_eq!(preview[0].payload["managed_preview"]["operation"], "create");
    assert_eq!(preview[0].payload["managed_preview"]["before_text"], "");
    assert_eq!(
        preview[0].payload["managed_preview"]["after_text"],
        "proposed text\n"
    );
    assert_eq!(runtime.cursor(), cursor);
    assert_eq!(runtime.projection().revision(), revision);
    assert_eq!(
        preview[0].payload["managed_preview"]["workspace_id"],
        "query-preview-workspace"
    );
}

#[test]
fn b161_linked_text_preview_identifies_the_workspace_with_the_same_relative_path() {
    let mut fixture = LinkedPreviewFixture::new();
    let mut provider = fixture.start(WORKSPACE_PATCH_OPERATION, b161_patch_arguments());
    let preview = fixture.preview(&mut provider);

    assert_eq!(preview["status"], "text");
    assert_eq!(preview["operation"], "patch");
    assert_eq!(preview["path"], "same.txt");
    assert_eq!(preview["before_text"], B161_LINKED_CONTENT);
    assert_eq!(preview["after_text"], "updated marker\n");
    assert_eq!(
        std::fs::read_to_string(fixture.primary.join("same.txt")).unwrap(),
        B161_PRIMARY_CONTENT
    );
    assert_eq!(
        std::fs::read_to_string(fixture.linked.join("same.txt")).unwrap(),
        B161_LINKED_CONTENT
    );
    assert_eq!(preview["workspace_id"], B161_LINKED_ID);
}

#[test]
fn b161_linked_move_preview_identifies_the_workspace_for_both_paths() {
    let mut fixture = LinkedPreviewFixture::new();
    let arguments = serde_json::json!({
        "schema_version": 1,
        "workspace_id": B161_LINKED_ID,
        "source": "same.txt",
        "destination": "moved.txt",
        "read_version": b161_read_version(&fixture.linked),
    });
    let mut provider = fixture.start(WORKSPACE_MOVE_OPERATION, arguments);
    let preview = fixture.preview(&mut provider);

    assert_eq!(preview["status"], "move");
    assert_eq!(preview["operation"], "move");
    assert_eq!(preview["path"], "same.txt");
    assert_eq!(preview["destination"], "moved.txt");
    assert_eq!(
        std::fs::read_to_string(fixture.primary.join("same.txt")).unwrap(),
        B161_PRIMARY_CONTENT
    );
    assert_eq!(
        std::fs::read_to_string(fixture.linked.join("same.txt")).unwrap(),
        B161_LINKED_CONTENT
    );
    assert!(!fixture.primary.join("moved.txt").exists());
    assert!(!fixture.linked.join("moved.txt").exists());
    assert_eq!(preview["workspace_id"], B161_LINKED_ID);
}

#[test]
fn b161_linked_binary_preview_preserves_the_prepared_workspace_id() {
    let mut fixture = LinkedPreviewFixture::new();
    let binary = b"\x89PNG\r\n\x1a\n";
    std::fs::write(fixture.linked.join("same.txt"), binary).unwrap();
    let arguments = serde_json::json!({
        "schema_version": 1,
        "workspace_id": B161_LINKED_ID,
        "path": "same.txt",
        "content": "replacement\n",
        "read_version": b161_read_version(&fixture.linked),
    });
    let mut provider = fixture.start(WORKSPACE_WRITE_OPERATION, arguments);
    let preview = fixture.preview(&mut provider);

    assert_eq!(preview["status"], "unavailable");
    assert_eq!(preview["reason"], "binary");
    assert_eq!(preview["path"], "same.txt");
    assert!(preview.get("base").is_some());
    assert!(preview.get("proposed").is_some());
    assert!(preview.get("before_text").is_none());
    assert!(preview.get("after_text").is_none());
    assert_eq!(
        std::fs::read(fixture.linked.join("same.txt")).unwrap(),
        binary
    );
    assert_eq!(
        std::fs::read_to_string(fixture.primary.join("same.txt")).unwrap(),
        B161_PRIMARY_CONTENT
    );
    assert_eq!(preview["workspace_id"], B161_LINKED_ID);
}

#[test]
fn b161_linked_oversized_preview_preserves_the_prepared_workspace_id() {
    let mut fixture = LinkedPreviewFixture::new();
    let before = format!("{}\n{B161_LINKED_CONTENT}", "x".repeat(70 * 1024));
    std::fs::write(fixture.linked.join("same.txt"), &before).unwrap();
    let mut provider = fixture.start(WORKSPACE_PATCH_OPERATION, b161_patch_arguments());
    let preview = fixture.preview(&mut provider);

    assert_eq!(preview["status"], "unavailable");
    assert_eq!(preview["reason"], "too_large");
    assert_eq!(preview["path"], "same.txt");
    assert!(
        preview["base"]["size_bytes"].as_u64().unwrap()
            + preview["proposed"]["size_bytes"].as_u64().unwrap()
            > codepursuit::MAX_INTERFACE_JSONL_BYTES as u64
    );
    assert!(preview.get("before_text").is_none());
    assert!(preview.get("after_text").is_none());
    assert_eq!(
        std::fs::read_to_string(fixture.linked.join("same.txt")).unwrap(),
        before
    );
    assert_eq!(
        std::fs::read_to_string(fixture.primary.join("same.txt")).unwrap(),
        B161_PRIMARY_CONTENT
    );
    assert_eq!(preview["workspace_id"], B161_LINKED_ID);
}

#[test]
fn b161_linked_encoded_preview_downgrade_preserves_the_workspace_id() {
    let mut fixture = LinkedPreviewFixture::new();
    let before = format!("{}\n{B161_LINKED_CONTENT}", "\\".repeat(34 * 1024));
    let after = before.replace("linked marker", "updated marker");
    assert!(before.len() + after.len() <= codepursuit::MAX_INTERFACE_JSONL_BYTES);
    assert!(
        serde_json::to_string(&before).unwrap().len()
            + serde_json::to_string(&after).unwrap().len()
            > codepursuit::MAX_INTERFACE_JSONL_BYTES
    );
    std::fs::write(fixture.linked.join("same.txt"), &before).unwrap();
    let mut provider = fixture.start(WORKSPACE_PATCH_OPERATION, b161_patch_arguments());
    let preview = fixture.preview(&mut provider);

    assert_eq!(preview["status"], "unavailable");
    assert_eq!(preview["reason"], "too_large");
    assert_eq!(preview["path"], "same.txt");
    assert_eq!(preview["base"]["size_bytes"], before.len() as u64);
    assert_eq!(preview["proposed"]["size_bytes"], after.len() as u64);
    assert!(preview.get("before_text").is_none());
    assert!(preview.get("after_text").is_none());
    assert_eq!(
        std::fs::read_to_string(fixture.linked.join("same.txt")).unwrap(),
        before
    );
    assert_eq!(
        std::fs::read_to_string(fixture.primary.join("same.txt")).unwrap(),
        B161_PRIMARY_CONTENT
    );
    assert_eq!(preview["workspace_id"], B161_LINKED_ID);
}

#[test]
fn b161_linked_changed_base_preview_omits_workspace_id_without_a_record() {
    let mut fixture = LinkedPreviewFixture::new();
    let mut provider = fixture.start(WORKSPACE_PATCH_OPERATION, b161_patch_arguments());
    let changed = "user edit\nlinked marker\n";
    std::fs::write(fixture.linked.join("same.txt"), changed).unwrap();
    let preview = fixture.preview(&mut provider);

    assert_eq!(preview["status"], "unavailable");
    assert_eq!(preview["reason"], "base_changed");
    assert_eq!(preview["path"], "same.txt");
    assert!(preview.get("base").is_none());
    assert!(preview.get("proposed").is_none());
    assert!(preview.get("workspace_id").is_none());
    assert_eq!(
        std::fs::read_to_string(fixture.linked.join("same.txt")).unwrap(),
        changed
    );
    assert_eq!(
        std::fs::read_to_string(fixture.primary.join("same.txt")).unwrap(),
        B161_PRIMARY_CONTENT
    );
}

#[test]
fn interrupt_cancels_an_in_flight_provider_only_after_the_request_is_durable() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new("jsonl-concurrent-interrupt-session").unwrap();
    let workspace_id = WorkspaceId::new("jsonl-concurrent-interrupt-workspace").unwrap();
    let descriptor = SessionDescriptor::new(target(), r#"{"mode":"headless"}"#).unwrap();
    let mut runtime = SessionRuntime::create(
        &database,
        &workspace_root,
        session_id.clone(),
        workspace_id,
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let attempt_id =
        ModelAttemptId::new(format!("{}:runtime:0:attempt:1", session_id.as_str())).unwrap();
    let start_command_id = "jsonl-concurrent-start";
    let interrupt_command_id = "jsonl-concurrent-interrupt";
    let flushed_commands = Arc::new(FlushedCommands::default());
    let state = Arc::new(BlockingProviderState {
        database: database.clone(),
        session_id: session_id.clone(),
        start_command_id: start_command_id.to_owned(),
        interrupt_command_id: interrupt_command_id.to_owned(),
        flushed_commands: Arc::clone(&flushed_commands),
        gate: Mutex::new(DispatchGate::default()),
        changed: Condvar::new(),
        cancellation_observed: AtomicBool::new(false),
        interrupt_was_durable: AtomicBool::new(false),
        interrupt_ack_was_flushed: AtomicBool::new(false),
    });
    let (started_sender, started_receiver) = mpsc::sync_channel(0);
    let mut provider = BlockingProvider {
        expected_attempt_id: attempt_id,
        state: Arc::clone(&state),
        started: started_sender,
    };
    let (input_sender, input_receiver) = mpsc::channel();
    let (eof_sender, eof_receiver) = mpsc::channel();
    let input = BufReader::new(ChannelReader::new(input_receiver, eof_sender));
    let (output_sender, output_receiver) = mpsc::channel();
    let mut output = ChannelWriter::new(output_sender, flushed_commands);
    let controller_state = Arc::clone(&state);
    let controller = std::thread::spawn(move || {
        let _release_on_drop = ReleaseOnDrop(Arc::clone(&controller_state));
        let turn_id = TurnId::new("jsonl-concurrent-turn").unwrap();
        let start = RuntimeCommand::StartTurn {
            attachments: Vec::new(),
            command_id: CommandId::new(start_command_id).unwrap(),
            expected_revision: Revision(0),
            turn_id: turn_id.clone(),
            input: "wait for an interrupt".to_owned(),
        };
        input_sender
            .send(
                encode_command_jsonl(
                    session_id.clone(),
                    Some(turn_id.clone()),
                    EventSequence(0),
                    &start,
                )
                .unwrap()
                .into_bytes(),
            )
            .unwrap();

        let mut observed = Vec::new();
        receive_until(&output_receiver, &mut observed, |envelope| {
            envelope.kind == "command.ack" && envelope.payload["command_id"] == start_command_id
        });
        let active = receive_until(&output_receiver, &mut observed, |envelope| {
            envelope.kind == "snapshot" && envelope.payload["turn"]["state"] == "active"
        });
        started_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("Provider dispatch did not start");
        assert!(
            controller_state
                .flushed_commands
                .contains(&controller_state.start_command_id),
            "Start ACK was not flushed before the blocking Provider started"
        );

        let interrupt = RuntimeCommand::Interrupt {
            command_id: CommandId::new(interrupt_command_id).unwrap(),
            expected_revision: Revision(active.payload["revision"].as_u64().unwrap()),
        };
        input_sender
            .send(
                encode_command_jsonl(session_id, Some(turn_id), active.cursor, &interrupt)
                    .unwrap()
                    .into_bytes(),
            )
            .unwrap();
        receive_until(&output_receiver, &mut observed, |envelope| {
            envelope.kind == "command.ack" && envelope.payload["command_id"] == interrupt_command_id
        });
        let interrupting = receive_until(&output_receiver, &mut observed, |envelope| {
            envelope.kind == "snapshot" && envelope.payload["turn"]["state"] == "interrupting"
        });
        let last_public = observed
            .iter()
            .rev()
            .find_map(|frame| frame.sequence)
            .unwrap();
        assert!(last_public < interrupting.cursor);
        assert_eq!(interrupting.previous_event_sequence, Some(last_public));
        receive_until(&output_receiver, &mut observed, |envelope| {
            envelope.kind == "snapshot" && envelope.payload["turn"]["state"] == "interrupted"
        });

        drop(input_sender);
        eof_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("headless reader did not observe EOF");
    });
    let result = serve_headless(&mut runtime, &mut provider, input, &mut output);
    controller.join().unwrap();
    result.unwrap();
    assert!(state.was_cancelled());
    assert!(state.cancellation_observed.load(Ordering::SeqCst));
    assert!(
        state.interrupt_was_durable.load(Ordering::SeqCst),
        "cancellation became observable before TurnInterruptRequested was durable"
    );
    assert!(
        state.interrupt_ack_was_flushed.load(Ordering::SeqCst),
        "Interrupt ACK was not flushed before cancellation"
    );
    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Interrupted)
    );
    assert_eq!(
        runtime.projection().current_attempt().unwrap().outcome(),
        Some(codepursuit_core::ModelAttemptOutcome::OutcomeUnknown)
    );
}

#[test]
fn input_eof_does_not_cancel_an_in_flight_provider() {
    let directory = TestDirectory::new();
    let workspace_root = directory.path().join("workspace");
    std::fs::create_dir(&workspace_root).unwrap();
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new("jsonl-concurrent-eof-session").unwrap();
    let workspace_id = WorkspaceId::new("jsonl-concurrent-eof-workspace").unwrap();
    let descriptor = SessionDescriptor::new(target(), r#"{"mode":"headless"}"#).unwrap();
    let mut runtime = SessionRuntime::create(
        &database,
        &workspace_root,
        session_id.clone(),
        workspace_id,
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let attempt_id =
        ModelAttemptId::new(format!("{}:runtime:0:attempt:1", session_id.as_str())).unwrap();
    let start_command_id = "jsonl-eof-start";
    let flushed_commands = Arc::new(FlushedCommands::default());
    let state = Arc::new(BlockingProviderState {
        database,
        session_id: session_id.clone(),
        start_command_id: start_command_id.to_owned(),
        interrupt_command_id: "unused-interrupt".to_owned(),
        flushed_commands: Arc::clone(&flushed_commands),
        gate: Mutex::new(DispatchGate::default()),
        changed: Condvar::new(),
        cancellation_observed: AtomicBool::new(false),
        interrupt_was_durable: AtomicBool::new(false),
        interrupt_ack_was_flushed: AtomicBool::new(false),
    });
    let (started_sender, started_receiver) = mpsc::sync_channel(0);
    let mut provider = BlockingProvider {
        expected_attempt_id: attempt_id,
        state: Arc::clone(&state),
        started: started_sender,
    };
    let (input_sender, input_receiver) = mpsc::channel();
    let (eof_sender, eof_receiver) = mpsc::channel();
    let input = BufReader::new(ChannelReader::new(input_receiver, eof_sender));
    let (output_sender, output_receiver) = mpsc::channel();
    let mut output = ChannelWriter::new(output_sender, flushed_commands);
    let controller_state = Arc::clone(&state);
    let controller = std::thread::spawn(move || {
        let _release_on_drop = ReleaseOnDrop(Arc::clone(&controller_state));
        let turn_id = TurnId::new("jsonl-eof-turn").unwrap();
        let start = RuntimeCommand::StartTurn {
            attachments: Vec::new(),
            command_id: CommandId::new(start_command_id).unwrap(),
            expected_revision: Revision(0),
            turn_id: turn_id.clone(),
            input: "finish after the client disconnects".to_owned(),
        };
        input_sender
            .send(
                encode_command_jsonl(session_id, Some(turn_id), EventSequence(0), &start)
                    .unwrap()
                    .into_bytes(),
            )
            .unwrap();

        let mut observed = Vec::new();
        receive_until(&output_receiver, &mut observed, |envelope| {
            envelope.kind == "snapshot" && envelope.payload["turn"]["state"] == "active"
        });
        started_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("Provider dispatch did not start");
        drop(input_sender);
        eof_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("headless reader did not observe EOF");
        assert!(
            !controller_state.was_cancelled(),
            "EOF triggered cancellation"
        );
        controller_state.release();

        receive_until(&output_receiver, &mut observed, |envelope| {
            envelope.kind == "snapshot" && envelope.payload["turn"]["state"] == "committed"
        });
    });
    let result = serve_headless(&mut runtime, &mut provider, input, &mut output);
    controller.join().unwrap();
    result.unwrap();
    assert!(!state.was_cancelled());
    assert!(!state.cancellation_observed.load(Ordering::SeqCst));
    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Committed)
    );
}
