use super::*;

fn ask_for_report_format(runtime: &mut SessionRuntime) {
    let RuntimeStep::ProviderDispatch { attempt_id, .. } = runtime
        .start_turn_step(
            CommandId::new("ask-format").unwrap(),
            TurnId::new("report").unwrap(),
            "Ask which report format to use".to_owned(),
            Vec::new(),
        )
        .unwrap()
    else {
        panic!("the report request must dispatch");
    };
    let call = ToolCallId::new("format-question").unwrap();
    let arguments = r#"{"question":"Which format?","choices":["JSON","CSV"]}"#;
    let events = vec![
        ProviderEvent::ToolCallStarted {
            attempt_id: attempt_id.clone(),
            tool_call_id: call.clone(),
            name: USER_ASK_OPERATION.to_owned(),
        },
        ProviderEvent::ToolArgumentsDelta {
            attempt_id: attempt_id.clone(),
            tool_call_id: call.clone(),
            fragment: arguments.to_owned(),
        },
        ProviderEvent::ToolCallFinalized {
            attempt_id: attempt_id.clone(),
            tool_call_id: call.clone(),
            arguments: arguments.to_owned(),
        },
        ProviderEvent::AssistantProposalAccepted {
            attempt_id: attempt_id.clone(),
            assistant_item_ids: Vec::new(),
            tool_call_ids: vec![call],
        },
        ProviderEvent::TransportEnded {
            attempt_id: attempt_id.clone(),
        },
        ProviderEvent::Terminal {
            attempt_id: attempt_id.clone(),
            terminal: ProviderTerminal::completed(),
        },
    ];
    assert!(matches!(
        runtime
            .complete_provider_step(attempt_id, Ok(events))
            .unwrap(),
        RuntimeStep::Blocked(RuntimeProgress::UserInteractionPending { .. })
    ));
}

#[test]
fn pending_question_blocks_forks_and_only_the_reopened_parent_can_answer() {
    let (root, parent_id, runtime) = runtime_fixture("branch-question");
    let _cleanup = PostPreflightRoot(root);
    let mut runtime = runtime;
    settle_history(&mut runtime, "before-question");
    runtime.fork_current().unwrap();
    let child_id = runtime.projection().session_id().clone();

    runtime = runtime.prepare_session(parent_id.clone()).unwrap();
    ask_for_report_format(&mut runtime);
    let pending = |runtime: &SessionRuntime| {
        runtime
            .product_view()
            .runtime
            .turn
            .and_then(|turn| turn.pending_interaction)
    };
    let question = pending(&runtime).unwrap();
    let earlier_request = runtime.fork_requests().into_iter().next().unwrap();
    for error in [
        runtime.fork_current().unwrap_err(),
        runtime.fork_before_request(&earlier_request).unwrap_err(),
    ] {
        assert!(error.created_child.is_none());
        assert!(matches!(
            *error.source,
            SessionRuntimeError::Storage(SqliteJournalError::CheckpointNotStable)
        ));
    }
    assert_eq!(runtime.projection().session_id(), &parent_id);
    assert_eq!(runtime.session_catalog().unwrap().len(), 2);

    let answer = |runtime: &mut SessionRuntime| {
        runtime.user_response_step(
            CommandId::new("answer-format").unwrap(),
            question.tool_call_id.clone(),
            IntentDigest::new(question.intent_digest.clone()).unwrap(),
            "JSON".to_owned(),
        )
    };
    runtime = runtime.prepare_session(child_id).unwrap();
    assert!(pending(&runtime).is_none());
    assert!(matches!(
        answer(&mut runtime),
        Err(SessionRuntimeError::Runtime(
            RuntimeDriverError::UserInteractionIdentityMismatch
        ))
    ));

    runtime = runtime.prepare_session(parent_id).unwrap();
    assert_eq!(pending(&runtime).as_ref(), Some(&question));
    let RuntimeStep::ProviderDispatch {
        attempt_id,
        request: ProviderRequest::Continue { .. },
    } = answer(&mut runtime).unwrap()
    else {
        panic!("the answer must continue the original report request");
    };
    complete_text_turn(&mut runtime, attempt_id, "report", "Recorded JSON.");
    assert!(pending(&runtime).is_none());
}
