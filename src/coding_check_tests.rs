#[cfg(target_os = "linux")]
#[test]
fn owner_reads_original_failed_ninth_check_across_follow_up_and_reopen() {
    use crate::interface::{InterfaceProblem, RuntimeCommand};
    use crate::owner::{OwnerAction, OwnerAdapter, OwnerControl, OwnerEvent, serve_owner};
    use codepursuit_core::{ContextFragmentContent, ReducerEvent};
    use codepursuit_protocol::{CanonicalToolOutcome, EffectToolOutcome};
    use codepursuit_storage::SessionCollaborationMode;
    use std::io;
    use std::sync::mpsc::SyncSender;

    const WORKSPACE: &str = "check-history-workspace";
    const CODING_A: &str = "check-history-coding-a";
    const CODING_B: &str = "check-history-coding-b";
    const READ_A: &str = "check-history-workspace-read-a";
    const CHECK: &str = "check-history-reused-check";
    const CHECK_B: &str = "check-history-second-check";
    const AGAIN: &str = "check-history-a-after-b";
    const WRONG_INDEX: &str = "check-history-b-out-of-range";
    const WRONG_SOURCE: &str = "check-history-mixed-source";
    const FIRST_B: &str = "check-history-b-first";
    const SECOND_B: &str = "check-history-b-second";
    const SEPARATOR: &str = "\n\n--- original untrusted coding check record ---\n";
    const PASS_SCRIPT: &str = "printf x >> check-executions; exit 0";
    const FAIL_SCRIPT: &str = "printf x >> check-executions; printf '%5000s' x >&2; exit 19";

    fn attempt(request: &ProviderRequest) -> &ModelAttemptId {
        request.attempt_id()
    }

    fn effect<'a>(request: &'a ProviderRequest, id: &str) -> &'a EffectToolOutcome {
        let context = match request {
            ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
                context
            }
            ProviderRequest::NativeContinuation { .. } => {
                panic!("this fixture expects a compiled context request")
            }
        };
        context
            .fragments()
            .iter()
            .rev()
            .find_map(|fragment| match fragment.content() {
                ContextFragmentContent::ToolOutcome {
                    tool_call_id,
                    outcome: CanonicalToolOutcome::Effect(effect),
                    ..
                } if tool_call_id.as_str() == id => Some(effect),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing effect for {id}"))
    }

    fn page(text: &str) -> (serde_json::Value, &str) {
        assert!(text.len() <= MAX_TOOL_RESULT_BYTES);
        let (header, body) = text
            .split_once(SEPARATOR)
            .expect("coding check page framing");
        let header: serde_json::Value = serde_json::from_str(header).unwrap();
        assert_eq!(header["returned_bytes"], body.len());
        (header, body)
    }

    fn tool_result<'a>(request: &'a ProviderRequest, id: &str) -> &'a ToolResult {
        let effect = effect(request, id);
        assert_eq!(effect.outcome, EffectOutcome::Applied, "{id}: {effect:?}");
        effect.result.as_ref().expect("tool result")
    }

    fn read_arguments(source: &serde_json::Value, index: u64, offset: u64) -> serde_json::Value {
        serde_json::json!({
            "parent_attempt_id": source["parent_attempt_id"],
            "parent_effect_id": source["parent_effect_id"],
            "check_index": index,
            "byte_offset": offset,
            "byte_count": 8192,
        })
    }

    fn multiple_calls(
        attempt: &ModelAttemptId,
        calls: Vec<(&str, &str, serde_json::Value)>,
    ) -> Vec<ProviderEvent> {
        let mut events = Vec::new();
        let mut call_ids = Vec::new();
        for (id, operation, arguments) in calls {
            let id = ToolCallId::new(id).unwrap();
            call_ids.push(id.clone());
            events.extend(
                child_tool_events(attempt, id, operation, arguments.to_string())
                    .into_iter()
                    .take(3),
            );
        }
        events.extend([
            ProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt.clone(),
                assistant_item_ids: Vec::new(),
                tool_call_ids: call_ids,
            },
            ProviderEvent::TransportEnded {
                attempt_id: attempt.clone(),
            },
            ProviderEvent::Terminal {
                attempt_id: attempt.clone(),
                terminal: ProviderTerminal::completed(),
            },
        ]);
        events
    }

    fn check_arguments(script: &str, extra: Option<&str>) -> serde_json::Value {
        let mut argv = vec!["/bin/sh", "-c", script];
        if let Some(extra) = extra {
            argv.extend(["check-history-argument", extra]);
        }
        let arguments = serde_json::json!({
            "schema_version": 1,
            "argv": argv,
            "timeout_ms": 10000,
            "filesystem_scope": "workspace",
            "network_scope": "denied",
            "baseline_files": [{"workspace_id": WORKSPACE, "path": "a.py"}],
        });
        assert!(arguments.to_string().len() < MAX_TOOL_RESULT_BYTES);
        arguments
    }

    struct Child {
        invocation: usize,
        step: usize,
        requests: Arc<Mutex<Vec<(usize, ProviderRequest)>>>,
        v0: Arc<Mutex<Option<String>>>,
        large_argument: Arc<String>,
    }

    impl ProviderPort for Child {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let id = attempt(&request).clone();
            self.requests
                .lock()
                .unwrap()
                .push((self.invocation, request.clone()));
            let step = self.step;
            self.step += 1;
            let events = match (self.invocation, step) {
                (1, 0) => child_tool_events(
                    &id,
                    ToolCallId::new(READ_A).unwrap(),
                    WORKSPACE_READ_OPERATION,
                    serde_json::json!({"schema_version": 1, "path": "a.py"}).to_string(),
                ),
                (1, 1..=9) => {
                    if step == 1 {
                        let result = tool_result(&request, READ_A).content().as_str();
                        let version = result
                            .lines()
                            .find_map(|line| line.strip_prefix("read_version: "))
                            .expect("the child read records the initial version");
                        *self.v0.lock().unwrap() = Some(version.to_owned());
                    }
                    child_tool_events(
                        &id,
                        ToolCallId::new(CHECK).unwrap(),
                        VERIFICATION_RUN_OPERATION,
                        check_arguments(
                            if step == 9 { FAIL_SCRIPT } else { PASS_SCRIPT },
                            (step == 9).then_some(self.large_argument.as_str()),
                        )
                        .to_string(),
                    )
                }
                (1, 10) => {
                    assert_eq!(effect(&request, CHECK).outcome, EffectOutcome::Failed);
                    child_summary_events(
                        &id,
                        AssistantItemId::new("check-history-a-summary").unwrap(),
                        "The ninth check failed with exit 19.",
                    )
                }
                (2, 0) => multiple_calls(
                    &id,
                    vec![
                        (
                            "check-history-b-read-first",
                            WORKSPACE_READ_OPERATION,
                            serde_json::json!({"schema_version": 1, "path": "a.py"}),
                        ),
                        (
                            CHECK,
                            VERIFICATION_RUN_OPERATION,
                            check_arguments(PASS_SCRIPT, None),
                        ),
                        (
                            "check-history-b-read-second",
                            WORKSPACE_READ_OPERATION,
                            serde_json::json!({"schema_version": 1, "path": "a.py"}),
                        ),
                        (
                            CHECK_B,
                            VERIFICATION_RUN_OPERATION,
                            check_arguments(PASS_SCRIPT, None),
                        ),
                    ],
                ),
                (2, 1) => {
                    for id in [CHECK, CHECK_B] {
                        assert_eq!(effect(&request, id).outcome, EffectOutcome::Applied);
                    }
                    child_summary_events(
                        &id,
                        AssistantItemId::new("check-history-b-summary").unwrap(),
                        "The two follow-up checks passed.",
                    )
                }
                _ => return Err(RuntimePortError::new("unexpected child request")),
            };
            Ok(events)
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<codepursuit_core::ProviderCancellationOutcome, RuntimePortError> {
            Ok(codepursuit_core::ProviderCancellationOutcome::ProviderConfirmedCancelled)
        }
    }

    impl CancellableProviderPort for Child {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }
    }

    enum ParentStep {
        Start,
        HandoffA,
        ReadA { call: String, offset: u64 },
        HandoffB,
        ReadAfterB,
        Done,
    }

    struct Parent {
        step: ParentStep,
        requests: Vec<ProviderRequest>,
        source_a: serde_json::Value,
        source_b: serde_json::Value,
        handoff_a: serde_json::Value,
        handoff_b: serde_json::Value,
        original_record: String,
        original_first_page: String,
        after_b_page: String,
        b_first: String,
        b_second: String,
        requests_child: Arc<Mutex<Vec<(usize, ProviderRequest)>>>,
        child_factories: Arc<AtomicUsize>,
        workspace: PathBuf,
        page_count: usize,
    }

    impl ProviderPort for Parent {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let id = attempt(&request).clone();
            let step = std::mem::replace(&mut self.step, ParentStep::Done);
            let events = match step {
                ParentStep::Start => {
                    self.step = ParentStep::HandoffA;
                    child_tool_events(
                        &id,
                        ToolCallId::new(CODING_A).unwrap(),
                        CODING_OPERATION,
                        serde_json::json!({
                            "task": "Read a.py and run nine selected checks.",
                            "acceptance": "Report the original check results."
                        })
                        .to_string(),
                    )
                }
                ParentStep::HandoffA => {
                    let content = tool_result(&request, CODING_A).content().as_str();
                    self.handoff_a = serde_json::from_str(content).unwrap();
                    self.source_a = self.handoff_a["verification_source"].clone();
                    assert_eq!(self.handoff_a["verification_records_total"], 9);
                    assert_eq!(self.handoff_a["verification_records_truncated"], true);
                    assert_eq!(self.handoff_a["verification"].as_array().unwrap().len(), 8);
                    assert!(self.handoff_a["summary"].as_str().unwrap().contains("19"));
                    assert_eq!(self.child_factories.load(Ordering::SeqCst), 1);
                    assert_eq!(self.requests_child.lock().unwrap().len(), 11);
                    assert_eq!(
                        std::fs::read(self.workspace.join("check-executions"))
                            .unwrap()
                            .len(),
                        9
                    );
                    let call = "check-history-a-page-0".to_owned();
                    self.step = ParentStep::ReadA {
                        call: call.clone(),
                        offset: 0,
                    };
                    child_tool_events(
                        &id,
                        ToolCallId::new(call).unwrap(),
                        CODING_CHECK_READ_OPERATION,
                        read_arguments(&self.source_a, 8, 0).to_string(),
                    )
                }
                ParentStep::ReadA { call, offset } => {
                    let result = tool_result(&request, &call);
                    assert_eq!(result.sensitivity(), ToolResultSensitivity::Workspace);
                    assert_eq!(
                        result.injection_boundary(),
                        ToolResultInjectionBoundary::UntrustedExternal
                    );
                    let text = result.content().as_str();
                    if offset == 0 {
                        self.original_first_page = text.to_owned();
                    }
                    let (header, body) = page(text);
                    assert_eq!(header["byte_offset"], offset);
                    assert_eq!(header["check_index"], 8);
                    assert_eq!(header["record_count"], 9);
                    assert_eq!(header["settled"], true);
                    assert_eq!(header["result_available"], true);
                    assert_eq!(header["phase"], "OutcomeRecorded(Failed)");
                    assert_eq!(
                        header["outcome"],
                        serde_json::to_value(EffectOutcome::Failed).unwrap()
                    );
                    self.original_record.push_str(body);
                    self.page_count += 1;
                    if header["record_eof"] == true {
                        assert_eq!(header["size_bytes"], self.original_record.len());
                        assert!(header["next_byte"].is_null());
                        assert!(header["next_check_index"].is_null());
                        assert_eq!(self.child_factories.load(Ordering::SeqCst), 1);
                        assert_eq!(self.requests_child.lock().unwrap().len(), 11);
                        assert_eq!(
                            std::fs::read(self.workspace.join("check-executions"))
                                .unwrap()
                                .len(),
                            9
                        );
                        self.step = ParentStep::HandoffB;
                        child_tool_events(
                            &id,
                            ToolCallId::new(CODING_B).unwrap(),
                            CODING_OPERATION,
                            serde_json::json!({
                                "task": "Continue the same child with two checks.",
                                "acceptance": "Report both checks.",
                                "child_session_id": self.handoff_a["child_session_id"],
                            })
                            .to_string(),
                        )
                    } else {
                        let next = header["next_byte"].as_u64().unwrap();
                        assert_eq!(next, offset + body.len() as u64);
                        let call = format!("check-history-a-page-{}", self.page_count);
                        self.step = ParentStep::ReadA {
                            call: call.clone(),
                            offset: next,
                        };
                        child_tool_events(
                            &id,
                            ToolCallId::new(call).unwrap(),
                            CODING_CHECK_READ_OPERATION,
                            read_arguments(&self.source_a, 8, next).to_string(),
                        )
                    }
                }
                ParentStep::HandoffB => {
                    self.handoff_b =
                        serde_json::from_str(tool_result(&request, CODING_B).content().as_str())
                            .unwrap();
                    assert_eq!(
                        self.handoff_b["child_session_id"],
                        self.handoff_a["child_session_id"]
                    );
                    assert_eq!(self.handoff_b["verification_records_total"], 2);
                    self.source_b = self.handoff_b["verification_source"].clone();
                    let mut mixed = read_arguments(&self.source_a, 0, 0);
                    mixed["parent_effect_id"] = self.source_b["parent_effect_id"].clone();
                    self.step = ParentStep::ReadAfterB;
                    multiple_calls(
                        &id,
                        vec![
                            (
                                AGAIN,
                                CODING_CHECK_READ_OPERATION,
                                read_arguments(&self.source_a, 8, 0),
                            ),
                            (
                                WRONG_INDEX,
                                CODING_CHECK_READ_OPERATION,
                                read_arguments(&self.source_b, 8, 0),
                            ),
                            (WRONG_SOURCE, CODING_CHECK_READ_OPERATION, mixed),
                            (
                                FIRST_B,
                                CODING_CHECK_READ_OPERATION,
                                read_arguments(&self.source_b, 0, 0),
                            ),
                            (
                                SECOND_B,
                                CODING_CHECK_READ_OPERATION,
                                read_arguments(&self.source_b, 1, 0),
                            ),
                        ],
                    )
                }
                ParentStep::ReadAfterB => {
                    self.after_b_page = tool_result(&request, AGAIN).content().as_str().to_owned();
                    self.b_first = tool_result(&request, FIRST_B).content().as_str().to_owned();
                    self.b_second = tool_result(&request, SECOND_B)
                        .content()
                        .as_str()
                        .to_owned();
                    for id in [WRONG_INDEX, WRONG_SOURCE] {
                        let result = effect(&request, id);
                        assert_eq!(result.outcome, EffectOutcome::Failed);
                        let text = result.result.as_ref().unwrap().content().as_str();
                        assert!(
                            text.starts_with("Coding check record unavailable: "),
                            "{id}: {text}"
                        );
                    }
                    child_summary_events(
                        &id,
                        AssistantItemId::new("check-history-parent-summary").unwrap(),
                        "Read the original and follow-up check records.",
                    )
                }
                ParentStep::Done => return Err(RuntimePortError::new("unexpected parent request")),
            };
            self.requests.push(request);
            Ok(events)
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<codepursuit_core::ProviderCancellationOutcome, RuntimePortError> {
            Ok(codepursuit_core::ProviderCancellationOutcome::ProviderConfirmedCancelled)
        }
    }

    impl CancellableProviderPort for Parent {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }

        fn set_tool_directory(
            &mut self,
            _tools: Vec<ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            Ok(())
        }
    }

    enum Input {
        Start,
        ChildResponse(Box<CodingChildResponse>),
    }

    struct Adapter {
        sender: SyncSender<OwnerEvent<Input>>,
        prompts: Vec<CodingChildPrompt>,
    }

    impl OwnerAdapter for Adapter {
        type Input = Input;
        type Metadata = ();

        fn initial_state(&mut self, _runtime: &SessionRuntime) -> io::Result<OwnerControl> {
            Ok(OwnerControl::Continue)
        }

        fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
            Ok(())
        }

        fn supports_coding_child_interactions(&self) -> bool {
            true
        }

        fn coding_child_prompt_changed(
            &mut self,
            _runtime: &SessionRuntime,
            update: CodingChildPromptUpdate,
        ) -> io::Result<()> {
            if let CodingChildPromptUpdate::Changed(Some(prompt)) = update {
                let response = CodingChildResponse {
                    binding: prompt.binding.clone(),
                    decision: ApprovalDecision::AllowOnce,
                    rejection_note: None,
                };
                self.prompts.push(*prompt);
                self.sender
                    .try_send(OwnerEvent::Input(Input::ChildResponse(Box::new(response))))
                    .map_err(|error| io::Error::other(error.to_string()))?;
            }
            Ok(())
        }

        fn action(
            &mut self,
            input: Self::Input,
            runtime: &mut SessionRuntime,
        ) -> io::Result<OwnerAction<Self::Metadata>> {
            Ok(match input {
                Input::Start => OwnerAction::Command {
                    command: RuntimeCommand::StartTurn {
                        command_id: CommandId::new("check-history-start").unwrap(),
                        expected_revision: runtime.projection().revision(),
                        turn_id: TurnId::new("check-history-parent-turn").unwrap(),
                        input: "Delegate checks and inspect their original records.".to_owned(),
                        attachments: Vec::new(),
                    },
                    cursor: runtime.cursor(),
                    metadata: (),
                },
                Input::ChildResponse(response) => OwnerAction::CodingChildResponse { response },
            })
        }

        fn accepted(&mut self, _metadata: &Self::Metadata) -> io::Result<()> {
            Ok(())
        }

        fn queued_follow_up(
            &mut self,
            runtime: &SessionRuntime,
        ) -> io::Result<Option<OwnerAction<Self::Metadata>>> {
            let pending = runtime.projection().current_turn().and_then(|turn| {
                turn.attempts()
                    .iter()
                    .flat_map(|attempt| attempt.tool_calls())
                    .find_map(|call| {
                        let approval = call
                            .approval()
                            .filter(|approval| approval.decision().is_none())?;
                        Some((
                            approval.approval_id().clone(),
                            call.intent()?.digest().clone(),
                        ))
                    })
            });
            Ok(
                pending.map(|(approval_id, intent_digest)| OwnerAction::Command {
                    command: RuntimeCommand::Approval {
                        command_id: CommandId::new(format!(
                            "check-history-approval-{}",
                            runtime.projection().revision().0
                        ))
                        .unwrap(),
                        expected_revision: runtime.projection().revision(),
                        approval_id,
                        intent_digest,
                        decision: ApprovalDecision::AllowOnce,
                        rejection_note: None,
                    },
                    cursor: runtime.cursor(),
                    metadata: (),
                }),
            )
        }

        fn state_changed(
            &mut self,
            runtime: &SessionRuntime,
            _cursor: EventSequence,
        ) -> io::Result<OwnerControl> {
            Ok(
                if runtime
                    .projection()
                    .current_turn()
                    .and_then(|turn| turn.terminal())
                    .is_some()
                {
                    OwnerControl::Exit
                } else {
                    OwnerControl::Continue
                },
            )
        }

        fn problem(
            &mut self,
            _runtime: &mut SessionRuntime,
            problem: &InterfaceProblem,
        ) -> io::Result<()> {
            Err(io::Error::other(problem.message.clone()))
        }

        fn input_draft_save_enabled(&self) -> bool {
            false
        }
    }

    let fixture = tempfile::Builder::new()
        .prefix("coding-check-history-")
        .tempdir()
        .expect("create coding check history fixture");
    let workspace = fixture.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("a.py"), "value = 1\n").unwrap();
    let parent_id = SessionId::new("check-history-parent").unwrap();
    let target = ProviderTargetV1::new(
        ProviderKind::new("fixture").unwrap(),
        codepursuit_core::ProviderEndpointV1::new(
            "https://fixture.invalid",
            "/v1",
            "fixture-destination",
        )
        .unwrap(),
        AccountProfileIdentity::profile("fixture-account").unwrap(),
        ProviderApiSurfaceV1::new("fixture", "v1").unwrap(),
        ProviderModelIdentity::new("fixture-model").unwrap(),
        ProviderTransportOptionsFingerprint::new("fixture-transport").unwrap(),
    );
    let descriptor = SessionDescriptor::new(target, r#"{"schema_version":1}"#).unwrap();
    let parent_database = fixture.path().join("parent.db");
    let child_root = fixture.path().join("children");
    let mut runtime = SessionRuntime::create(
        &parent_database,
        &workspace,
        parent_id.clone(),
        WorkspaceId::new(WORKSPACE).unwrap(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::Interactive,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let child_requests = Arc::new(Mutex::new(Vec::new()));
    let child_factories = Arc::new(AtomicUsize::new(0));
    let v0 = Arc::new(Mutex::new(None));
    let large_argument = Arc::new("汉🙂".repeat(8_800));
    runtime.attach_coding_child_registry(Arc::new(CodingChildRegistry::new(
        runtime.workspace_handle(),
        child_root.clone(),
        parent_id.clone(),
        descriptor.clone(),
        WorkspaceInstructionPolicy::Disabled,
        {
            let child_requests = Arc::clone(&child_requests);
            let child_factories = Arc::clone(&child_factories);
            let v0 = Arc::clone(&v0);
            let large_argument = Arc::clone(&large_argument);
            move |_| {
                let invocation = child_factories.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(Box::new(Child {
                    invocation,
                    step: 0,
                    requests: Arc::clone(&child_requests),
                    v0: Arc::clone(&v0),
                    large_argument: Arc::clone(&large_argument),
                })
                    as Box<dyn crate::research::ChildProvider>)
            }
        },
    )));
    runtime.set_coding_child_enabled(true);
    let (sender, receiver) = mpsc::sync_channel(16);
    sender.send(OwnerEvent::Input(Input::Start)).unwrap();
    let mut adapter = Adapter {
        sender: sender.clone(),
        prompts: Vec::new(),
    };
    let mut parent = Parent {
        step: ParentStep::Start,
        requests: Vec::new(),
        source_a: serde_json::Value::Null,
        source_b: serde_json::Value::Null,
        handoff_a: serde_json::Value::Null,
        handoff_b: serde_json::Value::Null,
        original_record: String::new(),
        original_first_page: String::new(),
        after_b_page: String::new(),
        b_first: String::new(),
        b_second: String::new(),
        requests_child: Arc::clone(&child_requests),
        child_factories: Arc::clone(&child_factories),
        workspace: workspace.clone(),
        page_count: 0,
    };
    serve_owner(&mut runtime, &mut parent, &mut adapter, &sender, &receiver)
        .expect("Owner completes coding, paged reads and follow-up");

    assert!(parent.page_count > 1);
    assert!(parent.original_record.len() > MAX_TOOL_RESULT_BYTES);
    assert_eq!(parent.original_first_page, parent.after_b_page);
    assert_eq!(child_factories.load(Ordering::SeqCst), 2);
    assert_eq!(child_requests.lock().unwrap().len(), 13);
    assert_eq!(
        std::fs::read(workspace.join("check-executions"))
            .unwrap()
            .len(),
        11
    );

    let (first_b_header, first_b_body) = page(&parent.b_first);
    let (second_b_header, second_b_body) = page(&parent.b_second);
    assert_eq!(first_b_header["record_count"], 2);
    assert_eq!(first_b_header["next_check_index"], 1);
    assert!(second_b_header["next_check_index"].is_null());
    assert_eq!(first_b_header["tool_call_id"], CHECK);
    assert_eq!(second_b_header["tool_call_id"], CHECK_B);
    assert_eq!(first_b_header["attempt_id"], second_b_header["attempt_id"]);
    let snapshots = child_requests.lock().unwrap();
    let follow_up_attempt = attempt(&snapshots[11].1);
    assert_eq!(first_b_header["attempt_id"], follow_up_attempt.as_str());
    drop(snapshots);
    assert_eq!(first_b_header["record_eof"], true);
    assert_eq!(second_b_header["record_eof"], true);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(first_b_body).unwrap()["tool_call_id"],
        CHECK
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(second_b_body).unwrap()["tool_call_id"],
        CHECK_B
    );

    let record: serde_json::Value = serde_json::from_str(&parent.original_record).unwrap();
    let (first_header, _) = page(&parent.original_first_page);
    for key in ["attempt_id", "tool_call_id", "intent_digest", "effect_id"] {
        assert_eq!(first_header[key], record[key], "header {key}");
    }
    assert_eq!(
        first_header["parent_attempt_id"],
        parent.source_a["parent_attempt_id"]
    );
    assert_eq!(
        first_header["parent_effect_id"],
        parent.source_a["parent_effect_id"]
    );
    let snapshots = child_requests.lock().unwrap();
    let original_attempts: Vec<_> = snapshots
        .iter()
        .filter(|(invocation, _)| *invocation == 1)
        .skip(1)
        .take(9)
        .map(|(_, request)| attempt(request).clone())
        .collect();
    assert_eq!(original_attempts.len(), 9);
    assert_eq!(
        original_attempts
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len(),
        9
    );
    let child_id = SessionId::new(parent.handoff_a["child_session_id"].as_str().unwrap()).unwrap();
    let child_database =
        child_root.join(format!("{}.db", coding_child_identity_from_id(&child_id)));
    let journal = SqliteRuntimeJournal::open_read_only(&child_database, child_id.clone()).unwrap();
    let events: Vec<_> = journal
        .records()
        .iter()
        .flat_map(|transaction| transaction.events())
        .collect();
    let mut first_effect = None;
    for (index, attempt_id) in original_attempts.iter().enumerate() {
        let intent = events
            .iter()
            .find_map(|entry| match entry.event() {
                ReducerEvent::ToolIntentRecorded {
                    attempt_id: recorded,
                    tool_call_id,
                    intent,
                } if recorded == attempt_id && tool_call_id.as_str() == CHECK => Some(intent),
                _ => None,
            })
            .expect("original journal contains each canonical check intent");
        let (effect_id, outcome, result) = events
            .iter()
            .find_map(|entry| match entry.event() {
                ReducerEvent::ToolEffectOutcomeRecorded {
                    attempt_id: recorded,
                    tool_call_id,
                    effect_id,
                    outcome,
                    result,
                    ..
                } if recorded == attempt_id && tool_call_id.as_str() == CHECK => {
                    Some((effect_id, outcome, result.as_ref().unwrap()))
                }
                _ => None,
            })
            .expect("original journal contains each actual check outcome");
        if let Some(first_effect) = first_effect.as_ref() {
            assert_eq!(effect_id, first_effect);
        } else {
            first_effect = Some(effect_id.clone());
        }
        assert_eq!(
            *outcome,
            if index == 8 {
                EffectOutcome::Failed
            } else {
                EffectOutcome::Applied
            }
        );
        if index < 8 {
            let handoff = &parent.handoff_a["verification"][index];
            assert_eq!(handoff["attempt_id"], attempt_id.as_str());
            assert_eq!(handoff["intent_digest"], intent.digest().as_str());
            assert_eq!(handoff["effect_id"], effect_id.as_str());
            assert_eq!(handoff["tool_call_id"], CHECK);
            assert_eq!(handoff["conclusion"], "passed");
            assert_eq!(handoff["exit_code"], 0);
        }
        if index == 8 {
            assert_eq!(
                record["turn_id"],
                page(&parent.original_first_page).0["child_turn_id"]
            );
            assert_eq!(record["attempt_id"], attempt_id.as_str());
            assert_eq!(record["tool_call_id"], CHECK);
            assert_eq!(record["intent_digest"], intent.digest().as_str());
            assert_eq!(record["effect_id"], effect_id.as_str());
            assert_eq!(
                record["arguments"],
                serde_json::from_str::<serde_json::Value>(intent.normalized_arguments()).unwrap()
            );
            assert_eq!(record["arguments"]["argv"][4], large_argument.as_str());
            assert_eq!(
                record["arguments"]["baseline_files"],
                serde_json::json!([{ "workspace_id": WORKSPACE, "path": "a.py" }])
            );
            assert_eq!(record["phase"], "OutcomeRecorded(Failed)");
            assert_eq!(
                record["outcome"],
                serde_json::to_value(EffectOutcome::Failed).unwrap()
            );
            assert_eq!(record["result_available"], true);
            assert_eq!(
                record["result_content"],
                serde_json::to_value(result.content()).unwrap()
            );
            assert_eq!(record["retained_streams"], serde_json::json!(["stderr"]));
            let check: serde_json::Value = serde_json::from_str(result.content().as_str()).unwrap();
            assert_eq!(check["conclusion"], "failed");
            assert_eq!(check["exit_code"], 19);
            assert_eq!(check["sandbox"], "strong");
            assert_eq!(check["stderr_truncated"], true);
            assert_eq!(
                check["file_versions"][0]["before"]["read_version"],
                v0.lock().unwrap().as_deref().unwrap()
            );
            assert_eq!(
                check["file_versions"][0]["after"]["read_version"],
                v0.lock().unwrap().as_deref().unwrap()
            );
        }
    }
    drop(snapshots);
    let child_counts_before = journal.durable_counts().unwrap();
    drop(events);
    drop(journal);

    let source = &parent.source_a;
    let mut args = CodingCheckRead {
        parent_attempt_id: ModelAttemptId::new(source["parent_attempt_id"].as_str().unwrap())
            .unwrap(),
        parent_effect_id: EffectId::new(source["parent_effect_id"].as_str().unwrap()).unwrap(),
        check_index: 8,
        byte_offset: 0,
        byte_count: 8192,
    };
    runtime
        .set_collaboration_mode(SessionCollaborationMode::Plan, None)
        .unwrap();
    let directory =
        crate::product::session_tool_directory(&runtime, SessionCollaborationMode::Plan).unwrap();
    assert!(
        directory
            .iter()
            .any(|tool| tool.name() == CODING_CHECK_READ_OPERATION)
    );
    let registry = runtime.coding_child_registry_handle().unwrap();
    for index in 0..8 {
        args.check_index = index;
        let text = registry
            .read_check(&args)
            .expect("read an original check after follow-up");
        let (header, body) = page(&text);
        assert_eq!(header["record_count"], 9);
        assert_eq!(header["record_eof"], true);
        assert_eq!(header["next_check_index"], index + 1);
        let original: serde_json::Value = serde_json::from_str(body).unwrap();
        let handoff = &parent.handoff_a["verification"][index as usize];
        for key in [
            "turn_id",
            "attempt_id",
            "tool_call_id",
            "intent_digest",
            "effect_id",
        ] {
            assert_eq!(original[key], handoff[key], "check {index}: {key}");
        }
    }
    args.check_index = 8;
    let mut after_b = String::new();
    loop {
        let text = registry
            .read_check(&args)
            .expect("read original record after follow-up");
        let (header, body) = page(&text);
        assert_eq!(header["byte_offset"], args.byte_offset);
        after_b.push_str(body);
        if header["record_eof"] == true {
            break;
        }
        args.byte_offset = header["next_byte"].as_u64().unwrap();
    }
    assert_eq!(after_b, parent.original_record);
    let output = registry
        .read_output(&CodingOutputRead {
            parent_attempt_id: args.parent_attempt_id.clone(),
            parent_effect_id: args.parent_effect_id.clone(),
            attempt_id: ModelAttemptId::new(record["attempt_id"].as_str().unwrap()).unwrap(),
            effect_id: EffectId::new(record["effect_id"].as_str().unwrap()).unwrap(),
            stream: ToolOutputStream::Stderr,
            offset: 0,
            max_bytes: 32,
        })
        .expect("the original record identities can read its retained stderr");
    assert_eq!(output["outcome"], "Failed");
    assert_eq!(output["bytes"], " ".repeat(32));

    let utf8_offset = parent.original_record.find('汉').unwrap() as u64;
    args.byte_offset = utf8_offset;
    args.byte_count = 4;
    let utf8_page = registry.read_check(&args).unwrap();
    let (header, body) = page(&utf8_page);
    assert_eq!(body, "汉");
    assert_eq!(header["next_byte"], utf8_offset + 3);
    args.byte_offset = utf8_offset + 3;
    let utf8_page = registry.read_check(&args).unwrap();
    assert_eq!(page(&utf8_page).1, "🙂");
    args.byte_offset = utf8_offset + 1;
    let intent = registry
        .check_read_intent(
            ToolCallId::new("check-history-invalid-utf8").unwrap(),
            &args,
        )
        .unwrap();
    assert!(registry.authorizes_check_read(&intent));
    assert_eq!(intent.effect().recovery(), &EffectRecovery::SafeRetry);
    assert!(intent.egress_destinations().is_empty());
    let invalid = registry.execute_check_read(&intent).unwrap();
    assert_eq!(invalid.outcome(), EffectOutcome::Failed);
    assert!(
        invalid
            .result()
            .content()
            .as_str()
            .starts_with("Coding check record unavailable: ")
    );
    assert!(
        invalid
            .result()
            .content()
            .as_str()
            .contains("UTF-8 character boundary")
    );

    drop(registry);
    let workspace_handle = runtime.workspace_handle();
    let parent_requests_before = parent.requests.len();
    drop(runtime);
    let mut reopened = SessionRuntime::open_in_workspace(
        &parent_database,
        workspace_handle,
        parent_id.clone(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::Interactive,
        WorkspaceInstructionPolicy::Disabled,
    )
    .expect("reopen original parent");
    assert_eq!(
        reopened.collaboration_mode(),
        SessionCollaborationMode::Plan
    );
    let unexpected_child = Arc::new(AtomicUsize::new(0));
    reopened.attach_coding_child_registry(Arc::new(CodingChildRegistry::new(
        reopened.workspace_handle(),
        child_root.clone(),
        parent_id,
        descriptor,
        WorkspaceInstructionPolicy::Disabled,
        {
            let unexpected_child = Arc::clone(&unexpected_child);
            move |_| {
                unexpected_child.fetch_add(1, Ordering::SeqCst);
                Err(RuntimePortError::new(
                    "a reader must not create a child Provider",
                ))
            }
        },
    )));
    assert_eq!(parent.requests.len(), parent_requests_before);
    args.byte_offset = 0;
    args.byte_count = 8192;
    let reopened_registry = reopened.coding_child_registry_handle().unwrap();
    assert_eq!(
        reopened_registry.read_check(&args).unwrap(),
        parent.original_first_page
    );
    assert_eq!(unexpected_child.load(Ordering::SeqCst), 0);
    assert_eq!(child_factories.load(Ordering::SeqCst), 2);
    assert_eq!(child_requests.lock().unwrap().len(), 13);
    assert_eq!(
        std::fs::read(workspace.join("check-executions"))
            .unwrap()
            .len(),
        11
    );
    let child_counts_after = SqliteRuntimeJournal::open_read_only(&child_database, child_id)
        .unwrap()
        .durable_counts()
        .unwrap();
    assert_eq!(child_counts_after, child_counts_before);
}
