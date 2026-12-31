#[allow(dead_code)]
#[path = "support/scripted_tools.rs"]
mod scripted_tools;

use codepursuit::{
    INTERFACE_PROTOCOL_V1, InterfaceEnvelope, MAX_DURABLE_BATCH_EVENTS, MAX_INTERFACE_JSONL_BYTES,
    Product, ProductConfig, RuntimeCommand, SessionRuntime, WORKSPACE_READ_OPERATION,
    durable_batch, encode_command_jsonl, serve_headless,
};
use codepursuit_core::{
    AuthorizationDecision, EffectRecovery, PlannedEffect, RuntimeDriver, SessionState,
    TurnTerminalState,
};
use codepursuit_platform::ProcessCancellation;
use codepursuit_protocol::{
    ApprovalDecision, CanonicalToolOutcome, CommandId, DurableEvent, DurableEventEnvelope,
    EffectDisposition, EffectId, EffectOutcome, EventSequence, MAX_TOOL_RESULT_BYTES, SessionId,
    TimestampSource, ToolResultContent, TurnId,
};
use codepursuit_storage::SqliteRuntimeJournal;
use codepursuit_testkit::{
    DeterministicClock, DeterministicIds, FakeEffectExecutor, FakeEffectStep, FakeJournal,
    FakeToolPlanner, RecordingAuthorizer, ScriptedApproval,
};
use scripted_tools::ScriptedProvider;
use serde_json::json;
use std::collections::VecDeque;
use std::io::{self, Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[test]
fn b13_durable_batch_delivers_every_sequence_for_a_64k_escaped_tool_result() {
    let result = "\u{1}".repeat(MAX_TOOL_RESULT_BYTES);
    let mut journal = FakeJournal::new(
        SessionState::new(SessionId::new("b13-large-session").unwrap()),
        DeterministicClock::new(1_000, 1, TimestampSource::new("b13-clock").unwrap()).unwrap(),
        DeterministicIds::new("b13-journal").unwrap(),
    );
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([("fixture.read", json!({}))]),
        ..Default::default()
    };
    let mut planner = FakeToolPlanner::single(
        "fixture.read",
        "{}",
        vec!["fixture:read".to_owned()],
        Vec::new(),
        EffectId::new("b13-effect").unwrap(),
        EffectRecovery::SafeRetry,
    );
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut executor = FakeEffectExecutor::single(EffectOutcome::Applied, result.clone());
    let mut ids = DeterministicIds::new("b13-runtime").unwrap();
    assert_eq!(
        RuntimeDriver::default()
            .run_turn(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut ids,
                TurnId::new("b13-large-turn").unwrap(),
                "read the fixture",
            )
            .unwrap(),
        TurnTerminalState::Committed
    );
    assert_eq!(executor.call_count(), 1);

    let expected: Vec<_> = journal
        .records()
        .iter()
        .flat_map(|transaction| transaction.events())
        .filter_map(|event| event.durable_event_envelope())
        .collect();
    assert!(expected.iter().any(|event| {
        matches!(
            &event.event,
            DurableEvent::EffectOutcomeRecorded(payload)
                if matches!(payload.result.as_ref().map(|result| result.content()),
                    Some(ToolResultContent::Text(text)) if text == &result)
        ) && serde_json::to_string(event).unwrap().len() > MAX_INTERFACE_JSONL_BYTES
    }));

    let mut cursor = EventSequence(0);
    let mut delivered = Vec::new();
    loop {
        let batch = durable_batch(journal.records(), cursor, MAX_DURABLE_BATCH_EVENTS)
            .expect("every legal durable event must be deliverable");
        for line in batch.jsonl.split_inclusive('\n') {
            assert!(line.len() <= MAX_INTERFACE_JSONL_BYTES);
            let envelope: InterfaceEnvelope = serde_json::from_str(line).unwrap();
            assert!(envelope.required);
            assert!(matches!(
                envelope.kind.as_str(),
                "event.durable" | "event.durable_reference"
            ));
            assert_eq!(envelope.sequence, Some(envelope.cursor));
            delivered.push(envelope);
        }
        if !batch.has_more {
            break;
        }
        assert!(batch.cursor.0 > cursor.0, "a non-final batch must advance");
        cursor = batch.cursor;
    }

    assert_eq!(delivered.len(), expected.len());
    for (envelope, original) in delivered.iter().zip(&expected) {
        assert_eq!(envelope.sequence, Some(original.sequence));
        assert_eq!(envelope.session_id, original.session_id);
        assert_eq!(envelope.turn_id.as_ref(), Some(&original.turn_id));
        if envelope.kind == "event.durable" {
            assert_eq!(envelope.payload, serde_json::to_value(original).unwrap());
        } else {
            assert_eq!(envelope.payload["item"]["kind"], "event");
            assert_eq!(envelope.payload["item"]["sequence"], original.sequence.0);
        }
    }
    assert!(
        delivered
            .iter()
            .any(|envelope| envelope.kind == "event.durable_reference")
    );
}

const SESSION: &str = "b13-sqlite-session";
const FIRST_TURN: &str = "b13-sqlite-first-turn";
const FIRST_EFFECT: &str = "b13-first-effect";
const SECOND_EFFECT: &str = "b13-second-effect";
const SECOND_RESULT: &str = "the second effect has a different result";

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-b13-headless-{}-{}",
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

struct ProductFixture {
    // Close the Product and its SQLite handles before deleting the directory.
    product: Option<Product>,
    directory: TestDirectory,
    config: String,
}

impl ProductFixture {
    fn new() -> Self {
        let directory = TestDirectory::new();
        let workspace = directory.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let config = json!({
            "schema_version": 2,
            "database_path": directory.path().join("session.db"),
            "workspace_root": workspace,
            "session_id": SESSION,
            "workspace_id": "b13-workspace",
            "provider": {
                "kind": "custom", "origin": "http://127.0.0.1:1", "base_path": "/v1",
                "destination_fingerprint": "b13-fixture", "account_profile": "b13-fixture",
                "api_revision": "fixture", "model": "b13-fixture",
                "transport_options_fingerprint": "b13-fixture",
                "api_surface": "chat_completions"
            },
            "builtin_policy": "read_only", "approval_policy": "allow_once",
            "instruction_policy": "disabled", "egress": {"expires_at_unix_ms": u64::MAX}
        })
        .to_string();
        let mut fixture = Self {
            product: None,
            directory,
            config,
        };
        fixture.reopen();
        fixture
    }

    fn reopen(&mut self) {
        drop(self.product.take());
        self.product = Some(
            Product::open_or_create(
                ProductConfig::from_json(&self.config).unwrap(),
                ProcessCancellation::default(),
                |_| {},
            )
            .unwrap(),
        );
    }

    fn runtime(&mut self) -> &mut SessionRuntime {
        self.product.as_mut().unwrap().parts_mut().0
    }
}

fn mixed_tool_result() -> String {
    // Keep the same 64 KiB and control-byte count as the real MCP acceptance
    // input, replacing seven ASCII bytes with two multibyte scalars.
    let result = format!(
        "{}{}中🙂",
        "\u{1}".repeat(13_060),
        "Z".repeat(52_476 - "中🙂".len()),
    );
    assert_eq!(result.len(), MAX_TOOL_RESULT_BYTES);
    assert_eq!(result.bytes().filter(|byte| *byte == 1).count(), 13_060);
    let mcp_reply = json!({
        "jsonrpc": "2.0", "id": 1,
        "result": {"content": [{"type": "text", "text": &result}],
                   "isError": false, "resultType": "complete"}
    });
    assert!(serde_json::to_string(&mcp_reply).unwrap().len() < MAX_INTERFACE_JSONL_BYTES);
    result
}

fn populated_fixture() -> (ProductFixture, String) {
    let mut fixture = ProductFixture::new();
    let result = mixed_tool_result();
    drop(fixture.product.take());
    let mut journal = SqliteRuntimeJournal::open(
        fixture.directory.path().join("session.db"),
        SessionId::new(SESSION).unwrap(),
    )
    .unwrap();
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([("fixture.read", json!({}))]),
        ..Default::default()
    };
    let mut planner = FakeToolPlanner::ordered(
        "fixture.read",
        "{}",
        vec!["fixture:read".to_owned()],
        Vec::new(),
        vec![
            PlannedEffect::new(
                EffectId::new(FIRST_EFFECT).unwrap(),
                EffectRecovery::SafeRetry,
            ),
            PlannedEffect::new(
                EffectId::new(SECOND_EFFECT).unwrap(),
                EffectRecovery::SafeRetry,
            ),
        ],
    );
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut executor = FakeEffectExecutor::scripted(vec![
        FakeEffectStep::returned(EffectOutcome::Applied, result.clone()),
        FakeEffectStep::returned(EffectOutcome::Applied, SECOND_RESULT),
    ]);
    let mut ids = DeterministicIds::new("b13-sqlite-runtime").unwrap();
    assert_eq!(
        RuntimeDriver::default()
            .run_turn(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut ids,
                TurnId::new(FIRST_TURN).unwrap(),
                "read the synthetic fixture",
            )
            .unwrap(),
        TurnTerminalState::Committed
    );
    assert_eq!(executor.call_count(), 2);
    assert_eq!(provider.requests.len(), 2);
    drop(journal);
    fixture.reopen();
    (fixture, result)
}

fn durable_events(runtime: &SessionRuntime) -> Vec<DurableEventEnvelope> {
    runtime
        .records()
        .iter()
        .flat_map(|transaction| transaction.events())
        .filter_map(|event| event.durable_event_envelope())
        .collect()
}

fn output_envelopes(output: &[u8]) -> Vec<InterfaceEnvelope> {
    std::str::from_utf8(output)
        .unwrap()
        .split_inclusive('\n')
        .map(|line| {
            assert!(line.ends_with('\n'));
            assert!(line.len() <= MAX_INTERFACE_JSONL_BYTES);
            serde_json::from_str(line).unwrap()
        })
        .collect()
}

fn run_headless(
    runtime: &mut SessionRuntime,
    provider: &mut ScriptedProvider,
    request: String,
) -> Vec<InterfaceEnvelope> {
    let mut output = Vec::new();
    serve_headless(
        runtime,
        provider,
        Cursor::new(request.into_bytes()),
        &mut output,
    )
    .unwrap();
    output_envelopes(&output)
}

fn observe_request(cursor: EventSequence) -> String {
    encode_command_jsonl(
        SessionId::new(SESSION).unwrap(),
        None,
        cursor,
        &RuntimeCommand::Observe {
            command_id: CommandId::new("b13-observe").unwrap(),
        },
    )
    .unwrap()
}

fn event_query(
    session: &str,
    turn: Option<&str>,
    cursor: EventSequence,
    sequence: EventSequence,
    offset: u64,
    limit: u64,
) -> String {
    format!(
        "{}\n",
        json!({
            "protocol": INTERFACE_PROTOCOL_V1, "kind": "command.read_item",
            "required": true, "session_id": session, "turn_id": turn,
            "sequence": null, "cursor": cursor.0,
            "payload": {"command_id": "b13-read", "item": {"kind": "event", "sequence": sequence.0},
                        "offset": offset, "limit": limit}
        })
    )
}

fn read_event_page(
    runtime: &mut SessionRuntime,
    provider: &mut ScriptedProvider,
    request: String,
) -> InterfaceEnvelope {
    let responses = run_headless(runtime, provider, request);
    assert_eq!(responses.len(), 1);
    responses.into_iter().next().unwrap()
}

fn read_complete_event(
    runtime: &mut SessionRuntime,
    provider: &mut ScriptedProvider,
    original: &DurableEventEnvelope,
) {
    let serialized = serde_json::to_string(original).unwrap();
    let cursor = runtime.cursor();
    let mut offset = 0_u64;
    let mut contents = String::new();
    loop {
        let page = read_event_page(
            runtime,
            provider,
            event_query(
                original.session_id.as_str(),
                Some(original.turn_id.as_str()),
                cursor,
                original.sequence,
                offset,
                16_384,
            ),
        );
        assert_eq!(page.kind, "item.read");
        assert_eq!(page.payload["item"]["kind"], "event");
        assert_eq!(page.payload["item"]["sequence"], original.sequence.0);
        assert_eq!(page.payload["offset"], offset);
        let next = page.payload["next_offset"].as_u64().unwrap();
        let content = page.payload["content"].as_str().unwrap();
        assert_eq!(next - offset, content.len() as u64);
        assert_eq!(content, &serialized[offset as usize..next as usize]);
        contents.push_str(content);
        if page.payload["done"].as_bool().unwrap() {
            assert_eq!(next as usize, serialized.len());
            break;
        }
        assert!(next > offset);
        offset = next;
    }
    assert_eq!(contents, serialized);
    let reconstructed: DurableEventEnvelope = serde_json::from_str(&contents).unwrap();
    assert_eq!(&reconstructed, original);
    assert_eq!(runtime.cursor(), cursor);
}

#[test]
fn b13_sqlite_headless_pages_each_original_multi_effect_event_and_historical_turn() {
    let (mut fixture, result) = populated_fixture();
    let mut provider = ScriptedProvider::default();
    let original = durable_events(fixture.runtime());
    let recorded: Vec<_> = original
        .iter()
        .filter_map(|event| match &event.event {
            DurableEvent::EffectOutcomeRecorded(payload) => Some((event, payload)),
            _ => None,
        })
        .collect();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].1.effect_id.as_str(), FIRST_EFFECT);
    assert_eq!(
        recorded[0].1.result.as_ref().unwrap().content().as_str(),
        result
    );
    assert_eq!(recorded[1].1.effect_id.as_str(), SECOND_EFFECT);
    assert_eq!(
        recorded[1].1.result.as_ref().unwrap().content().as_str(),
        SECOND_RESULT
    );
    let first_effect = (*recorded[0].0).clone();
    let second_effect = (*recorded[1].0).clone();
    let final_outcome = original
        .iter()
        .find(|event| matches!(event.event, DurableEvent::ToolOutcomeCommitted(_)))
        .unwrap()
        .clone();
    let DurableEvent::ToolOutcomeCommitted(payload) = &final_outcome.event else {
        unreachable!()
    };
    let CanonicalToolOutcome::Effects(effects) = &payload.outcome else {
        panic!("the committed tool outcome must retain both effects")
    };
    let [
        EffectDisposition::Observed(first),
        EffectDisposition::Observed(second),
    ] = effects.effects()
    else {
        panic!("both effects must be observed in order")
    };
    assert_eq!(first.effect_id.as_str(), FIRST_EFFECT);
    assert_eq!(first.result.as_ref().unwrap().content().as_str(), result);
    assert_eq!(second.effect_id.as_str(), SECOND_EFFECT);
    assert_eq!(
        second.result.as_ref().unwrap().content().as_str(),
        SECOND_RESULT
    );

    let full_line = InterfaceEnvelope {
        protocol: INTERFACE_PROTOCOL_V1.to_owned(),
        kind: "event.durable".to_owned(),
        required: true,
        session_id: first_effect.session_id.clone(),
        turn_id: Some(first_effect.turn_id.clone()),
        sequence: Some(first_effect.sequence),
        previous_event_sequence: None,
        cursor: first_effect.sequence,
        payload: serde_json::to_value(&first_effect).unwrap(),
    };
    assert!(serde_json::to_string(&full_line).unwrap().len() + 1 > MAX_INTERFACE_JSONL_BYTES);
    let batch = durable_batch(
        fixture.runtime().records(),
        EventSequence(0),
        MAX_DURABLE_BATCH_EVENTS,
    )
    .unwrap();
    assert!(
        !batch.has_more,
        "the fixture keeps surrounding events in one batch"
    );
    let emitted = run_headless(
        fixture.runtime(),
        &mut provider,
        observe_request(EventSequence(0)),
    );
    assert_eq!(emitted[0].kind, "command.ack");
    assert_eq!(emitted.last().unwrap().kind, "snapshot");
    let delivered: Vec<_> = emitted
        .iter()
        .filter(|event| {
            matches!(
                event.kind.as_str(),
                "event.durable" | "event.durable_reference"
            )
        })
        .collect();
    assert_eq!(delivered.len(), original.len());
    let mut previous = EventSequence(0);
    for (line, event) in delivered.iter().zip(&original) {
        assert_eq!(line.previous_event_sequence, Some(previous));
        previous = event.sequence;
        assert!(line.required);
        assert_eq!(line.session_id, event.session_id);
        assert_eq!(line.turn_id.as_ref(), Some(&event.turn_id));
        assert_eq!(line.sequence, Some(event.sequence));
        assert_eq!(line.cursor, event.sequence);
        if line.kind == "event.durable" {
            assert_eq!(line.payload, serde_json::to_value(event).unwrap());
        } else {
            assert_eq!(
                line.payload["item"],
                json!({"kind": "event", "sequence": event.sequence.0})
            );
            assert_eq!(
                line.payload["event_kind"],
                serde_json::to_value(&event.event).unwrap()["kind"]
            );
        }
    }
    assert_eq!(
        emitted.last().unwrap().previous_event_sequence,
        Some(previous)
    );
    let reference_index = delivered
        .iter()
        .position(|line| line.sequence == Some(first_effect.sequence))
        .unwrap();
    assert_eq!(delivered[reference_index].kind, "event.durable_reference");
    assert_eq!(delivered[reference_index - 1].kind, "event.durable");
    assert_eq!(delivered[reference_index + 1].kind, "event.durable");
    assert_eq!(
        delivered
            .iter()
            .find(|line| line.sequence == Some(second_effect.sequence))
            .unwrap()
            .kind,
        "event.durable"
    );
    assert_eq!(
        delivered
            .iter()
            .find(|line| line.sequence == Some(final_outcome.sequence))
            .unwrap()
            .kind,
        "event.durable_reference"
    );

    for event in [&first_effect, &second_effect, &final_outcome] {
        read_complete_event(fixture.runtime(), &mut provider, event);
    }
    assert!(provider.requests.is_empty());

    let serialized = serde_json::to_string(&first_effect).unwrap();
    let emoji_offset = serialized.find('🙂').unwrap();
    let offset = emoji_offset - 16_383;
    assert!(serialized.is_char_boundary(offset));
    let cursor = fixture.runtime().cursor();
    let page = read_event_page(
        fixture.runtime(),
        &mut provider,
        event_query(
            SESSION,
            Some(FIRST_TURN),
            cursor,
            first_effect.sequence,
            offset as u64,
            16_384,
        ),
    );
    assert_eq!(page.kind, "item.read");
    assert_eq!(page.payload["next_offset"], emoji_offset as u64);
    let scalar = read_event_page(
        fixture.runtime(),
        &mut provider,
        event_query(
            SESSION,
            Some(FIRST_TURN),
            cursor,
            first_effect.sequence,
            emoji_offset as u64,
            4,
        ),
    );
    assert_eq!(scalar.kind, "item.read");
    assert_eq!(scalar.payload["content"], "🙂");
    for (offset, limit, code) in [
        (
            emoji_offset as u64 + 1,
            4,
            "interface.invalid_item_read_offset",
        ),
        (emoji_offset as u64, 1, "interface.invalid_item_read_limit"),
        (
            serialized.len() as u64 + 1,
            4,
            "interface.invalid_item_read_offset",
        ),
    ] {
        let response = read_event_page(
            fixture.runtime(),
            &mut provider,
            event_query(
                SESSION,
                Some(FIRST_TURN),
                cursor,
                first_effect.sequence,
                offset,
                limit,
            ),
        );
        assert_eq!(response.kind, "problem");
        assert_eq!(response.payload["code"], code);
    }

    let non_public = fixture
        .runtime()
        .records()
        .iter()
        .flat_map(|transaction| transaction.events())
        .find(|event| event.durable_event_envelope().is_none())
        .unwrap()
        .sequence();
    scripted_tools::run(fixture.runtime(), &mut provider);
    assert_eq!(provider.requests.len(), 1);
    let current_turn = fixture
        .runtime()
        .projection()
        .current_turn()
        .unwrap()
        .id()
        .clone();
    assert_ne!(current_turn.as_str(), FIRST_TURN);
    let current_cursor = fixture.runtime().cursor();
    read_complete_event(fixture.runtime(), &mut provider, &first_effect);
    for (session, turn, sequence, request_cursor, code) in [
        (
            "other-session",
            FIRST_TURN,
            first_effect.sequence,
            current_cursor,
            "interface.session_mismatch",
        ),
        (
            SESSION,
            current_turn.as_str(),
            first_effect.sequence,
            current_cursor,
            "interface.turn_mismatch",
        ),
        (
            SESSION,
            FIRST_TURN,
            EventSequence(u64::MAX),
            current_cursor,
            "interface.item_not_found",
        ),
        (
            SESSION,
            FIRST_TURN,
            non_public,
            current_cursor,
            "interface.item_not_found",
        ),
        (
            SESSION,
            FIRST_TURN,
            first_effect.sequence,
            cursor,
            "interface.cursor_stale",
        ),
        (
            SESSION,
            FIRST_TURN,
            first_effect.sequence,
            EventSequence(current_cursor.0 + 1),
            "interface.cursor_ahead",
        ),
    ] {
        let response = read_event_page(
            fixture.runtime(),
            &mut provider,
            event_query(session, Some(turn), request_cursor, sequence, 0, 16_384),
        );
        assert_eq!(response.kind, "problem");
        assert_eq!(response.payload["code"], code);
    }
    let before_reopen = fixture.runtime().records().to_vec();
    fixture.reopen();
    assert_eq!(fixture.runtime().records(), before_reopen.as_slice());
    read_complete_event(fixture.runtime(), &mut provider, &final_outcome);
    assert_eq!(
        provider.requests.len(),
        1,
        "queries and reopen must not resend to the Provider"
    );
    assert_eq!(fixture.runtime().records(), before_reopen.as_slice());
}

#[test]
fn b13_ascii_workspace_read_is_delivered_inline() {
    let mut fixture = ProductFixture::new();
    std::fs::write(
        fixture.directory.path().join("workspace/ascii.txt"),
        "A".repeat(MAX_TOOL_RESULT_BYTES),
    )
    .unwrap();
    let mut provider = ScriptedProvider {
        calls: VecDeque::from([(
            WORKSPACE_READ_OPERATION,
            json!({"schema_version": 1, "path": "ascii.txt", "line_count": 1}),
        )]),
        ..Default::default()
    };
    scripted_tools::run(fixture.runtime(), &mut provider);
    assert_eq!(provider.requests.len(), 2);
    let events = durable_events(fixture.runtime());
    let read = events.iter().find_map(|event| match &event.event {
        DurableEvent::EffectOutcomeRecorded(payload) => payload.result.as_ref(),
        _ => None,
    });
    let read = read.expect("the real workspace.read effect must finish");
    assert!(read.content().as_str().contains(&"A".repeat(50_000)));
    assert!(read.content().as_str().len() <= MAX_TOOL_RESULT_BYTES);

    let output = run_headless(
        fixture.runtime(),
        &mut provider,
        observe_request(EventSequence(0)),
    );
    let delivered: Vec<_> = output
        .iter()
        .filter(|line| {
            matches!(
                line.kind.as_str(),
                "event.durable" | "event.durable_reference"
            )
        })
        .collect();
    assert_eq!(delivered.len(), events.len());
    for (line, event) in delivered.iter().zip(&events) {
        assert_eq!(line.kind, "event.durable");
        assert_eq!(line.sequence, Some(event.sequence));
        assert_eq!(line.payload, serde_json::to_value(event).unwrap());
    }
    assert_eq!(provider.requests.len(), 2);
}

#[derive(Clone, Copy)]
enum OutputFailure {
    Write,
    Flush,
}

struct FailingOutput {
    mode: OutputFailure,
    bytes: Vec<u8>,
    saw_reference: bool,
}

impl Write for FailingOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes
            .windows(b"\"kind\":\"event.durable_reference\"".len())
            .any(|window| window == b"\"kind\":\"event.durable_reference\"")
        {
            self.saw_reference = true;
            if matches!(self.mode, OutputFailure::Write) {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "b13 durable write failed",
                ));
            }
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.saw_reference && matches!(self.mode, OutputFailure::Flush) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "b13 durable flush failed",
            ));
        }
        Ok(())
    }
}

fn assert_failed_delivery_reopens_from_client_cursor(mode: OutputFailure) {
    let (mut fixture, _) = populated_fixture();
    let original = durable_events(fixture.runtime());
    let reference_index = original
        .iter()
        .position(|event| {
            matches!(&event.event, DurableEvent::EffectOutcomeRecorded(payload)
                if payload.effect_id.as_str() == FIRST_EFFECT)
        })
        .unwrap();
    let client_cursor = original[reference_index - 1].sequence;
    let before = fixture.runtime().records().to_vec();
    let mut provider = ScriptedProvider::default();
    let mut output = FailingOutput {
        mode,
        bytes: Vec::new(),
        saw_reference: false,
    };
    let error = serve_headless(
        fixture.runtime(),
        &mut provider,
        Cursor::new(observe_request(client_cursor).into_bytes()),
        &mut output,
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert!(
        output.saw_reference,
        "the failure must occur during durable delivery"
    );
    if matches!(mode, OutputFailure::Write) {
        assert_eq!(error.to_string(), "b13 durable write failed");
        let acknowledged = output_envelopes(&output.bytes);
        assert_eq!(acknowledged.len(), 1);
        assert_eq!(acknowledged[0].kind, "command.ack");
    } else {
        assert_eq!(error.to_string(), "b13 durable flush failed");
        let written = output_envelopes(&output.bytes);
        assert!(
            written
                .iter()
                .any(|line| line.kind == "event.durable_reference")
        );
        assert_eq!(written.last().unwrap().kind, "snapshot");
    }
    assert_eq!(fixture.runtime().records(), before.as_slice());
    assert!(provider.requests.is_empty());

    fixture.reopen();
    assert_eq!(fixture.runtime().records(), before.as_slice());
    let replay = run_headless(
        fixture.runtime(),
        &mut provider,
        observe_request(client_cursor),
    );
    let delivered: Vec<_> = replay
        .iter()
        .filter(|line| {
            matches!(
                line.kind.as_str(),
                "event.durable" | "event.durable_reference"
            )
        })
        .map(|line| line.sequence.unwrap())
        .collect();
    let expected: Vec<_> = original
        .iter()
        .filter(|event| event.sequence > client_cursor)
        .map(|event| event.sequence)
        .collect();
    assert_eq!(delivered, expected);
    assert_eq!(replay.last().unwrap().kind, "snapshot");
    assert!(provider.requests.is_empty());
    assert_eq!(fixture.runtime().records(), before.as_slice());
}

#[test]
fn b13_headless_write_failure_propagates_and_reopens_from_client_cursor() {
    assert_failed_delivery_reopens_from_client_cursor(OutputFailure::Write);
}

#[test]
fn b13_headless_flush_failure_propagates_and_reopens_from_client_cursor() {
    assert_failed_delivery_reopens_from_client_cursor(OutputFailure::Flush);
}
