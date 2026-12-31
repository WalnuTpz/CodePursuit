use super::*;

#[test]
fn split_focus_report_does_not_stop_a_hidden_draft() {
    let now = Instant::now();
    let writing = DecisionFrame::Dictation(dictation::Phase::Writing(now));
    let mut pending = None;
    let mut key = |code: KeyCode| {
        FocusPrefix::decode(
            &mut pending,
            Some(TuiInput::Observed(
                Event::Key(code.into()),
                writing.displayed(false),
            )),
            now,
        )
    };
    assert!(key(KeyCode::Esc).iter().all(Option::is_none));
    assert!(key(KeyCode::Char('[')).iter().all(Option::is_none));
    assert!(matches!(
        key(KeyCode::Char('O')),
        [None, None, Some(TuiInput::Terminal(Event::FocusLost))]
    ));
}

#[test]
fn split_focus_report_can_span_a_new_question_without_rebinding_keys() {
    let now = Instant::now();
    let question = DecisionFrame::Question(now);
    let mut pending = None;
    let mut key = |code: KeyCode, frame| {
        FocusPrefix::decode(
            &mut pending,
            Some(TuiInput::Observed(Event::Key(code.into()), frame)),
            now,
        )
    };
    for last in ['O', 'x'] {
        assert!(
            key(KeyCode::Esc, DecisionFrame::Ordinary)
                .iter()
                .all(Option::is_none)
        );
        assert!(
            key(KeyCode::Char('['), question)
                .iter()
                .all(Option::is_none)
        );
        let inputs = key(KeyCode::Char(last), question);
        if last == 'O' {
            assert!(matches!(
                inputs,
                [None, None, Some(TuiInput::Terminal(Event::FocusLost))]
            ));
        } else {
            assert!(matches!(inputs, [
                Some(TuiInput::Observed(Event::Key(_), DecisionFrame::Ordinary)),
                Some(TuiInput::Observed(Event::Key(_), first)),
                Some(TuiInput::Observed(Event::Key(_), second))
            ] if first == question && second == question));
        }
    }
    for last in ['I', 'x'] {
        assert!(key(KeyCode::Esc, question).iter().all(Option::is_none));
        assert!(
            key(KeyCode::Char('['), question)
                .iter()
                .all(Option::is_none)
        );
        let inputs = key(KeyCode::Char(last), DecisionFrame::Ordinary);
        if last == 'I' {
            assert!(matches!(
                inputs,
                [None, None, Some(TuiInput::Terminal(Event::FocusGained))]
            ));
        } else {
            assert!(matches!(inputs, [
                Some(TuiInput::Observed(Event::Key(_), first)),
                Some(TuiInput::Observed(Event::Key(_), second)),
                Some(TuiInput::Observed(Event::Key(_), DecisionFrame::Ordinary))
            ] if first == question && second == question));
        }
    }
    assert!(matches!(
        key(KeyCode::Esc, DecisionFrame::Approval(now)),
        [
            None,
            None,
            Some(TuiInput::Observed(
                Event::Key(_),
                DecisionFrame::Approval(_)
            ))
        ]
    ));
}

#[test]
fn delayed_escape_cannot_clear_a_follow_up_after_the_turn_ends() {
    let root = AutoReviewTestRoot(idle_runtime_root("late-turn-escape"));
    let mut runtime = idle_runtime_in(&root.0);
    runtime
        .start_turn_step(
            CommandId::new("busy").unwrap(),
            TurnId::new("busy").unwrap(),
            "work".to_owned(),
            Vec::new(),
        )
        .unwrap();
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    ui.insert("keep this follow-up");
    let original = ui.composer_draft_snapshot();
    let now = Instant::now();
    let mut pending = None;
    let esc = TuiInput::OrdinaryEscape(escape_target(&ui.view));
    assert!(
        FocusPrefix::decode(&mut pending, Some(esc), now)
            .iter()
            .all(Option::is_none)
    );
    runtime
        .interrupt_idle(CommandId::new("end").unwrap(), &mut NoRequests)
        .unwrap();
    ui.state_changed(&runtime, runtime.cursor()).unwrap();
    assert!(!turn_in_progress(&runtime));
    assert_eq!(ui.decision_frame(), DecisionFrame::Ordinary);
    let deadline = pending.as_ref().unwrap().deadline;
    let [Some(held), None, None] = FocusPrefix::decode(&mut pending, None, deadline) else {
        panic!("Esc must be released at the deadline");
    };
    ui.action(held, &mut runtime).unwrap();
    assert_eq!(ui.composer_draft_snapshot(), original);
    ui.action(TuiInput::OrdinaryEscape(EscapeTarget::Idle), &mut runtime)
        .unwrap();
    assert!(ui.input.is_empty());
}

#[test]
fn delayed_escape_cannot_clear_a_draft_after_explicit_compaction() {
    use codepursuit_core::{RuntimePortError, RuntimeStep};

    let root = AutoReviewTestRoot(idle_runtime_root("late-compact-escape"));
    let mut runtime = idle_runtime_in(&root.0);
    for label in ["first", "second"] {
        record_plan_answer(&mut runtime, label, label, &[(label, "done")]);
    }
    let RuntimeStep::ProviderDispatch { attempt_id, .. } = runtime
        .compact_context_step(CommandId::new("compact").unwrap(), None)
        .unwrap()
    else {
        panic!("expected a summary request");
    };
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    ui.insert("KEEP-42");
    assert!(turn_in_progress(&runtime));
    let held = TuiInput::OrdinaryEscape(escape_target(&ui.view));

    runtime
        .complete_provider_step(attempt_id, Err(RuntimePortError::new("summary failed")))
        .unwrap_err();
    ui.state_changed(&runtime, runtime.cursor()).unwrap();
    assert!(!turn_in_progress(&runtime));
    ui.action(held, &mut runtime).unwrap();
    assert_eq!(ui.input.as_str(), "KEEP-42");
}

#[test]
fn escape_dismisses_only_the_current_completion_even_during_a_turn() {
    let root = AutoReviewTestRoot(idle_runtime_root("dismiss-completion"));
    let mut runtime = idle_runtime_in(&root.0);
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    ui.insert("请检查 @he");
    ui.workspace_files = Arc::new(vec!["hello.py".to_owned()]);
    assert!(ui.completion_menu_active());
    assert!(matches!(
        ui.key_action(KeyCode::Esc.into(), &mut runtime).unwrap(),
        OwnerAction::Ignore
    ));
    assert_eq!(ui.input.as_str(), "请检查 @he");
    assert!(!ui.completion_menu_active());
    ui.insert("l");
    assert!(ui.completion_menu_active());
    runtime
        .start_turn_step(
            CommandId::new("busy").unwrap(),
            TurnId::new("busy").unwrap(),
            "work".to_owned(),
            Vec::new(),
        )
        .unwrap();
    ui.state_changed(&runtime, runtime.cursor()).unwrap();
    assert!(matches!(
        ui.key_action(KeyCode::Esc.into(), &mut runtime).unwrap(),
        OwnerAction::Ignore
    ));
    assert_eq!(ui.input.as_str(), "请检查 @hel");
    assert!(!ui.completion_menu_active());
    assert!(matches!(
        ui.key_action(KeyCode::Esc.into(), &mut runtime).unwrap(),
        OwnerAction::Command {
            command: RuntimeCommand::Interrupt { .. },
            ..
        }
    ));
}

#[test]
fn restore_cleared_composer_preserves_cursor_attachments_and_kill_buffer() {
    let root = AutoReviewTestRoot(idle_runtime_root("restore-cleared"));
    let mut runtime = idle_runtime_in(&root.0);
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    ui.insert_paste("中文\n继续");
    ui.input_cursor = "中文\n继".len();
    ui.attachments.push(whole_attachment("hello.py"));
    ui.kill_buffer = "previous".to_owned();
    let original = ui.composer_draft_snapshot();
    for clear in [
        KeyCode::Esc.into(),
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
    ] {
        ui.key_action(clear, &mut runtime).unwrap();
        assert!(ui.input.is_empty() && ui.attachments.is_empty());
        ui.key_action(KeyCode::F(5).into(), &mut runtime).unwrap();
        assert_eq!(ui.composer_draft_snapshot(), original);
        assert_eq!(ui.kill_buffer, "previous");
    }
    ui.key_action(KeyCode::Esc.into(), &mut runtime).unwrap();
    ui.insert("new");
    ui.key_action(KeyCode::F(5).into(), &mut runtime).unwrap();
    assert_eq!(ui.input.as_str(), "new");
    assert!(ui.attachments.is_empty());
}

#[test]
fn question_starts_empty_and_only_the_answer_reaches_the_turn() {
    let root = AutoReviewTestRoot(idle_runtime_root("separate-answer"));
    let mut runtime = idle_runtime_in(&root.0);
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    ui.insert("追问正文");
    ui.input_cursor = "追问".len();
    ui.attachments.push(whole_attachment("hello.py"));
    let original = ui.composer_draft_snapshot();
    prepare_pending_question(&mut runtime);
    ui.state_changed(&runtime, runtime.cursor()).unwrap();
    assert!(ui.input.is_empty());
    assert_eq!(ui.input_cursor, 0);
    ui.action(
        TuiInput::Terminal(Event::Paste("只答问题".into())),
        &mut runtime,
    )
    .unwrap();
    ui.state_changed(&runtime, runtime.cursor()).unwrap();
    assert_eq!(ui.composer_draft_snapshot(), original);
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
    } = ui.key_action(KeyCode::Enter.into(), &mut runtime).unwrap()
    else {
        panic!("expected answer");
    };
    assert_eq!(answer, "只答问题");
    runtime
        .user_response_step(command_id, tool_call_id, intent_digest, answer)
        .unwrap();
    ui.state_changed(&runtime, runtime.cursor()).unwrap();
    assert_eq!(ui.composer_draft_snapshot(), original);
    assert_eq!(ui.input_cursor, "追问".len());
}

#[test]
fn reopening_a_question_keeps_the_saved_follow_up_out_of_the_answer_field() {
    let root = AutoReviewTestRoot(idle_runtime_root("reopen-answer"));
    let mut runtime = idle_runtime_in(&root.0);
    let attachments = vec![whole_attachment("hello.py")];
    runtime
        .save_input_draft("追问".into(), attachments.clone())
        .unwrap();
    prepare_pending_question(&mut runtime);
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    assert!(ui.input.is_empty());
    assert!(ui.render_snapshot().attachments.is_empty());
    ui.key_action(KeyCode::Char('2').into(), &mut runtime)
        .unwrap();
    assert_eq!(ui.input.as_str(), "careful");
    ui.save_input_draft(&mut runtime).unwrap();
    let saved = runtime.input_draft().unwrap().unwrap();
    assert_eq!(saved.input, "追问");
    assert_eq!(saved.attachments, attachments);
}

fn buffered(event: Event, ui: &TuiAdapter) -> TuiInput {
    TuiInput::Observed(event, ui.render_snapshot().decision.displayed(true))
}

fn finish_answer(
    ui: &mut TuiAdapter,
    runtime: &mut SessionRuntime,
    enter: TuiInput,
    expected: &str,
) {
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
    } = ui.action(enter, runtime).unwrap()
    else {
        panic!("missing answer")
    };
    assert_eq!(answer, expected);
    runtime
        .user_response_step(command_id, tool_call_id, intent_digest, answer)
        .unwrap();
    ui.state_changed(runtime, runtime.cursor()).unwrap();
}

#[test]
fn closing_an_approval_discards_its_buffered_keys_and_paste() {
    let root = AutoReviewTestRoot(idle_runtime_root("approval-stale-keys"));
    let mut runtime = idle_runtime_in(&root.0);
    runtime
        .start_turn_step(
            CommandId::new("busy").unwrap(),
            TurnId::new("busy").unwrap(),
            "work".to_owned(),
            Vec::new(),
        )
        .unwrap();
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    ui.insert("KEEP-42");
    let original = ui.composer_draft_snapshot();
    let prompt = coding_child_approval(runtime.projection().session_id().clone());
    ui.coding_child_prompt_changed(&runtime, CodingChildPromptUpdate::changed(Some(prompt)))
        .unwrap();
    ui.key_action(KeyCode::F(2).into(), &mut runtime).unwrap();
    let displayed = ui.decision_frame();
    assert!(matches!(displayed, DecisionFrame::Approval(_)));

    // Esc and the next input can both be read before the composer is visible.
    let observed = |event| TuiInput::Observed(event, displayed);
    ui.action(observed(Event::Key(KeyCode::Esc.into())), &mut runtime)
        .unwrap();
    assert_eq!(ui.decision_frame(), DecisionFrame::Ordinary);
    for event in [
        Event::Paste("approval-only".into()),
        Event::Key(KeyCode::Enter.into()),
        Event::Key(KeyCode::Backspace.into()),
        Event::Key(KeyCode::Char('y').into()),
        Event::Key(KeyCode::Char('n').into()),
        Event::Key(KeyCode::Esc.into()),
    ] {
        assert!(matches!(
            ui.action(observed(event), &mut runtime).unwrap(),
            OwnerAction::Ignore
        ));
        assert!(ui.approval_waiting());
        assert_eq!(ui.composer_draft_snapshot(), original);
    }
    ui.action(
        buffered(Event::Key(KeyCode::Char('!').into()), &ui),
        &mut runtime,
    )
    .unwrap();
    assert_eq!(ui.input.as_str(), "KEEP-42!");
}

#[test]
fn queued_answer_events_cannot_send_or_edit_the_restored_follow_up() {
    let root = AutoReviewTestRoot(idle_runtime_root("question-enter"));
    let mut runtime = idle_runtime_in(&root.0);
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    ui.insert("请检查 原稿");
    ui.input_cursor = "请检查 原".len();
    ui.attachments.push(whole_attachment("hello.py"));
    let original = ui.composer_draft_snapshot();
    prepare_pending_question(&mut runtime);
    ui.state_changed(&runtime, runtime.cursor()).unwrap();
    ui.action(
        buffered(Event::Paste("answer-only".into()), &ui),
        &mut runtime,
    )
    .unwrap();
    let enter = || buffered(Event::Key(KeyCode::Enter.into()), &ui);
    let (first, repeat) = (enter(), enter());
    let late = buffered(Event::Paste("late-paste".into()), &ui);
    finish_answer(&mut ui, &mut runtime, first, "answer-only");
    assert!(matches!(
        ui.action(repeat, &mut runtime).unwrap(),
        OwnerAction::Ignore
    ));
    ui.action(late, &mut runtime).unwrap();
    assert_eq!(ui.composer_draft_snapshot(), original);
    assert!(runtime.follow_up_queue().unwrap().is_empty());
}

#[test]
fn incoming_question_does_not_take_buffered_composer_text_or_paste() {
    let root = AutoReviewTestRoot(idle_runtime_root("question-paste"));
    let mut runtime = idle_runtime_in(&root.0);
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    ui.insert("追问");
    let key = buffered(Event::Key(KeyCode::Char('x').into()), &ui);
    let paste = buffered(Event::Paste("追问粘贴".into()), &ui);
    prepare_pending_question(&mut runtime);
    ui.state_changed(&runtime, runtime.cursor()).unwrap();
    ui.action(paste, &mut runtime).unwrap();
    ui.action(key, &mut runtime).unwrap();
    assert_eq!(ui.input.as_str(), "");
    assert_eq!(ui.composer_draft_snapshot().0.as_str(), "追问");
}

#[test]
fn expired_child_note_can_close_when_the_parent_asks_a_question() {
    let root = AutoReviewTestRoot(idle_runtime_root("question-expired-note"));
    let mut runtime = idle_runtime_in(&root.0);
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    ui.insert("follow-up");
    let prompt = coding_child_approval(runtime.projection().session_id().clone());
    ui.coding_child_prompt_changed(&runtime, CodingChildPromptUpdate::changed(Some(prompt)))
        .unwrap();
    for code in [KeyCode::F(2), KeyCode::Char('r')] {
        ui.action(buffered(Event::Key(code.into()), &ui), &mut runtime)
            .unwrap();
    }
    ui.action(buffered(Event::Paste("note".into()), &ui), &mut runtime)
        .unwrap();
    ui.coding_child_prompt_changed(&runtime, CodingChildPromptUpdate::changed(None))
        .unwrap();
    prepare_pending_question(&mut runtime);
    ui.state_changed(&runtime, runtime.cursor()).unwrap();
    assert!(ui.approval_note_draft.as_ref().unwrap().expired);

    let snapshot = ui.render_snapshot();
    let mut renderer = render::Renderer::with_interactions(Arc::clone(&ui.mailbox.interactions));
    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|frame| renderer.render(frame, &snapshot))
        .unwrap();
    let visible = ui.mailbox.interactions.lock().unwrap().composer.is_some();
    assert!(!visible);
    let displayed = snapshot.decision.displayed(visible);
    let esc = TuiInput::Observed(Event::Key(KeyCode::Esc.into()), displayed);
    ui.action(esc, &mut runtime).unwrap();
    assert!(
        ui.approval_note_draft.is_none(),
        "Esc was lost on {displayed:?}"
    );
    ui.action(
        TuiInput::Observed(Event::Paste("late note".into()), displayed),
        &mut runtime,
    )
    .unwrap();
    assert!(ui.input.is_empty());
    ui.insert("parent answer");
    let enter = buffered(Event::Key(KeyCode::Enter.into()), &ui);
    finish_answer(&mut ui, &mut runtime, enter, "parent answer");
    assert_eq!(ui.input.as_str(), "follow-up");
}

#[test]
fn interrupted_background_note_never_becomes_an_answer() {
    let root = AutoReviewTestRoot(idle_runtime_root("question-note"));
    let mut runtime = idle_runtime_in(&root.0);
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    let task_id = "coding-task-0123456789abcdef01234567";
    let prompt = coding_child_approval(runtime.projection().session_id().clone());
    runtime.queue_background_coding_prompt_for_test(crate::coding_tasks::CodingTaskPrompt {
        binding: crate::coding_tasks::CodingTaskPromptBinding {
            task_id: task_id.to_owned(),
            child_attempt_id: codepursuit_protocol::ModelAttemptId::new("child-attempt").unwrap(),
            planned_effect_ids: vec![codepursuit_protocol::EffectId::new("child-effect").unwrap()],
            child: prompt.binding.clone(),
        },
        prompt,
    });
    crate::owner::present_background_coding_prompt_updates(&mut runtime, &mut ui).unwrap();
    ui.focus_background_coding_approval(&runtime, task_id)
        .unwrap();
    ui.key_action(KeyCode::Char('r').into(), &mut runtime)
        .unwrap();
    ui.action(
        buffered(Event::Paste("note-only".into()), &ui),
        &mut runtime,
    )
    .unwrap();
    assert_eq!(ui.approval_note_draft.as_ref().unwrap().text, "note-only");
    let key = buffered(Event::Key(KeyCode::Char('n').into()), &ui);
    let paste = buffered(Event::Paste("late-note".into()), &ui);
    let enter = buffered(Event::Key(KeyCode::Enter.into()), &ui);
    prepare_pending_question(&mut runtime);
    ui.state_changed(&runtime, runtime.cursor()).unwrap();
    for event in [key, paste, enter] {
        assert!(matches!(
            ui.action(event, &mut runtime).unwrap(),
            OwnerAction::Ignore
        ));
    }
    assert_eq!(
        ui.suspended_background_coding_notes[task_id].text,
        "note-only"
    );
    assert_eq!(ui.input.as_str(), "");
    assert!(ui.pending_user_response.is_none());
    ui.insert("parent answer");
    let enter = buffered(Event::Key(KeyCode::Enter.into()), &ui);
    finish_answer(&mut ui, &mut runtime, enter, "parent answer");
    ui.focus_background_coding_approval(&runtime, task_id)
        .unwrap();
    assert_eq!(ui.approval_note_draft.as_ref().unwrap().text, "note-only");
}

#[test]
fn switching_sessions_keeps_the_focused_terminal_quiet() {
    let root = AutoReviewTestRoot(idle_runtime_root("focused-session-switch"));
    let mut runtime = idle_runtime_in(&root.0);
    let mut ui = adapter(&[]);
    ui.notifications = notifications::TuiNotifications::new(true);
    ui.initial_state(&runtime).unwrap();
    ui.action(TuiInput::Terminal(Event::FocusGained), &mut runtime)
        .unwrap();

    runtime.new_session().unwrap();
    ui.session_changed(&runtime, None).unwrap();
    prepare_pending_question(&mut runtime);
    let pending = runtime.product_view().runtime;
    assert!(
        !ui.notifications
            .state_changed(None, &pending, None, Instant::now())
    );

    ui.action(TuiInput::Terminal(Event::FocusLost), &mut runtime)
        .unwrap();
    assert!(
        !ui.notifications
            .state_changed(None, &pending, None, Instant::now())
    );
    assert!(
        ui.notifications
            .coding_child_prompt(ApprovalId::new("next").unwrap())
    );
}

#[test]
fn changed_question_identity_starts_at_the_top_with_its_own_input() {
    let root = AutoReviewTestRoot(idle_runtime_root("next-question"));
    let mut runtime = idle_runtime_in(&root.0);
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    ui.insert("original");
    prepare_pending_question(&mut runtime);
    ui.state_changed(&runtime, runtime.cursor()).unwrap();
    for change in ["turn", "call", "digest"] {
        let turn = Arc::make_mut(&mut ui.view).runtime.turn.as_mut().unwrap();
        let question = turn.pending_interaction.as_mut().unwrap();
        match change {
            "turn" => turn.turn_id = TurnId::new("earlier-turn").unwrap(),
            "call" => question.tool_call_id = ToolCallId::new("earlier-call").unwrap(),
            _ => question.intent_digest = "earlier-digest".to_owned(),
        }
        ui.sync_answer_focus();
        ui.insert("previous answer");
        ui.inspector_scroll = 7;
        ui.sync_answer_focus();
        assert_eq!(ui.input.as_str(), "previous answer");
        assert_eq!(ui.inspector_scroll, 7);
        let late = buffered(Event::Paste("old answer".into()), &ui);
        let enter = buffered(Event::Key(KeyCode::Enter.into()), &ui);
        ui.state_changed(&runtime, runtime.cursor()).unwrap();
        ui.action(late, &mut runtime).unwrap();
        assert_eq!(ui.input.as_str(), "");
        ui.insert("new answer");
        assert!(matches!(
            ui.action(enter, &mut runtime).unwrap(),
            OwnerAction::Ignore
        ));
        assert_eq!(ui.input.as_str(), "new answer");
        assert_eq!(ui.inspector_scroll, 0);
        assert_eq!(ui.composer_draft_snapshot().0.as_str(), "original");
    }
}

#[test]
fn question_keeps_a_dismissed_mention_closed_on_return() {
    let root = AutoReviewTestRoot(idle_runtime_root("question-dismissed"));
    let mut runtime = idle_runtime_in(&root.0);
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    ui.insert("请检查 @he");
    ui.workspace_files = Arc::new(vec!["hello.py".into()]);
    ui.key_action(KeyCode::Esc.into(), &mut runtime).unwrap();
    assert!(!ui.completion_menu_active());
    prepare_pending_question(&mut runtime);
    ui.state_changed(&runtime, runtime.cursor()).unwrap();
    ui.insert("fast");
    let enter = buffered(Event::Key(KeyCode::Enter.into()), &ui);
    finish_answer(&mut ui, &mut runtime, enter, "fast");
    assert_eq!(ui.input.as_str(), "请检查 @he");
    assert!(!ui.completion_menu_active());
    ui.insert("l");
    assert!(ui.completion_menu_active());
}

#[test]
fn restored_question_explains_the_answer_and_rejects_empty_enter() {
    let root = AutoReviewTestRoot(idle_runtime_root("restore-question"));
    let mut runtime = idle_runtime_in(&root.0);
    runtime
        .save_input_draft("follow-up".into(), Vec::new())
        .unwrap();
    prepare_pending_question(&mut runtime);
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    assert!(ui.notice.as_deref().unwrap().contains("answer"));
    for blank in ["", "  \n "] {
        ui.insert_paste(blank);
        let enter = buffered(Event::Key(KeyCode::Enter.into()), &ui);
        assert!(matches!(
            ui.action(enter, &mut runtime).unwrap(),
            OwnerAction::Ignore
        ));
        assert!(ui.notice.as_deref().unwrap().contains("Type an answer"));
        assert_eq!(ui.input.as_str(), blank);
        assert!(ui.pending_user_response.is_none());
        assert_eq!(ui.composer_draft_snapshot().0.as_str(), "follow-up");
    }
}
