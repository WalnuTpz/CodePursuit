use super::*;

#[test]
fn numbered_queue_clear_is_an_answer_and_keeps_the_queued_item() {
    let root = AutoReviewTestRoot(idle_runtime_root("literal-queue-choice"));
    let mut runtime = idle_runtime_in(&root.0);
    let question = prepare_question_with_choices(&mut runtime, &["keep", "/queue clear"]);
    let queued = runtime
        .enqueue_follow_up("next task".into(), Vec::new(), false)
        .unwrap();
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    ui.key_action(KeyCode::Char('2').into(), &mut runtime)
        .unwrap();
    assert_eq!(ui.input.as_str(), "/queue clear");
    let action = ui.key_action(KeyCode::Enter.into(), &mut runtime).unwrap();
    assert_eq!(
        runtime.follow_up_queue().unwrap(),
        std::slice::from_ref(&queued)
    );
    assert_eq!(ui.follow_ups.front().unwrap().queue_id, queued.queue_id);
    let OwnerAction::Command {
        command:
            RuntimeCommand::UserResponse {
                command_id,
                tool_call_id,
                intent_digest,
                answer,
                ..
            },
        ..
    } = action
    else {
        panic!("Enter must submit the selected answer");
    };
    assert_eq!(tool_call_id, question);
    assert_eq!(answer, "/queue clear");
    runtime
        .user_response_step(command_id, tool_call_id, intent_digest, answer)
        .unwrap();
    ui.state_changed(&runtime, runtime.cursor()).unwrap();
    assert!(ui.pending_interaction().is_none());
    assert_eq!(runtime.follow_up_queue().unwrap(), [queued]);
}

#[test]
fn editing_a_numbered_answer_does_not_turn_it_into_a_queue_command() {
    let root = AutoReviewTestRoot(idle_runtime_root("edited-queue-choice"));
    let mut runtime = idle_runtime_in(&root.0);
    prepare_question_with_choices(&mut runtime, &["/queue clear", "skip"]);
    let queued = runtime
        .enqueue_follow_up("keep me".into(), Vec::new(), false)
        .unwrap();
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    for code in [KeyCode::Char('1'), KeyCode::Char(' '), KeyCode::Backspace] {
        ui.key_action(code.into(), &mut runtime).unwrap();
    }
    assert_eq!(ui.input.as_str(), "/queue clear");
    let action = ui.key_action(KeyCode::Enter.into(), &mut runtime).unwrap();
    assert_eq!(runtime.follow_up_queue().unwrap(), [queued]);
    assert!(matches!(
        action,
        OwnerAction::Command {
            command: RuntimeCommand::UserResponse { answer, .. },
            ..
        } if answer == "/queue clear"
    ));
}

#[test]
fn selected_answer_prefix_survives_history_and_uncommitted_response_restore() {
    let root = AutoReviewTestRoot(idle_runtime_root("literal-answer-prefix"));
    let mut runtime = idle_runtime_in(&root.0);
    let choice = "/answer /steer 继续检查";
    prepare_question_with_choices(&mut runtime, &[choice, "skip"]);
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    ui.key_action(KeyCode::Char('1').into(), &mut runtime)
        .unwrap();
    ui.key_action(KeyCode::Up.into(), &mut runtime).unwrap();
    assert_ne!(ui.input.as_str(), choice);
    ui.key_action(KeyCode::Down.into(), &mut runtime).unwrap();
    for attempt in 0..2 {
        assert_eq!(ui.input.as_str(), choice);
        assert!(matches!(
            ui.key_action(KeyCode::Enter.into(), &mut runtime).unwrap(),
            OwnerAction::Command {
                command: RuntimeCommand::UserResponse { answer, .. },
                ..
            } if answer == choice
        ));
        if attempt == 0 {
            assert!(ui.restore_pending_user_response(&runtime).is_some());
        }
    }
}

#[test]
fn typing_the_same_queue_command_after_erasing_a_choice_still_clears() {
    let root = AutoReviewTestRoot(idle_runtime_root("explicit-queue-clear"));
    let mut runtime = idle_runtime_in(&root.0);
    let question = prepare_question_with_choices(&mut runtime, &["/queue clear", "skip"]);
    runtime
        .enqueue_follow_up("discard me".into(), Vec::new(), false)
        .unwrap();
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    ui.key_action(KeyCode::Char('1').into(), &mut runtime)
        .unwrap();
    assert_eq!(ui.input.as_str(), "/queue clear");
    ui.key_action(
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
        &mut runtime,
    )
    .unwrap();
    assert!(ui.input.is_empty());
    for ch in "/queue clear".chars() {
        ui.key_action(KeyCode::Char(ch).into(), &mut runtime)
            .unwrap();
    }
    assert!(matches!(
        ui.key_action(KeyCode::Enter.into(), &mut runtime).unwrap(),
        OwnerAction::Ignore
    ));
    assert!(runtime.follow_up_queue().unwrap().is_empty());
    assert!(ui.follow_ups.is_empty());
    assert_eq!(ui.pending_interaction().unwrap().tool_call_id, question);
}

#[test]
fn up_recalls_slash_guidance_as_a_restorable_draft() {
    let root = AutoReviewTestRoot(idle_runtime_root("up-slash-guidance"));
    let mut runtime = idle_runtime_in(&root.0);
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    ui.insert("/steer /tmp/a 需要检查");
    ui.key_action(KeyCode::Enter.into(), &mut runtime).unwrap();
    let text = "/tmp/a 需要检查";
    assert_eq!(runtime.follow_up_queue().unwrap()[0].input, text);
    ui.key_action(KeyCode::Up.into(), &mut runtime).unwrap();
    assert_eq!(ui.input.as_str(), text);
    assert!(runtime.follow_up_queue().unwrap().is_empty());
    ui.key_action(KeyCode::Esc.into(), &mut runtime).unwrap();
    assert!(ui.input.is_empty());
    ui.key_action(KeyCode::F(5).into(), &mut runtime).unwrap();
    assert_eq!(ui.input.as_str(), text);
    assert_eq!(ui.input_cursor, text.len());
    ui.save_input_draft(&mut runtime).unwrap();
    assert_eq!(runtime.input_draft().unwrap().unwrap().input, text);
    assert!(runtime.projection().current_turn().is_none());
}

#[test]
fn enter_sends_a_numbered_mention_without_completing_a_file_name() {
    let root = AutoReviewTestRoot(idle_runtime_root("literal-mention"));
    let mut runtime = idle_runtime_in(&root.0);
    prepare_question_with_choices(&mut runtime, &["@he", "skip"]);
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    ui.workspace_files = Arc::new(vec!["hello.py".to_owned()]);
    ui.key_action(KeyCode::Char('1').into(), &mut runtime)
        .unwrap();
    assert!(matches!(
        ui.key_action(KeyCode::Enter.into(), &mut runtime).unwrap(),
        OwnerAction::Command {
            command: RuntimeCommand::UserResponse { answer, .. },
            ..
        } if answer == "@he"
    ));
}
