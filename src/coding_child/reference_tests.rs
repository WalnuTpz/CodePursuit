#[test]
fn coding_reference_invalid_selections_are_planning_errors_before_dispatch() {
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }
    let (directory, runtime) = test_child_runtime("reference-invalid");
    let _cleanup = Cleanup(directory.clone());
    let reference_root = directory.join("reference");
    std::fs::create_dir(&reference_root).unwrap();
    let references = Arc::new(vec![
        ReferenceDirectory::open("contracts", reference_root).unwrap(),
    ]);
    let calls = Arc::new(AtomicUsize::new(0));
    let provider_calls = Arc::clone(&calls);
    let state_root = directory.join("children");
    let registry = CodingChildRegistry::new(
        runtime.workspace_handle(),
        state_root.clone(),
        runtime.projection().session_id().clone(),
        runtime.current_descriptor().clone(),
        WorkspaceInstructionPolicy::Disabled,
        move |_| {
            provider_calls.fetch_add(1, Ordering::SeqCst);
            Err(RuntimePortError::new("unexpected provider"))
        },
    )
    .with_references(references);
    let cases = [
        (
            serde_json::json!({"background":true,"reference_ids":["missing"]}),
            "reference ID is not available",
        ),
        (
            serde_json::json!({"background":true,"reference_ids":["contracts","contracts"]}),
            "duplicate reference ID",
        ),
        (
            serde_json::json!({"reference_ids":[]}),
            "only valid for a new background",
        ),
        (
            serde_json::json!({"background":true,"child_session_id":"coding-000000000000000000000000","reference_ids":[]}),
            "only valid for a new background",
        ),
    ];
    for (mut value, expected) in cases {
        value["task"] = "edit".into();
        value["acceptance"] = "check".into();
        value["base_commit"] = "a".repeat(40).into();
        let request: CodingRequest = serde_json::from_value(value).unwrap();
        let error = registry
            .plan_coding_request(ToolCallId::new("reference-invalid-call").unwrap(), &request)
            .unwrap_err();
        assert_eq!(error.kind(), &RuntimePortErrorKind::ToolPlanningRejected);
        assert!(error.detail().contains(expected), "{}", error.detail());
    }
    for forged in [
        serde_json::json!({"task":"edit","acceptance":"check","reference_ids":null}),
        serde_json::json!({"task":"edit","acceptance":"check","references":[{"id":"contracts","root_identity":[1]}]}),
        serde_json::json!({"task":"edit","acceptance":"check","root_grant":{}}),
    ] {
        assert!(serde_json::from_value::<CodingRequest>(forged).is_err());
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(!state_root.exists());
    drop(registry);
    drop(runtime);
}

#[test]
fn coding_reference_new_grant_and_original_continuation_bind_the_selected_root() {
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }
    fn request(value: serde_json::Value) -> CodingRequest {
        serde_json::from_value(value).unwrap()
    }
    fn make_registry(
        parent: &SessionRuntime,
        state_root: &std::path::Path,
        references: Arc<Vec<ReferenceDirectory>>,
        calls: Arc<AtomicUsize>,
    ) -> CodingChildRegistry {
        let mut registry = CodingChildRegistry::new(
            parent.workspace_handle(),
            state_root.to_path_buf(),
            parent.projection().session_id().clone(),
            parent.current_descriptor().clone(),
            WorkspaceInstructionPolicy::Disabled,
            move |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                Err(RuntimePortError::new("unexpected provider"))
            },
        )
        .with_references(references);
        registry.parent_store = Some(parent.tool_output_store_handle());
        registry
    }

    let (directory, seed) = test_child_runtime("reference-continuation");
    let _cleanup = Cleanup(directory.clone());
    let descriptor = seed.current_descriptor().clone();
    drop(seed);
    let workspace_path = directory.join("workspace");
    let reference_path = directory.join("contracts");
    let other_path = directory.join("other");
    for path in [&workspace_path, &reference_path, &other_path] {
        std::fs::create_dir(path).unwrap();
    }
    std::fs::write(reference_path.join("interface.txt"), "before\n").unwrap();
    let output = std::process::Command::new("git")
        .current_dir(&workspace_path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["init", "-q"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parent_id = SessionId::new("reference-grant-parent").unwrap();
    let parent_database = directory.join("parent.db");
    let mut parent = SessionRuntime::create(
        &parent_database,
        &workspace_path,
        parent_id.clone(),
        WorkspaceId::new("reference-grant-parent-workspace").unwrap(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::Full,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let state_root = parent_database.with_added_extension("coding-data");
    let references = Arc::new(vec![
        ReferenceDirectory::open("contracts", &reference_path).unwrap(),
        ReferenceDirectory::open("other", &other_path).unwrap(),
    ]);
    let provider_calls = Arc::new(AtomicUsize::new(0));
    let registry = Arc::new(make_registry(
        &parent,
        &state_root,
        Arc::clone(&references),
        Arc::clone(&provider_calls),
    ));
    parent.attach_coding_child_registry(Arc::clone(&registry));
    parent.set_coding_child_enabled(true);
    let base = "a".repeat(40);
    let base_request = serde_json::json!({
        "task":"implement", "acceptance":"check", "background":true, "base_commit":base
    });
    let mut selected_request = base_request.clone();
    selected_request["reference_ids"] = serde_json::json!(["contracts"]);
    let mut empty_request = base_request.clone();
    empty_request["reference_ids"] = serde_json::json!([]);
    let call = ToolCallId::new("reference-launch").unwrap();
    let (attempt, dispatch) = dispatch_parent_coding_effect(
        &mut parent,
        "reference-original",
        "reference-launch",
        selected_request,
    );
    let original = dispatch.request().intent().clone();
    let omitted = registry
        .plan_coding_request(call.clone(), &request(base_request))
        .unwrap();
    let explicit_empty = registry
        .plan_coding_request(call.clone(), &request(empty_request))
        .unwrap();
    assert_eq!(omitted, explicit_empty);
    assert_ne!(original.digest(), omitted.digest());
    assert!(registry.authorizes(&original));
    let normalized: CodingTaskIntent =
        serde_json::from_str(original.normalized_arguments()).unwrap();
    assert_eq!(normalized.references.len(), 1);
    assert_eq!(normalized.references[0].id, "contracts");
    assert_eq!(
        normalized.references[0].root_identity.as_slice(),
        references[0].root_identity().as_bytes()
    );
    assert_eq!(normalized.max_model_requests, 32);
    assert_eq!(normalized.timeout_ms, 600_000);
    let disclosure = original
        .resources()
        .iter()
        .find(|item| item.starts_with("reference:contracts:"))
        .unwrap();
    assert!(disclosure.contains(reference_path.to_str().unwrap()));
    assert!(disclosure.contains("read-only"));
    assert!(disclosure.contains("child tools and Strong processes read /references/contracts"));
    assert!(
        !original
            .resources()
            .iter()
            .any(|item| item.starts_with("reference:other:"))
    );
    let mut forged: serde_json::Value =
        serde_json::from_str(original.normalized_arguments()).unwrap();
    let first_byte = forged["references"][0]["root_identity"][0]
        .as_u64()
        .unwrap();
    forged["references"][0]["root_identity"][0] = serde_json::json!((first_byte + 1) % 256);
    let forged = ToolIntent::new(
        original.tool_call_id().clone(),
        original.principal().clone(),
        CODING_OPERATION,
        forged.to_string(),
        original.resources().to_vec(),
        original.egress_destinations().to_vec(),
        original.effects().to_vec(),
    )
    .unwrap();
    assert!(!registry.authorizes(&forged));
    assert_eq!(registry.for_session(parent_id.clone()).references.len(), 2);
    assert_eq!(
        registry
            .for_model_settings(descriptor.clone())
            .references
            .len(),
        2
    );
    assert_eq!(
        registry
            .for_invocation(None, None, parent.tool_output_store_handle())
            .references
            .len(),
        2
    );

    let binding = coding_child_binding(&parent, &dispatch);
    let overlapping_state = reference_path.join("child-state.coding");
    let overlap_registry = make_registry(
        &parent,
        &overlapping_state,
        Arc::clone(&references),
        Arc::clone(&provider_calls),
    );
    let overlap_error = match overlap_registry.prepare_background_launch(
        &original,
        binding.clone(),
        CodingChildAuthorization {
            approval: SessionApproval::Full,
            turn_edits_allowed: false,
            reviewer: None,
            goal_meter: None,
        },
    ) {
        Err(error) => error,
        Ok(_) => panic!("a child container inside a selected reference must be rejected"),
    };
    assert!(
        overlap_error
            .detail()
            .contains("overlaps read-only reference contracts")
    );
    assert!(!overlapping_state.with_extension("coding-roots").exists());
    drop(overlap_registry);
    let child_id = SessionId::new(format!(
        "coding-{}",
        child_identity(&parent_id, &attempt, original.digest().as_str())
    ))
    .unwrap();
    let task_id = format!("coding-task-{}", coding_child_invocation_key(&binding));
    let child_workspace_id = WorkspaceId::new("reference-grant-child-workspace").unwrap();
    let allocation = crate::coding_workspace::allocate_coding_workspace(
        &parent_database,
        &child_id,
        &child_workspace_id,
    )
    .unwrap();
    let root = BackgroundCodingRootSpec {
        child_session_id: child_id.as_str().to_owned(),
        root_owner_task_id: task_id.clone(),
        base_commit: normalized.base_commit.clone().unwrap(),
        object_format: normalized.object_format.unwrap(),
        materialization_policy: normalized.materialization_policy.clone().unwrap(),
        owner_container_path: allocation.container_path.to_str().unwrap().to_owned(),
        owner_container_identity: allocation.container_identity.clone(),
        workspace_id: child_workspace_id.as_str().to_owned(),
        root_identity: allocation.root_identity.clone(),
    };
    let child_descriptor = isolated_child_descriptor(
        &descriptor,
        &binding,
        &root,
        None,
        &normalized.process_toolchains,
        &normalized.references,
        None,
    )
    .unwrap();
    let grant: serde_json::Value =
        serde_json::from_str(child_descriptor.configuration_snapshot()).unwrap();
    assert_eq!(
        grant["references"],
        serde_json::json!(normalized.references)
    );
    assert!(grant.get("linked_workspace").is_none());
    let empty_descriptor = isolated_child_descriptor(
        &descriptor,
        &binding,
        &root,
        None,
        &normalized.process_toolchains,
        &[],
        None,
    )
    .unwrap();
    let empty_grant: serde_json::Value =
        serde_json::from_str(empty_descriptor.configuration_snapshot()).unwrap();
    assert!(empty_grant.get("references").is_none());
    let task = BackgroundCodingTaskSpec {
        task_id: task_id.clone(),
        child_session_id: child_id.as_str().to_owned(),
        turn_id: binding.parent_turn_id.as_str().to_owned(),
        attempt_id: binding.parent_attempt_id.as_str().to_owned(),
        tool_call_id: binding.parent_tool_call_id.as_str().to_owned(),
        effect_id: binding.parent_effect_id.as_str().to_owned(),
        intent_digest: binding.parent_intent_digest.as_str().to_owned(),
        task: "implement".to_owned(),
        acceptance: "check".to_owned(),
        model: descriptor.provider_target().model().as_str().to_owned(),
        effort: None,
        child_turn_id: coding_child_turn_id(&child_id, &binding)
            .as_str()
            .to_owned(),
        start_command_id: coding_child_start_command_id(&child_id, &binding)
            .as_str()
            .to_owned(),
        deadline_at_milliseconds: i64::MAX,
    };
    let mut journal = SqliteRuntimeJournal::open(&parent_database, parent_id.clone()).unwrap();
    let admitted = journal
        .prepare_background_coding_task(&root, &task)
        .unwrap();
    let completion = CodingChildRegistry::launch_task_result(&admitted, &original).unwrap();
    let accepted = complete_parent_coding_effect(&mut parent, dispatch, completion, "reference");
    assert_eq!(accepted["child_session_id"], child_id.as_str());
    journal
        .advance_background_coding_root(&task_id, BackgroundCodingSetupPhase::Prepared)
        .unwrap();
    drop(allocation.workspace);
    let child_workspace = Arc::new(
        crate::coding_workspace::publish_coding_workspace(&parent_database, &root).unwrap(),
    );
    journal
        .advance_background_coding_root(&task_id, BackgroundCodingSetupPhase::Published)
        .unwrap();
    let child_database =
        state_root.join(format!("{}.db", coding_child_identity_from_id(&child_id)));
    let mut child = SessionRuntime::create_in_workspace(
        &child_database,
        Arc::clone(&child_workspace),
        child_id.clone(),
        &child_descriptor,
        BuiltinToolPolicy::IsolatedCodingChild,
        SessionApproval::Full,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    journal
        .advance_background_coding_root(&task_id, BackgroundCodingSetupPhase::ChildBound)
        .unwrap();
    let RuntimeStep::ProviderDispatch {
        attempt_id: child_attempt,
        ..
    } = child
        .start_turn_step(
            coding_child_start_command_id(&child_id, &binding),
            coding_child_turn_id(&child_id, &binding),
            "Implement the reference task".to_owned(),
            Vec::new(),
        )
        .unwrap()
    else {
        panic!("child turn must dispatch")
    };
    journal
        .mark_background_coding_task_started(&task_id, child.cursor().0)
        .unwrap();
    let events = child_summary_events(
        &child_attempt,
        AssistantItemId::new("reference-child-summary").unwrap(),
        "Reference task complete.",
    );
    assert!(matches!(
        child.complete_provider_step(child_attempt, Ok(events)),
        Ok(RuntimeStep::Blocked(RuntimeProgress::Terminal(_)))
    ));
    let observed_end = child.cursor().0;
    journal
        .record_background_coding_task_terminal(
            &task_id,
            BackgroundCodingTaskState::Completed,
            "{}",
            Some(observed_end),
        )
        .unwrap();
    drop(child);
    drop(journal);

    std::fs::write(reference_path.join("interface.txt"), "after\n").unwrap();
    let continuation = request(serde_json::json!({
        "task":"continue", "acceptance":"check current content", "background":true,
        "child_session_id":child_id.as_str()
    }));
    let continued = registry
        .plan_coding_request(
            ToolCallId::new("reference-continue").unwrap(),
            &continuation,
        )
        .unwrap();
    let continued_request: CodingTaskIntent =
        serde_json::from_str(continued.normalized_arguments()).unwrap();
    assert_eq!(continued_request.references, normalized.references);
    assert!(registry.authorizes(&continued));
    let resolved = registry.original_references(&child_descriptor).unwrap();
    let read = crate::tools::BuiltinToolPlanner::new(&child_workspace)
        .with_isolated_coding_child(true)
        .with_references(&resolved.handles)
        .plan_intent(
            &ModelAttemptId::new("reference-read-attempt").unwrap(),
            ToolCallId::new("reference-read-call").unwrap(),
            crate::tools::REFERENCE_READ_OPERATION,
            r#"{"reference":"contracts","path":"interface.txt"}"#,
        )
        .unwrap();
    let result = crate::tools::BuiltinToolExecutor::new(&child_workspace)
        .with_isolated_coding_child(true)
        .with_references(&resolved.handles)
        .execute_intent(&read)
        .unwrap();
    assert_eq!(result.outcome(), EffectOutcome::Applied);
    assert!(result.result().content().as_str().contains("after"));
    assert_eq!(provider_calls.load(Ordering::SeqCst), 0);

    let revoked = make_registry(
        &parent,
        &state_root,
        Arc::new(Vec::new()),
        Arc::clone(&provider_calls),
    );
    let error = revoked
        .plan_coding_request(ToolCallId::new("reference-revoked").unwrap(), &continuation)
        .unwrap_err();
    assert!(
        error
            .detail()
            .contains("reference ID is not available: contracts")
    );
    let source = revoked
        .read_source(&binding.parent_attempt_id, &binding.parent_effect_id)
        .unwrap();
    assert_eq!(source.child, child_id);
    assert_eq!(source.observed_end_sequence.0, observed_end);
    let old_path = directory.join("contracts-old");
    std::fs::rename(&reference_path, &old_path).unwrap();
    std::fs::create_dir(&reference_path).unwrap();
    let rebound = make_registry(
        &parent,
        &state_root,
        Arc::new(vec![
            ReferenceDirectory::open("contracts", &reference_path).unwrap(),
        ]),
        Arc::clone(&provider_calls),
    );
    let error = rebound
        .plan_coding_request(ToolCallId::new("reference-rebound").unwrap(), &continuation)
        .unwrap_err();
    assert!(error.detail().contains("identity no longer matches"));
    assert_eq!(
        rebound
            .read_source(&binding.parent_attempt_id, &binding.parent_effect_id)
            .unwrap()
            .child,
        child_id
    );
    let recorded = references::original_reference_resources(
        original.resources(),
        &normalized.references,
        normalized.process_toolchains.len(),
    )
    .unwrap();
    assert_eq!(recorded, references::reference_resources(&references[..1]));
    drop(child_workspace);
    assert!(
        parent
            .release_background_coding_root(child_id.as_str())
            .unwrap()
    );
    assert_eq!(
        revoked
            .read_source(&binding.parent_attempt_id, &binding.parent_effect_id)
            .unwrap()
            .child,
        child_id
    );
    assert!(old_path.join("interface.txt").exists());
    assert!(reference_path.is_dir());
    assert_eq!(provider_calls.load(Ordering::SeqCst), 0);
    drop(rebound);
    drop(revoked);
    drop(registry);
    drop(parent);
}

include!("../coding_workspace/release_tests.rs");
