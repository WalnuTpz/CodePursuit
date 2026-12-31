use super::*;

fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

#[test]
fn undo_restores_a_grapheme_selection_and_autosaves_only_the_restored_draft() {
    let root = AutoReviewTestRoot(idle_runtime_root("undo-selection"));
    let mut runtime = idle_runtime_in(&root.0);
    let attachments = vec![whole_attachment("note.txt")];
    let input = "选择e\u{301}乙";
    runtime
        .save_input_draft(input.into(), attachments.clone())
        .unwrap();
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    let start = Instant::now();
    for _ in 0..2 {
        autosave_event(
            &mut ui,
            &mut runtime,
            start,
            autosave_key(KeyCode::Left, KeyModifiers::SHIFT),
        );
    }
    autosave_event(
        &mut ui,
        &mut runtime,
        start,
        TuiInput::Terminal(Event::Paste("替换".into())),
    );
    assert_eq!(ui.input.as_str(), "选择替换");
    let later = start + Duration::from_secs(3);
    autosave_event(&mut ui, &mut runtime, later, TuiInput::ActivityTick);
    assert_eq!(runtime.input_draft().unwrap().unwrap().input, "选择替换");
    autosave_event(
        &mut ui,
        &mut runtime,
        later,
        TuiInput::Terminal(Event::Key(ctrl('7'))),
    );
    assert_eq!(ui.input_cursor, "选择".len());
    assert_eq!(
        ui.composer_selection.as_ref().unwrap().range(),
        ("选择".len(), input.len())
    );
    autosave_event(
        &mut ui,
        &mut runtime,
        later + Duration::from_secs(3),
        TuiInput::ActivityTick,
    );
    let draft = runtime.input_draft().unwrap().unwrap();
    assert_eq!(draft.input, input);
    assert_eq!(draft.attachments, attachments);
    ui.insert("X");
    assert_eq!(ui.input.as_str(), "选择X");
}

#[test]
fn path_components_and_whole_tokens_are_distinct_undoable_edits() {
    let mut ui = adapter(&[]);
    let text = "查看 src/模块/e\u{301}.rs";
    ui.insert_paste(text);
    ui.edit_shortcut(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT));
    assert_eq!(&ui.input[ui.input_cursor..], "rs");
    ui.edit_shortcut(KeyEvent::new(KeyCode::Backspace, KeyModifiers::ALT));
    assert_eq!(ui.input.as_str(), "查看 src/模块/rs");
    ui.edit_shortcut(ctrl('_'));
    assert_eq!(&ui.input[ui.input_cursor..], "rs");
    ui.edit_shortcut(KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL));
    ui.edit_shortcut(ctrl('w'));
    assert_eq!(ui.input.as_str(), "查看 ");
    ui.edit_shortcut(ctrl('7'));
    assert_eq!(ui.input.as_str(), text);
    assert_eq!(ui.input_cursor, text.len());
    ui.edit_shortcut(KeyEvent::new(
        KeyCode::Left,
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    ));
    ui.backspace();
    assert_eq!(ui.input.as_str(), "查看 src/模块/e\u{301}.");
    ui.edit_shortcut(ctrl('7'));
    ui.delete();
    assert_eq!(ui.input.as_str(), "查看 src/模块/e\u{301}.");
}

#[test]
fn undo_keeps_a_numbered_answer_literal_and_restores_the_follow_up_history() {
    let root = AutoReviewTestRoot(idle_runtime_root("undo-numbered"));
    let mut runtime = idle_runtime_in(&root.0);
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    ui.insert_paste("追问");
    ui.insert_paste("原稿");
    prepare_question_with_choices(&mut runtime, &["/queue clear", "skip"]);
    ui.state_changed(&runtime, runtime.cursor()).unwrap();
    ui.key_action(ctrl('7'), &mut runtime).unwrap();
    assert!(ui.input.is_empty());
    ui.insert_paste("第一行\rsecond");
    assert_eq!(ui.input.as_str(), "第一行\nsecond");
    ui.key_action(ctrl('7'), &mut runtime).unwrap();
    ui.key_action(KeyCode::Char('1').into(), &mut runtime)
        .unwrap();
    ui.key_action(ctrl('u'), &mut runtime).unwrap();
    assert!(ui.input.is_empty());
    ui.key_action(ctrl('7'), &mut runtime).unwrap();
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
        panic!("Expected a literal answer");
    };
    assert_eq!(answer, "/queue clear");
    runtime
        .user_response_step(command_id, tool_call_id, intent_digest, answer)
        .unwrap();
    ui.state_changed(&runtime, runtime.cursor()).unwrap();
    assert_eq!(ui.input.as_str(), "追问原稿");
    ui.key_action(ctrl('7'), &mut runtime).unwrap();
    assert_eq!(ui.input.as_str(), "追问");
}

#[test]
fn a_rejection_note_keeps_pasted_lines_and_has_its_own_undo() {
    let root = AutoReviewTestRoot(idle_runtime_root("undo-note"));
    let mut runtime = idle_runtime_in(&root.0);
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    ui.insert_paste("ordinary");
    let prompt = coding_child_approval(runtime.projection().session_id().clone());
    ui.coding_child_prompt_changed(&runtime, CodingChildPromptUpdate::changed(Some(prompt)))
        .unwrap();
    ui.key_action(KeyCode::F(2).into(), &mut runtime).unwrap();
    ui.key_action(KeyCode::Char('r').into(), &mut runtime)
        .unwrap();
    ui.action(
        TuiInput::Terminal(Event::Paste("第一行\rsecond".into())),
        &mut runtime,
    )
    .unwrap();
    let note = ui.approval_note_draft.as_ref().unwrap();
    assert_eq!(note.text, "第一行\nsecond");
    assert_eq!(note.cursor, note.text.len());
    ui.key_action(ctrl('w'), &mut runtime).unwrap();
    assert_eq!(ui.approval_note_draft.as_ref().unwrap().text, "第一行\n");
    ui.key_action(ctrl('7'), &mut runtime).unwrap();
    let OwnerAction::CodingChildResponse { response } =
        ui.key_action(KeyCode::Enter.into(), &mut runtime).unwrap()
    else {
        panic!("Expected a child approval response");
    };
    assert_eq!(response.decision, ApprovalDecision::Deny);
    assert_eq!(response.rejection_note.as_deref(), Some("第一行\nsecond"));
    assert_eq!(ui.input.as_str(), "ordinary");
}

#[test]
fn undo_cannot_restore_a_consumed_draft_or_a_temporary_command() {
    let mut ui = adapter(&[]);
    ui.insert_paste("previous");
    ui.insert_paste(" input");
    ui.clear_ordinary_composer();
    ui.edit_shortcut(ctrl('7'));
    assert!(ui.input.is_empty());
    ui.insert_paste("/queue clear");
    ui.clear_input();
    ui.insert_paste("new");
    ui.edit_shortcut(ctrl('7'));
    ui.edit_shortcut(ctrl('7'));
    assert!(ui.input.is_empty());
}

#[test]
fn repeated_text_stays_in_the_visible_editor_and_repeat_never_decides() {
    let root = AutoReviewTestRoot(idle_runtime_root("repeat-text"));
    let mut runtime = idle_runtime_in(&root.0);
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    let repeat = |code, frame| {
        TuiInput::Observed(
            Event::Key(KeyEvent::new_with_kind(
                code,
                KeyModifiers::NONE,
                KeyEventKind::Repeat,
            )),
            frame,
        )
    };
    let ordinary = ui.decision_frame();
    ui.action(repeat(KeyCode::Char('字'), ordinary), &mut runtime)
        .unwrap();
    assert_eq!(ui.input.as_str(), "字");
    ui.help = Some(0);
    ui.action(repeat(KeyCode::Char('Q'), ordinary), &mut runtime)
        .unwrap();
    ui.help = None;
    let prompt = coding_child_approval(runtime.projection().session_id().clone());
    ui.coding_child_prompt_changed(&runtime, CodingChildPromptUpdate::changed(Some(prompt)))
        .unwrap();
    ui.key_action(KeyCode::F(2).into(), &mut runtime).unwrap();
    let approval = ui.decision_frame();
    for code in [KeyCode::Enter, KeyCode::Char('y'), KeyCode::Char('r')] {
        assert!(matches!(
            ui.action(repeat(code, approval), &mut runtime).unwrap(),
            OwnerAction::Ignore
        ));
    }
    assert!(ui.approval_note_draft.is_none());
    ui.key_action(KeyCode::Char('r').into(), &mut runtime)
        .unwrap();
    let note = ui.decision_frame();
    ui.action(repeat(KeyCode::Char('y'), approval), &mut runtime)
        .unwrap();
    ui.action(repeat(KeyCode::Char('好'), note), &mut runtime)
        .unwrap();
    ui.action(repeat(KeyCode::Enter, note), &mut runtime)
        .unwrap();
    assert_eq!(ui.approval_note_draft.as_ref().unwrap().text, "好");
    assert_eq!(ui.input.as_str(), "字");
    assert!(!ui.coding_child_response_pending);
}

#[test]
fn first_history_edit_undo_stops_at_the_recalled_text_with_its_attachments() {
    let mut ui = adapter(&["old 甲乙"]);
    ui.insert_paste("original");
    ui.insert_paste(" draft");
    let recalled = whole_attachment("old.txt");
    ui.older_history(&|_| Ok(vec![recalled.clone()]));
    ui.edit_shortcut(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT));
    ui.backspace();
    assert_eq!(ui.input.as_str(), "old 甲");
    ui.edit_shortcut(ctrl('_'));
    assert_eq!(ui.input.as_str(), "old 甲乙");
    assert_eq!(ui.input_cursor, "old 甲".len());
    assert_eq!(
        ui.composer_selection.as_ref().unwrap().range(),
        ("old 甲".len(), "old 甲乙".len())
    );
    ui.edit_shortcut(ctrl('_'));
    assert_eq!(ui.input.as_str(), "old 甲乙");
    assert_eq!(ui.attachments, [recalled]);
    assert!(ui.history_draft.is_none());
    ui.insert_paste("X");
    assert_eq!(ui.input.as_str(), "old 甲X");
}

#[test]
fn queued_edit_keys_cannot_cross_the_rejection_note_boundary() {
    let root = AutoReviewTestRoot(idle_runtime_root("undo-note-boundary"));
    let mut runtime = idle_runtime_in(&root.0);
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    ui.insert_paste("A");
    ui.insert_paste("B");
    let ordinary = ui.decision_frame();
    let prompt = coding_child_approval(runtime.projection().session_id().clone());
    ui.coding_child_prompt_changed(&runtime, CodingChildPromptUpdate::changed(Some(prompt)))
        .unwrap();
    ui.key_action(KeyCode::F(2).into(), &mut runtime).unwrap();
    ui.key_action(KeyCode::Char('r').into(), &mut runtime)
        .unwrap();
    let note = ui.decision_frame();
    let observed = |key, frame| TuiInput::Observed(Event::Key(key), frame);
    ui.insert_approval_note_paste("why");
    ui.insert_approval_note_paste(" now");
    ui.action(observed(ctrl('7'), ordinary), &mut runtime)
        .unwrap();
    let draft = ui.approval_note_draft.as_ref().unwrap();
    assert_eq!((draft.text.as_str(), draft.cursor), ("why now", 7));
    ui.action(observed(ctrl('7'), note), &mut runtime).unwrap();
    assert_eq!(ui.approval_note_draft.as_ref().unwrap().text, "why");
    for _ in 0..2 {
        ui.action(observed(KeyCode::Esc.into(), note), &mut runtime)
            .unwrap();
    }
    assert!(ui.approval_waiting());
    for key in [ctrl('7'), ctrl('w'), KeyCode::Backspace.into()] {
        ui.action(observed(key, note), &mut runtime).unwrap();
    }
    assert_eq!((ui.input.as_str(), ui.input_cursor), ("AB", 2));
    assert!(!ui.coding_child_response_pending);
    ui.action(observed(ctrl('7'), ordinary), &mut runtime)
        .unwrap();
    assert_eq!(ui.input.as_str(), "A");
}

#[test]
fn recalling_text_in_an_answer_preserves_the_follow_up_and_its_attachment() {
    let root = AutoReviewTestRoot(idle_runtime_root("undo-history-answer"));
    let mut runtime = idle_runtime_in(&root.0);
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    ui.replace_composer_attachments(vec![whole_attachment("follow.txt")]);
    ui.insert_paste("follow");
    ui.insert_paste("-up");
    prepare_pending_question(&mut runtime);
    ui.state_changed(&runtime, runtime.cursor()).unwrap();
    ui.key_action(KeyCode::Up.into(), &mut runtime).unwrap();
    assert_eq!(ui.input.as_str(), "ask before proceeding");
    ui.insert_paste(" X");
    ui.key_action(ctrl('7'), &mut runtime).unwrap();
    assert_eq!(ui.input.as_str(), "ask before proceeding");
    let (text, _, attachments) = ui.composer_draft_snapshot();
    assert_eq!(text.as_str(), "follow-up");
    assert_eq!(attachments, [whole_attachment("follow.txt")]);
}

#[test]
fn marked_ranges_in_a_draft() {
    edit_marked_ranges("draft");
}

#[test]
fn marked_ranges_in_an_answer() {
    edit_marked_ranges("answer");
}

#[test]
fn marked_ranges_in_a_rejection_note() {
    edit_marked_ranges("note");
}

fn edit_marked_ranges(field: &str) {
    let root = AutoReviewTestRoot(idle_runtime_root(&format!("marked-{field}")));
    let mut runtime = idle_runtime_in(&root.0);
    let mut ui = adapter(&[]);
    ui.initial_state(&runtime).unwrap();
    ui.attachments.push(whole_attachment("note.txt"));
    if field != "draft" {
        ui.insert_paste("ordinary");
    }
    match field {
        "answer" => {
            prepare_question_with_choices(&mut runtime, &["one", "two"]);
            ui.state_changed(&runtime, runtime.cursor()).unwrap();
        }
        "note" => {
            let prompt = coding_child_approval(runtime.projection().session_id().clone());
            ui.coding_child_prompt_changed(
                &runtime,
                CodingChildPromptUpdate::changed(Some(prompt)),
            )
            .unwrap();
            ui.key_action(KeyCode::F(2).into(), &mut runtime).unwrap();
            ui.key_action(KeyCode::Char('r').into(), &mut runtime)
                .unwrap();
        }
        _ => {}
    }
    let text = |ui: &TuiAdapter| match ui.approval_note_draft.as_ref() {
        Some(note) => (note.text.clone(), note.cursor),
        None => (ui.input.as_str().to_owned(), ui.input_cursor),
    };
    let key = |ui: &mut TuiAdapter, runtime: &mut SessionRuntime, event: KeyEvent| {
        assert!(matches!(
            ui.key_action(event, runtime).unwrap(),
            OwnerAction::Ignore
        ));
    };
    let input = "第一行\rsecond src/模块/e\u{301}.rs";
    let prefix = "第一行\nsecond src/";
    ui.action(TuiInput::Terminal(Event::Paste(input.into())), &mut runtime)
        .unwrap();
    let select_word = KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL | KeyModifiers::SHIFT);
    key(&mut ui, &mut runtime, select_word);
    key(
        &mut ui,
        &mut runtime,
        KeyEvent::new(KeyCode::Char('m'), KeyModifiers::ALT),
    );
    key(
        &mut ui,
        &mut runtime,
        KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL),
    );
    key(&mut ui, &mut runtime, select_word);
    let original = text(&ui);
    assert_eq!(original, (input.replace('\r', "\n"), prefix.len()));
    ui.action(TuiInput::Terminal(Event::Paste("\0".into())), &mut runtime)
        .unwrap();
    assert_eq!(text(&ui), original);
    for delete in [KeyCode::Delete, KeyCode::Backspace] {
        key(&mut ui, &mut runtime, delete.into());
        assert_eq!(text(&ui), (format!("{prefix}e\u{301}."), prefix.len()));
        key(&mut ui, &mut runtime, ctrl('7'));
        assert_eq!(text(&ui), original);
    }
    ui.action(TuiInput::Terminal(Event::Paste("改".into())), &mut runtime)
        .unwrap();
    assert_eq!(
        text(&ui),
        (format!("{prefix}改e\u{301}."), prefix.len() + "改".len())
    );
    key(&mut ui, &mut runtime, ctrl('7'));
    assert_eq!(text(&ui), original);
    key(&mut ui, &mut runtime, KeyCode::Esc.into());
    assert_eq!(text(&ui), original);
    assert!(ui.render_snapshot().composer_selection.is_empty());
    if field == "draft" {
        assert_eq!(ui.attachments, [whole_attachment("note.txt")]);
    } else if field == "note" {
        assert_eq!(ui.input.as_str(), "ordinary");
    }
}

fn select_ends(ui: &mut TuiAdapter) {
    for (key, modifiers) in [
        (KeyCode::Home, KeyModifiers::NONE),
        (KeyCode::Right, KeyModifiers::SHIFT),
        (KeyCode::Char('m'), KeyModifiers::ALT),
        (KeyCode::End, KeyModifiers::CONTROL),
        (KeyCode::Left, KeyModifiers::SHIFT),
    ] {
        assert!(ui.edit_shortcut(KeyEvent::new(key, modifiers)));
    }
}

#[test]
fn undo_restores_both_ends_when_deleting_them_exposes_a_command() {
    let mut ui = adapter(&[]);
    ui.input_draft_loaded = true;
    ui.insert_paste("A/exitB");
    select_ends(&mut ui);
    ui.delete();
    assert_eq!(ui.input.as_str(), "/exit");
    assert_eq!(ui.composer_draft_snapshot().0.as_str(), "A/exitB");
    ui.edit_shortcut(ctrl('7'));
    assert_eq!(ui.input.as_str(), "A/exitB");
    assert_eq!(ui.selected_ranges(), [0..1, 6..7]);
    assert!(ui.ordinary_hold.is_none());
    ui.backspace();
    ui.clear_input();
    ui.edit_shortcut(ctrl('7'));
    assert_eq!(ui.input.as_str(), "A/exitB");
    assert!(ui.composer_selection.is_none());
}

#[test]
fn undo_after_exposing_a_recalled_command_preserves_both_sets_of_attachments() {
    let root = AutoReviewTestRoot(idle_runtime_root("undo-command-recall"));
    let mut runtime = idle_runtime_in(&root.0);
    let mut ui = adapter(&["A/exitB"]);
    ui.input_draft_loaded = true;
    ui.insert_paste("keep");
    ui.attachments.push(whole_attachment("keep.txt"));
    ui.older_history(&|_| Ok(vec![whole_attachment("old.txt")]));
    select_ends(&mut ui);
    ui.delete();
    assert_eq!(ui.input.as_str(), "/exit");
    assert_eq!(ui.attachments, [whole_attachment("keep.txt")]);
    ui.edit_shortcut(ctrl('7'));
    assert_eq!(ui.input.as_str(), "A/exitB");
    assert_eq!(ui.selected_ranges(), [0..1, 6..7]);
    assert_eq!(ui.attachments, [whole_attachment("old.txt")]);
    let (draft, _, files) = ui.composer_draft_snapshot();
    assert_eq!(draft.as_str(), "keep");
    assert_eq!(files, [whole_attachment("keep.txt")]);
    // Until Esc clears the selection, vertical motion stays inside the text.
    ui.key_action(KeyCode::Down.into(), &mut runtime).unwrap();
    assert_eq!(ui.input.as_str(), "A/exitB");
    ui.key_action(KeyCode::Esc.into(), &mut runtime).unwrap();
    ui.key_action(KeyCode::Down.into(), &mut runtime).unwrap();
    assert_eq!(ui.input.as_str(), "keep");
    assert_eq!(ui.attachments, [whole_attachment("keep.txt")]);
    assert!(ui.composer_selection.is_none());
}
