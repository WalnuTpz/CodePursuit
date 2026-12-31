use super::*;

fn complete_first_request(runtime: &mut SessionRuntime, label: &str, input: &str, path: &str) {
    let RuntimeStep::ProviderDispatch { attempt_id, .. } = runtime
        .start_turn_step(
            CommandId::new(format!("{label}-start")).unwrap(),
            TurnId::new("shared-turn").unwrap(),
            input.to_owned(),
            vec![InputAttachmentPath::new(path).unwrap().into()],
        )
        .unwrap()
    else {
        panic!("the first request in {label} must dispatch");
    };
    complete_text_turn(runtime, attempt_id, label, "done");
}

fn session_usage(runtime: &SessionRuntime) -> crate::usage::UsageSection {
    let projection = runtime.projection();
    crate::usage::snapshot(
        projection.session_id(),
        projection.current_turn().map(|turn| turn.id()),
        runtime.records(),
    )
    .sections()
    .into_iter()
    .find(|section| section.title == "Session main-model usage")
    .unwrap()
}

#[test]
fn reused_turn_id_keeps_branch_requests_drafts_and_usage_separate() {
    let (root, parent_id, runtime) = runtime_fixture("branch-turn-id");
    let _cleanup = PostPreflightRoot(root);
    let mut runtime = runtime;
    let workspace = runtime.workspace.root_path();
    std::fs::write(workspace.join("parent.txt"), "PARENT_ONLY").unwrap();
    std::fs::write(workspace.join("child.txt"), "CHILD_ONLY").unwrap();

    let empty_usage = session_usage(&runtime);
    complete_first_request(&mut runtime, "parent", "检查父版", "parent.txt");
    let parent_history = runtime.journal.ledger().to_vec();
    runtime
        .save_input_draft(
            "父稿未发".to_owned(),
            vec![InputAttachmentPath::new("parent.txt").unwrap().into()],
        )
        .unwrap();
    let parent_draft = runtime.input_draft().unwrap().unwrap();
    let parent_usage = session_usage(&runtime);
    let total = parent_usage
        .rows
        .iter()
        .find(|row| row.label == "Total")
        .unwrap();
    assert_eq!(total.value, "2 tokens (1/1 attempts)");

    runtime.fork_current().unwrap();
    assert!(runtime.input_draft().unwrap().is_none());
    assert_eq!(session_usage(&runtime), empty_usage);
    complete_first_request(&mut runtime, "child", "检查子版", "child.txt");
    let child_id = runtime.projection().session_id().clone();
    runtime = runtime.prepare_session(child_id).unwrap();
    assert_eq!(session_usage(&runtime), parent_usage);

    let requests = runtime.fork_requests();
    assert_eq!(
        requests
            .iter()
            .map(|request| request.input.as_str())
            .collect::<Vec<_>>(),
        ["检查父版", "检查子版"]
    );
    assert_eq!(requests[0].turn_id, requests[1].turn_id);
    runtime.fork_before_request(&requests[1]).unwrap();
    assert_eq!(runtime.journal.ledger(), parent_history);
    let draft = runtime.input_draft().unwrap().unwrap();
    assert_eq!(draft.input, "检查子版");
    assert_eq!(
        draft.attachments,
        [InputAttachmentSelection::whole_file(
            InputAttachmentPath::new("child.txt").unwrap()
        )]
    );
    assert_eq!(session_usage(&runtime), empty_usage);

    runtime = runtime.prepare_session(parent_id).unwrap();
    assert_eq!(runtime.input_draft().unwrap(), Some(parent_draft));
    assert_eq!(runtime.journal.ledger(), parent_history);
    assert_eq!(session_usage(&runtime), parent_usage);
}

#[test]
fn continuing_a_branch_does_not_reopen_a_compacted_parent_request_with_the_same_turn_id() {
    let (root, _, mut runtime) = runtime_fixture("branch-compaction");
    let _cleanup = PostPreflightRoot(root);
    let workspace = runtime.workspace_handle();
    std::fs::write(workspace.root_path().join("parent.txt"), "PARENT_ONLY").unwrap();
    std::fs::write(workspace.root_path().join("child.txt"), "CHILD_ONLY").unwrap();
    complete_first_request(&mut runtime, "parent", "parent request", "parent.txt");
    settle_history(&mut runtime, "later");
    let RuntimeStep::ProviderDispatch { attempt_id, .. } = runtime
        .compact_context_step(CommandId::new("compact-parent").unwrap(), None)
        .unwrap()
    else {
        panic!("the first request must be available for compaction");
    };
    complete_text_turn(&mut runtime, attempt_id, "summary", "parent summary");
    runtime.fork_current().unwrap();
    let (attempt, call, dispatch) = dispatch_directory_read(&mut runtime, "shared", "child.txt");
    let intent = dispatch.request().intent();
    let effect = dispatch.request().effect().effect_id().clone();
    let read = BuiltinToolExecutor::new(workspace.as_ref())
        .execute_intent(intent)
        .unwrap();
    let RuntimeStep::ProviderDispatch {
        request: ProviderRequest::Continue { context, .. },
        ..
    } = runtime
        .complete_effect_step(
            attempt,
            call,
            intent.digest().clone(),
            effect.clone(),
            Ok(ToolHandlerReturn::new(
                effect,
                read.outcome(),
                read.result().clone(),
            )),
        )
        .unwrap()
    else {
        panic!("the child must continue after reading the file");
    };
    let requests = context
        .fragments()
        .iter()
        .filter(|f| f.kind() == ContextFragmentKind::UserInput)
        .filter_map(|f| match f.content() {
            ContextFragmentContent::Text(text) => Some((text.as_str(), 0)),
            ContextFragmentContent::UserInput { text, attachments } => {
                Some((text.as_str(), attachments.len()))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(requests, [("old history", 0), ("read child.txt", 0)]);
}
