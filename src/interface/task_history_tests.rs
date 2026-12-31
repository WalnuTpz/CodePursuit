use super::*;
use crate::view::BackgroundTaskView;

fn task(index: usize, kind: &str, state: &str) -> BackgroundTaskView {
    BackgroundTaskView {
        task_id: format!("task-{index:04}"),
        launch: None,
        state: state.to_owned(),
        ready: state != "preparing",
        kind: kind.to_owned(),
        program: "check".to_owned(),
        cwd: None,
        timeout_ms: 120_000,
        terminal_json: (state == "completed").then(|| r#"{"outcome":"Applied"}"#.to_owned()),
        objective: (kind != "process").then(|| "\u{1}中".repeat(2048)),
        child_session_id: (kind != "process").then(|| format!("child-{index}")),
        model: None,
        effort: None,
    }
}

#[test]
fn escaped_mixed_task_history_is_readable_without_a_turn_and_bound_to_the_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir(&root).unwrap();
    let config =
        crate::ProductConfig::from_json(include_str!("../../examples/config.v2.json")).unwrap();
    let runtime = SessionRuntime::create(
        dir.path().join("session.db"),
        root,
        SessionId::new("mixed").unwrap(),
        codepursuit_protocol::WorkspaceId::new("workspace").unwrap(),
        &codepursuit_storage::SessionDescriptor::new(config.provider_target().clone(), "{}")
            .unwrap(),
        crate::BuiltinToolPolicy::ReadOnly,
        crate::SessionApproval::AllowOnce,
        crate::WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let mut view = runtime.product_view();
    view.background_tasks = (0..8)
        .map(|index| task(index, "coding", "completed"))
        .chain([
            task(8, "process", "running"),
            task(9, "research", "stop_requested"),
        ])
        .collect();
    let line = snapshot_jsonl_for_view(&mut view, EventSequence(0)).unwrap();
    assert!(line.len() < 1024);
    let envelope: InterfaceEnvelope = serde_json::from_str(&line).unwrap();
    assert_eq!(envelope.previous_event_sequence, Some(EventSequence(0)));
    let snapshot: RuntimeSnapshot = serde_json::from_value(envelope.payload).unwrap();
    assert!(snapshot.background_tasks.is_empty());
    let history = snapshot.background_task_history.unwrap();
    assert_eq!(history.total, 10);
    assert_eq!(history.active.len(), 2);
    let ItemSelector::BackgroundTasks {
        snapshot_id,
        start: 0,
    } = history.item
    else {
        panic!("expected a selector for the first group")
    };

    let query = |view: &ProductView, turn_id: Option<TurnId>, start, offset| {
        let line = encode_query_jsonl(
            view.session_id.clone(),
            turn_id,
            envelope.cursor,
            &InterfaceQuery::ReadItem {
                command_id: CommandId::new("read").unwrap(),
                item: ItemSelector::BackgroundTasks {
                    snapshot_id: snapshot_id.clone(),
                    start,
                },
                offset,
                limit: 16_384,
            },
        )?;
        serve_query_envelope(
            parse_envelope(&line)?,
            runtime.projection(),
            runtime.cursor(),
            view,
            &runtime,
        )
    };
    let mut rows = Vec::new();
    while rows.len() < history.total {
        let mut content = String::new();
        loop {
            let line = query(&view, None, rows.len() as u64, content.len() as u64).unwrap();
            assert!(line.len() <= MAX_INTERFACE_JSONL_BYTES);
            let reply: InterfaceEnvelope = serde_json::from_str(&line).unwrap();
            assert_eq!(reply.kind, "item.read");
            assert_eq!(reply.turn_id, None);
            assert_eq!(reply.cursor, envelope.cursor);
            content.push_str(reply.payload["content"].as_str().unwrap());
            assert_eq!(reply.payload["next_offset"], content.len());
            if reply.payload["done"] == true {
                break;
            }
        }
        let group: Vec<BackgroundTaskSnapshot> = serde_json::from_str(&content).unwrap();
        assert!(!group.is_empty());
        rows.extend(group);
    }
    assert_eq!(
        rows,
        view.background_tasks
            .iter()
            .map(BackgroundTaskSnapshot::from)
            .collect::<Vec<_>>()
    );
    assert!(matches!(
        query(&view, None, 10, 0),
        Err(InterfaceError::ItemNotFound)
    ));
    assert!(matches!(
        query(&view, Some(TurnId::new("other").unwrap()), 0, 0),
        Err(InterfaceError::TurnMismatch)
    ));

    view.background_tasks[8].state = "exited".to_owned();
    snapshot_jsonl_for_view(&mut view, EventSequence(0)).unwrap();
    assert!(matches!(
        query(&view, None, 0, 16_384),
        Err(InterfaceError::ItemUnavailable(_))
    ));
}

#[test]
fn short_tasks_stay_inline_until_they_need_multiple_groups() {
    let state = SessionState::new(SessionId::new("short").unwrap());
    let mut view = ProductView::new(&state, &[], EventSequence(0));
    view.background_tasks.push(task(0, "process", "exited"));
    let line = snapshot_jsonl_for_view(&mut view, EventSequence(0)).unwrap();
    let payload = serde_json::from_str::<InterfaceEnvelope>(&line)
        .unwrap()
        .payload;
    assert!(payload.get("background_task_history").is_none());
    assert_eq!(payload["background_tasks"][0]["program"], "check");
    view.background_tasks
        .extend((1..1500).map(|index| task(index, "process", "exited")));
    let line = snapshot_jsonl_for_view(&mut view, EventSequence(0)).unwrap();
    let payload = serde_json::from_str::<InterfaceEnvelope>(&line)
        .unwrap()
        .payload;
    let history = &payload["background_task_history"];
    assert_eq!(history["total"], 1500);
    assert_eq!(history["active"], serde_json::json!([]));
    let id = history["item"]["snapshot_id"].as_str().unwrap();
    let mut start = 0;
    while start < 1500 {
        let group = task_history::read_group(&view, id, start).unwrap();
        assert!(!group.is_empty());
        assert!(serde_json::to_vec(&group).unwrap().len() <= MAX_ITEM_READ_BYTES);
        for row in group {
            assert_eq!(row.task_id, format!("task-{start:04}"));
            start += 1;
        }
    }
    assert_eq!(start, 1500);
}

#[test]
fn short_active_task_stays_inline_when_observation_metadata_does_not_fit() {
    use codepursuit_core::{
        ProviderOutputObservation, ProviderTerminal, ReducerAction, ReducerCommand, reduce,
    };

    let mut state = SessionState::new(SessionId::new("limits").unwrap());
    let attempt_id = ModelAttemptId::new("attempt").unwrap();
    // The Turn ID appears twice in the frame and once more in the observation.
    // Only the inline task fits in the space left after omitting the observation.
    for action in [
        ReducerAction::StartTurn {
            turn_id: TurnId::new("t".repeat(64 * 1024 - 256)).unwrap(),
        },
        ReducerAction::StartModelAttempt {
            attempt_id: attempt_id.clone(),
        },
        ReducerAction::RecordProviderBatch {
            attempt_id,
            continuation_offer: None,
            observation: Some(ProviderOutputObservation::new(Vec::new(), 1, 7).unwrap()),
            assistant_items: Vec::new(),
            proposals: Vec::new(),
            usage: Vec::new(),
            diagnostics: Vec::new(),
            terminal: ProviderTerminal::abnormal_eof(),
        },
    ] {
        state = reduce(
            &state,
            ReducerCommand {
                expected_revision: state.revision(),
                action,
            },
        )
        .unwrap()
        .into_state();
    }
    let active = BackgroundTaskSnapshot::from(&task(0, "process", "running"));
    let line = snapshot_jsonl_with_background_tasks(&state, EventSequence(3), vec![active.clone()])
        .unwrap();
    assert!(line.len() <= MAX_INTERFACE_JSONL_BYTES);
    let envelope: InterfaceEnvelope = serde_json::from_str(&line).unwrap();
    let snapshot: RuntimeSnapshot = serde_json::from_value(envelope.payload).unwrap();
    assert!(snapshot.current_provider_observation_omitted);
    assert_eq!(snapshot.background_tasks, [active]);
    assert!(snapshot.background_task_history.is_none());
}
