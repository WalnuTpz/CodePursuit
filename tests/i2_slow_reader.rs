#[allow(dead_code)]
#[path = "support/scripted_tools.rs"]
mod scripted_tools;

use codepursuit::{
    InterfaceEnvelope, MAX_DURABLE_BATCH_EVENTS, MAX_INTERFACE_JSONL_BYTES, Product, ProductConfig,
    RuntimeCommand, SessionRuntime, WORKSPACE_READ_OPERATION, durable_batch, encode_command_jsonl,
    serve_headless,
};
use codepursuit_platform::ProcessCancellation;
use codepursuit_protocol::{CommandId, DurableEvent, EventSequence, Revision, SessionId, TurnId};
use scripted_tools::ScriptedProvider;
use serde_json::json;
use std::io::{self, BufReader, Cursor, Read, Write};
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

fn open(root: &Path) -> Product {
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let config = json!({
        "schema_version": 2,
        "database_path": root.join("session.db"),
        "workspace_root": workspace,
        "session_id": "slow-reader",
        "workspace_id": "fixture",
        "provider": {
            "kind": "custom", "origin": "http://127.0.0.1:1", "base_path": "/v1",
            "destination_fingerprint": "fixture", "api_revision": "fixture",
            "model": "fixture", "transport_options_fingerprint": "fixture",
            "api_surface": "chat_completions"
        },
        "builtin_policy": "read_only", "approval_policy": "allow_once",
        "instruction_policy": "disabled", "egress": {"expires_at_unix_ms": u64::MAX}
    });
    Product::open_or_create(
        ProductConfig::from_json(&config.to_string()).unwrap(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap()
}

fn start(runtime: &SessionRuntime) -> String {
    let revision = runtime.projection().revision();
    let turn_id = TurnId::new(format!("turn-{}", revision.0)).unwrap();
    encode_command_jsonl(
        runtime.projection().session_id().clone(),
        Some(turn_id.clone()),
        runtime.cursor(),
        &RuntimeCommand::StartTurn {
            command_id: CommandId::new(format!("start-{}", revision.0)).unwrap(),
            expected_revision: revision,
            turn_id,
            input: "回答一次".to_owned(),
            attachments: vec![],
        },
    )
    .unwrap()
}

fn observe(cursor: EventSequence) -> String {
    encode_command_jsonl(
        SessionId::new("slow-reader").unwrap(),
        None,
        cursor,
        &RuntimeCommand::Observe {
            command_id: CommandId::new(format!("observe-{}", cursor.0)).unwrap(),
        },
    )
    .unwrap()
}

fn frames(bytes: &[u8]) -> Vec<InterfaceEnvelope> {
    bytes
        .split_inclusive(|b| *b == b'\n')
        .map(|line| {
            assert!(line.ends_with(b"\n"));
            assert!(line.len() <= MAX_INTERFACE_JSONL_BYTES);
            serde_json::from_slice(line).unwrap()
        })
        .collect()
}

#[test]
fn eof_during_a_start_frame_never_dispatches_even_if_the_json_is_complete() {
    let directory = tempfile::tempdir().unwrap();
    let mut product = open(directory.path());
    let runtime = product.parts_mut().0;
    let mut provider = ScriptedProvider::default();
    let request = start(runtime);
    for cut in [request.find('回').unwrap() + 1, request.len() - 1] {
        let input = Cursor::new(request.as_bytes()[..cut].to_vec());
        let mut output = Vec::new();
        serve_headless(runtime, &mut provider, input, &mut output).unwrap();
        assert_eq!(provider.requests.len(), 0, "dispatched at byte {cut}");
        assert_eq!(runtime.cursor(), EventSequence(0));
        let rejected = frames(&output);
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].kind, "problem");
        assert_eq!(rejected[0].payload["cause_class"], "malformed_input");
    }
}

// Accept short writes until the reader closes partway through the next line.
struct ClosingReader {
    lines_left: usize,
    bytes: Vec<u8>,
}

impl Write for ClosingReader {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if self.lines_left == 0 && !self.bytes.is_empty() && !self.bytes.ends_with(b"\n") {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let chunk = &buffer[..buffer.len().min(17)];
        let count = if let Some(index) = chunk.iter().position(|b| *b == b'\n') {
            self.lines_left -= 1;
            index + 1
        } else {
            chunk.len()
        };
        self.bytes.extend_from_slice(&chunk[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn broken_ack_does_not_dispatch_and_fragmented_duplicate_start_executes_once() {
    let directory = tempfile::tempdir().unwrap();
    let mut product = open(directory.path());
    let runtime = product.parts_mut().0;
    let mut provider = ScriptedProvider::default();
    let request = start(runtime);
    let mut closed = ClosingReader {
        lines_left: 0,
        bytes: vec![],
    };
    let error = serve_headless(
        runtime,
        &mut provider,
        Cursor::new(request.clone()),
        &mut closed,
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert!(!closed.bytes.is_empty() && !closed.bytes.contains(&b'\n'));
    assert!(provider.requests.is_empty());
    assert_eq!(runtime.cursor(), EventSequence(0));

    let input = BufReader::with_capacity(1, Cursor::new(request.repeat(2)));
    let mut output = Vec::new();
    serve_headless(runtime, &mut provider, input, &mut output).unwrap();
    let received = frames(&output);
    assert_eq!(
        received.iter().filter(|f| f.kind == "command.ack").count(),
        1
    );
    assert!(
        received
            .iter()
            .any(|f| f.payload["code"] == "interface.revision_conflict")
    );
    assert_eq!(provider.requests.len(), 1);
    let last = received.iter().rfind(|f| f.kind == "snapshot").unwrap();
    assert_eq!(last.payload["turn"]["state"], "committed");
}

#[test]
fn a_partial_second_batch_resumes_from_the_last_complete_event_even_with_a_repeated_ack() {
    let directory = tempfile::tempdir().unwrap();
    let mut product = open(directory.path());
    let runtime = product.parts_mut().0;
    let mut provider = ScriptedProvider::default();
    for _ in 0..14 {
        let input = Cursor::new(start(runtime));
        serve_headless(runtime, &mut provider, input, &mut io::sink()).unwrap();
    }
    // Internal journal records also use sequence numbers. Compare the exact public subsequence.
    let expected: Vec<_> = runtime
        .records()
        .iter()
        .flat_map(|tx| tx.events())
        .filter_map(|event| event.durable_event_envelope())
        .map(|event| event.sequence)
        .collect();
    assert!(expected.len() > MAX_DURABLE_BATCH_EVENTS);
    let first_batch = durable_batch(
        runtime.records(),
        EventSequence(0),
        MAX_DURABLE_BATCH_EVENTS,
    )
    .unwrap();
    assert_eq!(first_batch.jsonl.lines().count(), 64);
    assert!(first_batch.has_more);
    let latest = runtime.cursor();
    let mut closed = ClosingReader {
        lines_left: 1 + MAX_DURABLE_BATCH_EVENTS,
        bytes: vec![],
    };
    let input = Cursor::new(observe(EventSequence(0)));
    let error = serve_headless(runtime, &mut provider, input, &mut closed).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    drop(product);

    let end = closed.bytes.iter().rposition(|b| *b == b'\n').unwrap() + 1;
    assert!(end < closed.bytes.len());
    let first = frames(&closed.bytes[..end]);
    assert_eq!(first[0].kind, "command.ack");
    assert_eq!(first[0].cursor, latest);
    let saved = first.last().unwrap().sequence.unwrap();
    assert_eq!(saved, expected[MAX_DURABLE_BATCH_EVENTS - 1]);
    assert!(saved < latest);

    let mut product = open(directory.path());
    let runtime = product.parts_mut().0;
    let mut output = Vec::new();
    serve_headless(
        runtime,
        &mut provider,
        Cursor::new(observe(saved).repeat(2)),
        &mut output,
    )
    .unwrap();
    let responses = frames(&output);
    let (resumed, repeated) = responses.split_at(responses.len() / 2);
    assert_eq!(resumed[0].kind, "command.ack");
    assert_eq!(resumed, repeated);
    let delivered: Vec<_> = first
        .iter()
        .chain(resumed)
        .filter_map(|f| {
            f.sequence
                .inspect(|&sequence| assert_eq!(f.cursor, sequence))
        })
        .collect();
    assert_eq!(delivered, expected);
    let last = resumed.last().unwrap();
    assert_eq!(last.kind, "snapshot");
    assert_eq!(last.cursor, latest);
    assert_eq!(runtime.cursor(), latest);
    assert_eq!(provider.requests.len(), 14);
}

// Each read supplies exactly one control message, so the writer can tell when
// the first interrupt has reached the bounded owner queue.
struct Controls {
    commands: mpsc::Receiver<String>,
    read: mpsc::Sender<()>,
}

impl Read for Controls {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let command = match self.commands.recv_timeout(Duration::from_secs(5)) {
            Ok(command) => command,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(0),
            Err(mpsc::RecvTimeoutError::Timeout) => return Err(io::ErrorKind::TimedOut.into()),
        };
        out[..command.len()].copy_from_slice(command.as_bytes());
        self.read.send(()).unwrap();
        Ok(command.len())
    }
}

struct SlowReader {
    commands: Option<mpsc::Sender<String>>,
    read: mpsc::Receiver<()>,
    bytes: Vec<u8>,
}

impl Write for SlowReader {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.bytes.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.commands.is_none() {
            return Ok(());
        }
        let received = frames(&self.bytes);
        let snapshot = received.last().unwrap();
        if snapshot.kind != "snapshot" || snapshot.payload["turn"]["state"] != "active" {
            return Ok(());
        }
        let interrupt = encode_command_jsonl(
            snapshot.session_id.clone(),
            snapshot.turn_id.clone(),
            snapshot.cursor,
            &RuntimeCommand::Interrupt {
                command_id: CommandId::new("stop").unwrap(),
                expected_revision: Revision(snapshot.payload["revision"].as_u64().unwrap()),
            },
        )
        .unwrap();
        let commands = self.commands.take().unwrap();
        commands.send(interrupt.clone()).unwrap();
        commands.send(interrupt).unwrap();
        commands.send(observe(snapshot.cursor)).unwrap();

        // The first message queues, the second waits to enqueue. Until the
        // owner can flush, the input reader must not consume the third.
        self.read.recv_timeout(Duration::from_secs(5)).unwrap();
        self.read.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            self.read.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        Ok(())
    }
}

#[test]
fn queued_interrupt_precedes_a_late_tool_proposal_when_the_reader_resumes() {
    let directory = tempfile::tempdir().unwrap();
    let mut product = open(directory.path());
    let runtime = product.parts_mut().0;
    std::fs::write(directory.path().join("workspace/input.txt"), "fixture").unwrap();
    let mut provider = ScriptedProvider::default();
    provider.calls.push_back((
        WORKSPACE_READ_OPERATION,
        json!({"schema_version": 1, "path": "input.txt", "line_count": 1}),
    ));
    let (commands, pending) = mpsc::channel();
    let (read, progress) = mpsc::channel();
    let input = BufReader::new(Cursor::new(start(runtime)).chain(Controls {
        commands: pending,
        read,
    }));
    let mut output = SlowReader {
        commands: Some(commands),
        read: progress,
        bytes: vec![],
    };
    serve_headless(runtime, &mut provider, input, &mut output).unwrap();

    let received = frames(&output.bytes);
    let acks: Vec<_> = received
        .iter()
        .filter(|f| f.kind == "command.ack")
        .map(|f| f.payload["command_id"].as_str().unwrap())
        .collect();
    assert_eq!(acks.len(), 3);
    assert_eq!(acks[..2], ["start-0", "stop"]);
    assert!(acks[2].starts_with("observe-"));
    assert!(
        received
            .iter()
            .any(|f| f.payload["code"] == "interface.revision_conflict")
    );
    let last = received.last().unwrap();
    assert_eq!(last.kind, "snapshot");
    assert_eq!(last.payload["turn"]["state"], "interrupted");
    assert_eq!(last.cursor, runtime.cursor());
    assert!(
        runtime
            .records()
            .iter()
            .flat_map(|tx| tx.events())
            .filter_map(|event| event.durable_event_envelope())
            .all(|event| !matches!(event.event, DurableEvent::EffectExecutionStarted(_)))
    );
    assert_eq!(provider.requests.len(), 1);
}

#[test]
fn escaped_reads_split_the_batch_at_one_mib_before_the_event_limit() {
    let directory = tempfile::tempdir().unwrap();
    let mut product = open(directory.path());
    let runtime = product.parts_mut().0;
    let mut provider = ScriptedProvider::default();
    for index in 0..5 {
        let path = format!("escaped-{index}.txt");
        std::fs::write(
            directory.path().join("workspace").join(&path),
            // Each byte expands to six JSON bytes, still below the per-frame limit.
            "\u{1}".repeat(20 * 1024),
        )
        .unwrap();
        provider.calls.push_back((
            WORKSPACE_READ_OPERATION,
            json!({"schema_version": 1, "path": path, "line_count": 1}),
        ));
        let input = Cursor::new(start(runtime));
        serve_headless(runtime, &mut provider, input, &mut io::sink()).unwrap();
    }
    assert_eq!(provider.requests.len(), 10);
    let first = durable_batch(
        runtime.records(),
        EventSequence(0),
        MAX_DURABLE_BATCH_EVENTS,
    )
    .unwrap();
    assert!(first.has_more);
    assert!(first.jsonl.len() <= 1024 * 1024);
    assert!(frames(first.jsonl.as_bytes()).len() < MAX_DURABLE_BATCH_EVENTS);
    let tail = durable_batch(runtime.records(), first.cursor, MAX_DURABLE_BATCH_EVENTS).unwrap();
    let next = tail.jsonl.split_inclusive('\n').next().unwrap();
    assert!(first.jsonl.len() + next.len() > 1024 * 1024);
    assert!(!tail.has_more);
    assert_eq!(tail.cursor, runtime.cursor());
}
