#[test]
fn isolated_coding_reference_catalog_authorizer_and_reads_share_selected_handles() {
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    let (root, _, mut runtime) = runtime_fixture("coding-reference-boundary");
    let _cleanup = Cleanup(root.clone());
    let selected_root = root.join("contracts");
    let unselected_root = root.join("unselected");
    std::fs::create_dir(&selected_root).unwrap();
    std::fs::create_dir(&unselected_root).unwrap();
    std::fs::write(selected_root.join("interface.txt"), "first content\n").unwrap();
    std::fs::write(unselected_root.join("interface.txt"), "private content\n").unwrap();
    let selected = ReferenceDirectory::open("contracts", &selected_root).unwrap();
    let unselected = ReferenceDirectory::open("other", &unselected_root).unwrap();
    let all = vec![selected.clone(), unselected];
    runtime.tool_policy = BuiltinToolPolicy::IsolatedCodingChild;
    runtime.attach_reference_directories(Arc::new(vec![selected]));

    let directory =
        crate::product::session_tool_directory(&runtime, runtime.collaboration_mode()).unwrap();
    for name in [
        crate::tools::REFERENCE_READ_OPERATION,
        crate::tools::REFERENCE_LIST_OPERATION,
        crate::tools::REFERENCE_GLOB_OPERATION,
        crate::tools::REFERENCE_SEARCH_OPERATION,
    ] {
        let tool = directory.iter().find(|tool| tool.name() == name).unwrap();
        assert_eq!(
            tool.input_schema()["properties"]["reference"]["enum"],
            serde_json::json!(["contracts"])
        );
    }
    let workspace = runtime.workspace_handle();
    let references = runtime.reference_directories_handle();
    let planner = BuiltinToolPlanner::new(&workspace)
        .with_isolated_coding_child(true)
        .with_references(&references);
    let attempt = ModelAttemptId::new("coding-reference-attempt").unwrap();
    let call = ToolCallId::new("coding-reference-read").unwrap();
    let read_args = r#"{"reference":"contracts","path":"interface.txt"}"#;
    let selected_intent = planner
        .plan_intent(
            &attempt,
            call.clone(),
            crate::tools::REFERENCE_READ_OPERATION,
            read_args,
        )
        .unwrap();
    let other_args = r#"{"reference":"other","path":"interface.txt"}"#;
    assert!(
        planner
            .plan_intent(
                &attempt,
                call.clone(),
                crate::tools::REFERENCE_READ_OPERATION,
                other_args
            )
            .is_err()
    );
    let other_intent = BuiltinToolPlanner::new(&workspace)
        .with_isolated_coding_child(true)
        .with_references(&all)
        .plan_intent(
            &attempt,
            call,
            crate::tools::REFERENCE_READ_OPERATION,
            other_args,
        )
        .unwrap();
    let mut authorizer = BuiltinAuthorizer {
        workspace_id: workspace.binding().workspace_id(),
        research_web_urls: &[],
        references: &references,
        research_mcp_result_grant: false,
        policy: BuiltinToolPolicy::IsolatedCodingChild,
        collaboration_mode: SessionCollaborationMode::Build,
        mcp: None,
        lsp: None,
        research: None,
        coding_child: None,
        coding_child_enabled: false,
        hooks: None,
        skill_read_access: None,
    };
    assert_eq!(
        authorizer.authorize(&selected_intent).unwrap(),
        AuthorizationDecision::Allowed
    );
    assert_eq!(
        authorizer.authorize(&other_intent).unwrap(),
        AuthorizationDecision::Denied
    );
    let process = planner
        .plan_intent(
            &attempt,
            ToolCallId::new("coding-reference-process").unwrap(),
            PROCESS_RUN_OPERATION,
            r#"{"argv":["node","-e","0"]}"#,
        )
        .unwrap();
    let process_arguments: serde_json::Value =
        serde_json::from_str(process.normalized_arguments()).unwrap();
    assert_eq!(process_arguments["filesystem_scope"], "workspace");
    assert_eq!(process_arguments["network_scope"], "denied");
    assert!(
        process
            .resources()
            .iter()
            .any(|resource| resource.starts_with("reference:contracts:")
                && resource.ends_with(":/references/contracts:read"))
    );
    assert!(
        !process
            .resources()
            .iter()
            .any(|resource| resource.starts_with("reference:other:"))
    );
    assert_eq!(
        authorizer.authorize(&process).unwrap(),
        AuthorizationDecision::Allowed
    );
    for arguments in [
        r#"{"argv":["node"],"filesystem_scope":"host"}"#,
        r#"{"argv":["node"],"network_scope":"host"}"#,
    ] {
        assert!(
            planner
                .plan_intent(
                    &attempt,
                    ToolCallId::new("coding-reference-host").unwrap(),
                    PROCESS_RUN_OPERATION,
                    arguments,
                )
                .is_err()
        );
    }
    let executor = BuiltinToolExecutor::new(&workspace)
        .with_isolated_coding_child(true)
        .with_references(&references);
    let first = executor.execute_intent(&selected_intent).unwrap();
    assert_eq!(first.outcome(), EffectOutcome::Applied);
    let first_text = first.result().content().as_str();
    assert!(first_text.contains("first content"));
    let first_version = first_text
        .lines()
        .find_map(|line| line.strip_prefix("content_version: "))
        .unwrap()
        .to_owned();
    std::fs::write(selected_root.join("interface.txt"), "changed content\n").unwrap();
    let second = executor.execute_intent(&selected_intent).unwrap();
    let second_text = second.result().content().as_str();
    assert!(second_text.contains("changed content"));
    let second_version = second_text
        .lines()
        .find_map(|line| line.strip_prefix("content_version: "))
        .unwrap();
    assert_ne!(first_version, second_version);

    runtime.tool_policy = BuiltinToolPolicy::CodingChild;
    authorizer.policy = BuiltinToolPolicy::CodingChild;
    assert_eq!(
        authorizer.authorize(&selected_intent).unwrap(),
        AuthorizationDecision::Denied
    );
    let foreground =
        crate::product::session_tool_directory(&runtime, runtime.collaboration_mode()).unwrap();
    assert!(
        foreground
            .iter()
            .all(|tool| !crate::coding_child::is_coding_reference_tool(tool.name()))
    );
    drop(runtime);
}
