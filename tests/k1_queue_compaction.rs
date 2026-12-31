//! Drive both real terminal clients through automatic compaction and reopen the journal.
#![cfg(unix)]

use codepursuit_core::{ContextCompactionRejection, ReducerEvent, SemanticLedgerEntry};
use codepursuit_protocol::SessionId;
use codepursuit_storage::SqliteRuntimeJournal;
use std::process::Command;

#[test]
fn cli_pauses_on_rejected_queue_head() {
    check_queue("run", false);
}

#[test]
fn tui_pauses_on_rejected_queue_head() {
    check_queue("tui", false);
}

#[test]
fn cli_continues_after_accepting_compacted_queue_head() {
    check_queue("run", true);
}

#[test]
fn tui_continues_after_accepting_compacted_queue_head() {
    check_queue("tui", true);
}

fn check_queue(client: &str, fits: bool) {
    let root = tempfile::tempdir().unwrap();
    let output = Command::new("python3")
        .args(["-B", "tests/support/queue_compaction.py"])
        .arg(env!("CARGO_BIN_EXE_codepursuit"))
        .arg(root.path())
        .arg(client)
        .arg(if fits { "accept" } else { "reject" })
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let ids: [String; 2] = serde_json::from_slice(&output.stdout).unwrap();
    let journal = SqliteRuntimeJournal::open_read_only(
        root.path().join("session.db"),
        SessionId::new("queue").unwrap(),
    )
    .unwrap();
    let inputs: Vec<_> = journal
        .ledger()
        .iter()
        .filter_map(|entry| match entry {
            SemanticLedgerEntry::UserInputAccepted { input, .. } => Some(input.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(journal.projection().context_epoch().0, u64::from(fits));
    for id in &ids {
        assert_eq!(journal.queued_input_accepted(id).unwrap(), fits);
    }
    let queue = journal.follow_up_queue().unwrap();
    if fits {
        assert_eq!(
            inputs,
            [
                "first task",
                "second task",
                "summarize the parts",
                "last task"
            ]
        );
        assert!(queue.is_empty());
        return;
    }
    assert_eq!(inputs, ["first task", "second task"]);
    let failures: Vec<_> = journal
        .records()
        .iter()
        .flat_map(|transaction| transaction.events())
        .filter_map(|record| match record.event() {
            ReducerEvent::FailedContextCompactionRecorded { rejection, .. } => Some(*rejection),
            _ => None,
        })
        .collect();
    assert_eq!(
        failures,
        [ContextCompactionRejection::CandidateContextBudgetExceeded]
    );
    assert_eq!(queue.len(), 2);
    assert_eq!(queue[0].queue_id, ids[0]);
    assert_eq!(queue[1].queue_id, ids[1]);
    assert_eq!(queue[0].input, "summarize the parts");
    assert_eq!(queue[1].input, "last task");
    assert_eq!(queue[0].captured_attachments.len(), 5);
    for (index, captured) in queue[0].captured_attachments.iter().enumerate() {
        assert_eq!(captured.path().as_str(), format!("part-{index}.txt"));
        let bytes = journal
            .read_cas_blob(root.path().join("session.db.cas"), captured.blob())
            .unwrap();
        let mut expected = format!("queued-part-{index}").into_bytes();
        expected.resize(60_000, b'x');
        assert!(bytes == expected, "queued attachment {index} changed");
    }
}
