mod workspace_release {
    use super::*;
    use serde_json::json;
    use std::fs;

    struct Cleanup(PathBuf);

    impl Drop for Cleanup {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    struct ScriptedProvider {
        call: Option<(&'static str, serde_json::Value)>,
    }

    impl ProviderPort for ScriptedProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let attempt = request.attempt_id();
            Ok(match self.call.take() {
                Some((operation, args)) => child_tool_events(
                    attempt,
                    ToolCallId::new(format!("{operation}-{}", attempt.as_str())).unwrap(),
                    operation,
                    args.to_string(),
                ),
                None => child_summary_events(
                    attempt,
                    AssistantItemId::new(format!("summary-{}", attempt.as_str())).unwrap(),
                    "Done.",
                ),
            })
        }

        fn cancel(
            &mut self,
            _: &ModelAttemptId,
        ) -> Result<codepursuit_core::ProviderCancellationOutcome, RuntimePortError> {
            Ok(codepursuit_core::ProviderCancellationOutcome::ProviderConfirmedCancelled)
        }
    }

    impl CancellableProviderPort for ScriptedProvider {
        type Cancellation = NoopCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            NoopCancellation
        }

        fn set_tool_directory(
            &mut self,
            _: Vec<ProviderToolDefinition>,
        ) -> Result<(), RuntimePortError> {
            Ok(())
        }
    }

    fn run_task(
        parent: &mut SessionRuntime,
        label: &str,
        args: serde_json::Value,
    ) -> BackgroundCodingTask {
        dispatch_task(parent, label, args, false)
    }

    fn dispatch_task(
        parent: &mut SessionRuntime,
        label: &str,
        mut args: serde_json::Value,
        cancel_before_start: bool,
    ) -> BackgroundCodingTask {
        args["task"] = label.into();
        args["acceptance"] = "Report completion".into();
        args["background"] = true.into();
        let (_, dispatch) = dispatch_parent_coding_effect(parent, label, label, args);
        let registry = parent.coding_child_registry_handle().unwrap();
        let intent = dispatch.request().intent();
        let launch = registry
            .prepare_background_launch(
                intent,
                coding_child_binding(parent, &dispatch),
                coding_child_authorization(parent),
            )
            .unwrap()
            .unwrap();
        let task = parent
            .prepare_background_coding_task(&launch, intent)
            .unwrap();
        let result = CodingChildRegistry::launch_task_result(&task, intent).unwrap();
        if cancel_before_start {
            launch.cancel_unadmitted().unwrap();
            let cancelled = parent
                .mark_background_coding_task_terminal(
                    &task.spec.task_id,
                    BackgroundCodingTaskState::Cancelled,
                    &json!({"state":"cancelled","summary":"Cancelled before start"}).to_string(),
                )
                .unwrap();
            complete_parent_coding_effect(parent, dispatch, result, label);
            return cancelled;
        }
        let (wake, updates) = mpsc::channel();
        registry
            .start_background(
                launch,
                Arc::new(move || {
                    let _ = wake.send(());
                }),
            )
            .unwrap();
        complete_parent_coding_effect(parent, dispatch, result, label);
        while parent.has_live_background_coding_tasks() {
            updates.recv_timeout(Duration::from_secs(30)).unwrap();
            parent.reconcile_background_coding_tasks().unwrap();
        }
        let task = parent
            .background_coding_task_for_observation(&task.spec.task_id)
            .unwrap();
        assert_eq!(task.state, BackgroundCodingTaskState::Completed, "{task:?}");
        task
    }

    struct Fixture {
        parent: SessionRuntime,
        original: String,
        continuation: BackgroundCodingTask,
        independent: BackgroundCodingTask,
        continuation_file: PathBuf,
        independent_file: PathBuf,
        directory: Cleanup,
    }

    fn git(workspace: &std::path::Path, args: &[&str]) -> String {
        let result = std::process::Command::new("/usr/bin/git")
            .current_dir(workspace)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap().trim().to_owned()
    }

    fn scripted_parent(
        path: &str,
        initial: &str,
        script: impl Fn(usize) -> ScriptedProvider + Send + Sync + 'static,
    ) -> (Cleanup, SessionRuntime, String) {
        let (directory, seed) = test_child_runtime("workspace-release");
        let cleanup = Cleanup(directory.clone());
        let descriptor = seed.current_descriptor().clone();
        drop(seed);
        let workspace = directory.join("workspace");
        fs::create_dir(&workspace).unwrap();
        git(&workspace, &["init", "-q"]);
        fs::write(workspace.join(path), initial).unwrap();
        git(&workspace, &["add", path]);
        git(&workspace, &["commit", "-q", "-m", "base"]);
        let base = git(&workspace, &["rev-parse", "HEAD"]);
        let database = directory.join("parent.db");
        let mut parent = SessionRuntime::create(
            &database,
            &workspace,
            SessionId::new("release-parent").unwrap(),
            WorkspaceId::new("release-workspace").unwrap(),
            &descriptor,
            BuiltinToolPolicy::Coding,
            SessionApproval::Full,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        let invocation = AtomicUsize::new(0);
        let registry = CodingChildRegistry::new(
            parent.workspace_handle(),
            database.with_added_extension("coding-data"),
            parent.projection().session_id().clone(),
            descriptor,
            WorkspaceInstructionPolicy::Disabled,
            move |_| Ok(Box::new(script(invocation.fetch_add(1, Ordering::SeqCst)))),
        );
        parent.attach_coding_child_registry(Arc::new(registry));
        parent.set_coding_child_enabled(true);
        (cleanup, parent, base)
    }

    fn completed_tasks() -> Fixture {
        let (cleanup, mut parent, base) = scripted_parent(".gitignore", "ignored.txt\n", |step| {
            let content = [None, Some("B"), Some("C")][step];
            ScriptedProvider {
                call: content.map(|text| {
                    (
                        WORKSPACE_WRITE_OPERATION,
                        json!({"schema_version": 1, "path": "result.txt", "content": text}),
                    )
                }),
            }
        });
        let workspace = cleanup.0.join("workspace");
        let registry = parent.coding_child_registry_handle().unwrap();
        let a = run_task(&mut parent, "original", json!({"base_commit": base}));
        let b = run_task(
            &mut parent,
            "continuation",
            json!({"child_session_id": a.spec.child_session_id}),
        );
        let c = run_task(&mut parent, "independent", json!({"base_commit": base}));
        assert_ne!(a.spec.task_id, b.spec.task_id);
        assert_eq!(a.spec.child_session_id, b.spec.child_session_id);
        assert_ne!(b.spec.child_session_id, c.spec.child_session_id);
        // Changes and integration already reject A once the child has advanced to B.
        let Err(stale) = registry.open_stopped_workspace(&a.spec.task_id) else {
            panic!("the original task can still inspect its continuation");
        };
        assert!(stale.contains("child has advanced"), "{stale}");
        let result_path = |task: &BackgroundCodingTask| {
            registry
                .open_stopped_workspace(&task.spec.task_id)
                .unwrap()
                .workspace
                .root_path()
                .join("result.txt")
        };
        let continuation = result_path(&b);
        let independent = result_path(&c);
        assert_eq!(fs::read(&continuation).unwrap(), b"B");
        assert_eq!(fs::read(&independent).unwrap(), b"C");
        assert!(!workspace.join("result.txt").try_exists().unwrap());

        Fixture {
            parent,
            original: a.spec.task_id,
            continuation: b,
            independent: c,
            continuation_file: continuation,
            independent_file: independent,
            directory: cleanup,
        }
    }

    impl Fixture {
        fn release(&mut self, commands: String, mut provider: ScriptedProvider) -> String {
            let mut diagnostics = Vec::new();
            let prompt = provider
                .call
                .as_ref()
                .map(|_| "Release the child workspace".to_owned());
            let exit = crate::serve_cli(
                &mut self.parent,
                &mut provider,
                std::io::Cursor::new(commands),
                &mut Vec::new(),
                &mut diagnostics,
                crate::CliOptions {
                    prompt,
                    attachments: Vec::new(),
                    interactive: true,
                    input_echoes_to_diagnostics: false,
                    json: false,
                    interactive_approval: false,
                    local_config_display: None,
                },
            )
            .unwrap();
            let diagnostics = String::from_utf8(diagnostics).unwrap();
            assert_eq!(exit, crate::RunExit::Success, "{diagnostics}");
            assert!(provider.call.is_none(), "{diagnostics}");
            diagnostics
        }

        fn assert_preserved(&self, diagnostics: &str) {
            let store = self.parent.tool_output_store_handle();
            let lifetime = |task: &BackgroundCodingTask| {
                store
                    .read_background_coding_root(&task.spec.child_session_id)
                    .unwrap()
                    .lifetime
            };
            assert_eq!(fs::read(&self.independent_file).unwrap(), b"C");
            assert_eq!(
                lifetime(&self.independent),
                BackgroundCodingRootLifetime::Retained
            );
            let parent = self.parent.workspace_handle();
            assert!(!parent.root_path().join("result.txt").try_exists().unwrap());
            assert_eq!(
                fs::read(&self.continuation_file).unwrap(),
                b"B",
                "{diagnostics}"
            );
            assert_eq!(
                lifetime(&self.continuation),
                BackgroundCodingRootLifetime::Retained
            );
        }
    }

    #[test]
    fn repeated_integration_preserves_parent_edits_across_child_continuations() {
        const PATH: &str = "settings.txt";
        const CHILD: [&str; 4] = [
            "a\nb\nbase\nd\ne\n",
            "a\nb\nc\nd\ne\n",
            "A\nb\nC\nd\ne\n",
            "A\nb\nC2\nd\ne\n",
        ];
        let (_cleanup, mut parent, base) = scripted_parent(PATH, CHILD[0], |i| ScriptedProvider {
            call: Some((
                WORKSPACE_PATCH_OPERATION,
                json!({"schema_version": 1, "path": PATH, "edits": [{
                    "old_text": CHILD[i],
                    "new_text": CHILD[i + 1],
                }]}),
            )),
        });
        let workspace = parent.workspace_handle();
        let file = workspace.root_path().join(PATH);
        let index = workspace.root_path().join(".git/index");
        let staged = fs::read(&index).unwrap();
        let mut task = run_task(&mut parent, "edit-1", json!({"base_commit": base}));
        let child = task.spec.child_session_id.clone();
        let expected = [CHILD[1], "A\nb\nC\nd\nE\n", "A\nb\nC2\nd\nE\n"];
        for (i, contents) in expected.into_iter().enumerate() {
            let revision = i + 1;
            if revision > 1 {
                task = run_task(
                    &mut parent,
                    &format!("edit-{revision}"),
                    json!({"child_session_id": child}),
                );
                assert_eq!(task.spec.child_session_id, child);
            }

            ScriptedProvider::integrate(&mut parent, &task, PATH, revision);
            assert_eq!(fs::read_to_string(&file).unwrap(), contents);
            assert_eq!(fs::read(&index).unwrap(), staged);
            if revision == 1 {
                fs::write(&file, "A\nb\nc\nd\nE\n").unwrap();
            }
        }
    }

    #[test]
    fn repeated_integration_restores_base_removes_additions_and_recreates_deleted_files() {
        let pending = Arc::new(Mutex::new(None));
        let script = Arc::clone(&pending);
        let (_cleanup, mut parent, base) =
            scripted_parent("tracked.txt", "base\n", move |_| ScriptedProvider {
                call: script.lock().unwrap().take(),
            });
        let registry = parent.coding_child_registry_handle().unwrap();
        let workspace = parent.workspace_handle();
        let mut task = run_task(&mut parent, "open", json!({"base_commit": base}));
        let child = task.spec.child_session_id.clone();
        // An explicit preview is still needed when the path no longer differs from H.
        let changes = [
            ("tracked.txt", Some("edited\n"), None),
            ("tracked.txt", Some("base\n"), Some("base\n")),
            ("tracked.txt", None, None),
            ("tracked.txt", Some("rebuilt\n"), None),
            ("added.txt", Some("new\n"), None),
            ("added.txt", None, Some("")),
        ];
        for (i, (path, contents, preview_text)) in changes.into_iter().enumerate() {
            let mut args = json!({"path": path});
            let source = registry.open_stopped_workspace(&task.spec.task_id).unwrap();
            add_read_version(&source.workspace, path, &mut args);
            drop(source);
            let operation = if let Some(text) = contents {
                args["content"] = text.into();
                WORKSPACE_WRITE_OPERATION
            } else {
                WORKSPACE_DELETE_OPERATION
            };
            *pending.lock().unwrap() = Some((operation, args));
            task = run_task(
                &mut parent,
                &format!("change-{i}"),
                json!({"child_session_id": child}),
            );
            assert_eq!(task.spec.child_session_id, child);
            let preview = ScriptedProvider::integrate(&mut parent, &task, path, i + 1);
            if let Some(text) = preview_text {
                assert_eq!(preview["text"], text);
            }
            let file = workspace.root_path().join(path);
            match contents {
                Some(text) => assert_eq!(fs::read_to_string(file).unwrap(), text),
                None => assert!(!file.try_exists().unwrap()),
            }
        }
    }

    #[test]
    fn repeated_integration_rejects_recreating_an_addition_deleted_by_the_parent() {
        use codepursuit_core::{ManagedMutationOperation, ManagedMutationStatus};
        use codepursuit_protocol::{
            CanonicalToolOutcome, NotExecutedToolOutcome, ToolNotExecutedReason,
        };

        const PATH: &str = "added.txt";
        let (_cleanup, mut parent, base) =
            scripted_parent("tracked.txt", "base\n", |step| ScriptedProvider {
                call: Some(match step {
                    0 => (
                        WORKSPACE_WRITE_OPERATION,
                        json!({"path": PATH, "content": "v1\n"}),
                    ),
                    1 => (
                        WORKSPACE_PATCH_OPERATION,
                        json!({"path": PATH, "edits": [{
                            "old_text": "v1\n", "new_text": "v2\n"
                        }]}),
                    ),
                    _ => panic!("unexpected child invocation {step}"),
                }),
            });
        let workspace = parent.workspace_handle();
        let file = workspace.root_path().join(PATH);
        let index = workspace.root_path().join(".git/index");
        let staged = fs::read(&index).unwrap();
        let first = run_task(&mut parent, "add", json!({"base_commit": base}));
        let adopted = ScriptedProvider::integrate(&mut parent, &first, PATH, 1);
        assert_eq!(fs::read(&file).unwrap(), b"v1\n");

        let mut delete = json!({"path": PATH});
        add_read_version(&workspace, PATH, &mut delete);
        let removal =
            ScriptedProvider::parent_call(&mut parent, 2, WORKSPACE_DELETE_OPERATION, delete);
        assert_eq!(
            removal.effect().map(|effect| effect.phase()),
            Some(ToolEffectPhase::OutcomeRecorded(EffectOutcome::Applied))
        );
        assert!(!file.try_exists().unwrap());
        let writes = parent.projection().managed_mutations().to_vec();
        assert_eq!(writes.len(), 2);
        assert_eq!(writes[0].operation(), ManagedMutationOperation::Create);
        assert_eq!(writes[1].operation(), ManagedMutationOperation::Delete);
        assert_eq!(
            parent
                .projection()
                .managed_mutation_status(writes[1].mutation_id()),
            Some(ManagedMutationStatus::Finalized)
        );

        let next = run_task(
            &mut parent,
            "revise",
            json!({"child_session_id": first.spec.child_session_id}),
        );
        assert_eq!(next.spec.child_session_id, first.spec.child_session_id);
        assert_ne!(next.spec.task_id, first.spec.task_id);
        let (args, preview) = ScriptedProvider::integration_args(&parent, &next, PATH, 3);
        assert!(
            preview["text"]
                .as_str()
                .unwrap()
                .lines()
                .any(|line| line == "+v2")
        );
        assert_ne!(preview["source_version"], adopted["source_version"]);
        assert!(args.get("read_version").is_none());
        let call = ScriptedProvider::parent_call(&mut parent, 3, CODING_INTEGRATE_OPERATION, args);
        let Some(CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
            reason: ToolNotExecutedReason::ProposalRejected { message },
        })) = call.committed_outcome()
        else {
            panic!(
                "expected a rejected integration, got {:?}",
                call.committed_outcome()
            );
        };
        assert!(message.contains("parent removed or moved"), "{message}");
        assert!(call.intent().is_none());
        assert!(call.effects().is_empty());
        assert!(!file.try_exists().unwrap());
        assert_eq!(parent.projection().managed_mutations(), writes.as_slice());
        assert_eq!(fs::read(&index).unwrap(), staged);
    }

    fn add_read_version(workspace: &ManagedWorkspace, path: &str, args: &mut serde_json::Value) {
        if workspace.root_path().join(path).try_exists().unwrap() {
            let target = codepursuit_core::WorkspaceRelativePathV1::new(path).unwrap();
            let current = workspace.read_file_metadata(&target).unwrap();
            args["read_version"] = current.read_version().into();
        }
    }

    impl ScriptedProvider {
        fn integrate(
            parent: &mut SessionRuntime,
            task: &BackgroundCodingTask,
            path: &str,
            revision: usize,
        ) -> serde_json::Value {
            let (args, preview) = Self::integration_args(parent, task, path, revision);
            let call = Self::parent_call(parent, revision, CODING_INTEGRATE_OPERATION, args);
            assert_eq!(
                call.effect().map(|effect| effect.phase()),
                Some(ToolEffectPhase::OutcomeRecorded(EffectOutcome::Applied)),
                "integration {revision}: {:?}",
                call.committed_outcome()
            );
            assert_eq!(parent.projection().managed_mutations().len(), revision);

            // Plan from the recorded edit, including deletions and later merges
            // that preserve parent changes. Only the parent path belongs in the event.
            let check = codepursuit_extensions::AfterEditHook::new(
                "check".into(),
                vec!["true".into()],
                None,
                Duration::from_secs(1),
            )
            .unwrap();
            let hooks = crate::hooks::HookRegistry::new(parent.workspace_handle(), vec![check]);
            let projection = parent.projection();
            let turn = projection.current_turn().unwrap();
            let planned = hooks
                .plan(projection.session_id(), turn.id(), &turn.attempts()[0])
                .unwrap();
            assert_eq!(planned.len(), 1);
            let event: serde_json::Value =
                serde_json::from_str(planned[0].normalized_arguments()).unwrap();
            assert_eq!(event["changed_paths"], json!([path]));
            preview
        }

        fn integration_args(
            parent: &SessionRuntime,
            task: &BackgroundCodingTask,
            path: &str,
            revision: usize,
        ) -> (serde_json::Value, serde_json::Value) {
            let registry = parent.coding_child_registry_handle().unwrap();
            let mut args = json!({"task_id": task.spec.task_id, "path": path});
            let preview_id = ToolCallId::new(format!("preview-{revision}")).unwrap();
            let intent = registry
                .changes_intent(preview_id, &args.to_string())
                .unwrap();
            let preview = registry
                .execute_changes(&intent, ProcessCancellation::default())
                .unwrap();
            let result = preview.result().content().as_str();
            assert_eq!(preview.outcome(), EffectOutcome::Applied, "{result}");
            let preview: serde_json::Value = serde_json::from_str(result).unwrap();
            args["source_version"] = preview["source_version"].clone();
            add_read_version(&parent.workspace_handle(), path, &mut args);
            (args, preview)
        }

        fn parent_call<'a>(
            parent: &'a mut SessionRuntime,
            revision: usize,
            operation: &'static str,
            args: serde_json::Value,
        ) -> &'a codepursuit_core::ToolCallState {
            let path = args["path"].as_str().unwrap();
            let prompt = match operation {
                CODING_INTEGRATE_OPERATION => format!("Integrate {path}"),
                WORKSPACE_DELETE_OPERATION => format!("Delete {path}"),
                _ => panic!("unexpected parent operation {operation}"),
            };
            let mut provider = Self {
                call: Some((operation, args)),
            };
            let mut step = parent
                .start_turn_step(
                    CommandId::new(format!("apply-{revision}")).unwrap(),
                    TurnId::new(format!("integration-{revision}")).unwrap(),
                    prompt,
                    Vec::new(),
                )
                .unwrap();
            while let RuntimeStep::ProviderDispatch {
                attempt_id,
                request,
            } = step
            {
                step = parent
                    .complete_provider_step(attempt_id, provider.send(request))
                    .unwrap();
            }
            assert_eq!(
                step,
                RuntimeStep::Blocked(RuntimeProgress::Terminal(
                    codepursuit_core::TurnTerminalState::Committed
                ))
            );
            let turn = parent.projection().current_turn().unwrap();
            &turn.attempts()[0].tool_calls()[0]
        }
    }

    #[test]
    fn old_task_release_preserves_unintegrated_continuation_and_independent_child() {
        let mut fixture = completed_tasks();
        let commands = format!(
            "/tasks release {0}\n/tasks release {0}\n/exit\n",
            fixture.original
        );
        let diagnostics = fixture.release(commands, ScriptedProvider { call: None });
        fixture.assert_preserved(&diagnostics);
        assert!(diagnostics.contains("child has advanced"), "{diagnostics}");
        assert!(
            diagnostics.contains(&fixture.continuation.spec.task_id),
            "{diagnostics}"
        );
    }

    #[test]
    fn pending_integration_preview_shows_prepared_content_and_rejects_a_changed_source() {
        let mut fixture = completed_tasks();
        let parent = &mut fixture.parent;
        parent
            .set_permission_mode(SessionApproval::Interactive)
            .unwrap();
        let registry = parent.coding_child_registry_handle().unwrap();
        let mut args = json!({"task_id": fixture.continuation.spec.task_id, "path": "result.txt"});
        let intent = registry
            .changes_intent(ToolCallId::new("changes").unwrap(), &args.to_string())
            .unwrap();
        let changes = registry
            .execute_changes(&intent, ProcessCancellation::default())
            .unwrap();
        let preview: serde_json::Value =
            serde_json::from_str(changes.result().content().as_str()).unwrap();
        args["source_version"] = preview["source_version"].clone();
        let mut provider = ScriptedProvider {
            call: Some((CODING_INTEGRATE_OPERATION, args)),
        };
        let RuntimeStep::ProviderDispatch {
            attempt_id,
            request,
        } = parent
            .start_turn_step(
                CommandId::new("preview").unwrap(),
                TurnId::new("preview").unwrap(),
                "Integrate result.txt".into(),
                Vec::new(),
            )
            .unwrap()
        else {
            panic!("expected a provider dispatch");
        };
        assert!(matches!(
            parent
                .complete_provider_step(attempt_id, provider.send(request))
                .unwrap(),
            RuntimeStep::Blocked(RuntimeProgress::ApprovalPending { .. })
        ));
        let screens = |runtime: &mut SessionRuntime| {
            [
                crate::cli::live_signal_tests::integration_approval_text(runtime),
                crate::tui::integration_approval_text(runtime),
            ]
        };
        for text in screens(parent) {
            assert!(text.contains("+++ b/result.txt"), "{text}");
            assert!(text.contains("+B"), "{text}");
        }
        fs::write(&fixture.continuation_file, "changed").unwrap();
        for text in screens(parent) {
            assert!(
                text.contains("parent file or coding result changed"),
                "{text}"
            );
            assert!(!text.contains("+B"), "{text}");
        }
        assert!(
            !parent
                .workspace_handle()
                .root_path()
                .join("result.txt")
                .exists()
        );
    }

    #[test]
    fn child_release_preserves_unconfirmed_changes() {
        let mut fixture = completed_tasks();
        let args = json!({"child_session_id": fixture.continuation.spec.child_session_id});
        let diagnostics = fixture.release(
            String::new(),
            ScriptedProvider {
                call: Some((CODING_RELEASE_OPERATION, args)),
            },
        );
        fixture.assert_preserved(&diagnostics);
    }

    fn confirmation(message: &str) -> &str {
        message
            .split_once("--discard ")
            .unwrap_or_else(|| panic!("{message}"))
            .1
            .split_whitespace()
            .next()
            .unwrap()
    }

    #[test]
    fn discard_requires_the_current_task_and_exact_files_and_keeps_history() {
        let mut fixture = completed_tasks();
        let b = &fixture.continuation.spec.task_id;
        let c = &fixture.independent.spec.task_id;
        let parent = &mut fixture.parent;
        let prompt = parent
            .release_background_coding_task(b)
            .unwrap_err()
            .to_string();
        assert!(
            prompt.contains("result.txt") && prompt.contains(b),
            "{prompt}"
        );
        assert!(
            prompt.contains(
                fixture
                    .continuation_file
                    .parent()
                    .unwrap()
                    .to_str()
                    .unwrap()
            )
        );
        assert!(prompt.contains("cp -aT --") && prompt.contains("verify"));
        let token = confirmation(&prompt);
        for other in [&fixture.original, c] {
            assert!(
                parent
                    .release_background_coding_task_with_discard(other, Some(token))
                    .is_err()
            );
        }
        assert_eq!(fs::read(&fixture.continuation_file).unwrap(), b"B");
        fs::write(&fixture.continuation_file, "X").unwrap();
        let stale = parent
            .release_background_coding_task_with_discard(b, Some(token))
            .unwrap_err()
            .to_string();
        assert!(stale.contains("stale"), "{stale}");
        let fresh = confirmation(&stale);
        assert_ne!(token, fresh);
        assert_eq!(fs::read(&fixture.continuation_file).unwrap(), b"X");
        let command = format!("release {b} --discard {fresh}");
        let result = crate::cli::release_task(parent, &command).unwrap();
        assert!(result.contains("workspace released"), "{result}");
        assert!(
            !fixture
                .continuation_file
                .parent()
                .unwrap()
                .try_exists()
                .unwrap()
        );
        assert!(!parent.release_background_coding_task(b).unwrap());
        let mut journal = codepursuit_storage::SqliteRuntimeJournal::open(
            fixture.directory.0.join("parent.db"),
            parent.projection().session_id().clone(),
        )
        .unwrap();
        let child = &fixture.continuation.spec.child_session_id;
        assert!(
            journal
                .cancel_background_coding_root_release(child)
                .is_err()
        );
        assert_eq!(
            journal.background_coding_root(child).unwrap().lifetime,
            BackgroundCodingRootLifetime::Released
        );
        assert_eq!(
            parent.background_coding_task_for_observation(b).unwrap(),
            fixture.continuation
        );
        assert_eq!(fs::read(&fixture.independent_file).unwrap(), b"C");
    }

    #[test]
    fn release_compares_ignored_files_permissions_and_child_commits_to_the_initial_checkout() {
        use std::os::unix::fs::PermissionsExt;
        let mut fixture = completed_tasks();
        let directory = fixture.continuation_file.parent().unwrap();
        let database = fixture.directory.0.join("parent.db");
        let root = fixture
            .parent
            .tool_output_store_handle()
            .read_background_coding_root(&fixture.continuation.spec.child_session_id)
            .unwrap();
        let preview = || crate::coding_workspace::release_preview(&database, &root).unwrap();
        fs::remove_file(&fixture.continuation_file).unwrap();
        assert!(preview().is_none());
        let ignored = directory.join("ignored.txt");
        fs::write(&ignored, "untracked").unwrap();
        assert!(preview().unwrap().summary.contains("ignored.txt"));
        fs::remove_file(ignored).unwrap();
        let tracked = directory.join(".gitignore");
        let permissions = fs::metadata(&tracked).unwrap().permissions();
        fs::set_permissions(
            &tracked,
            fs::Permissions::from_mode(permissions.mode() ^ 0o100),
        )
        .unwrap();
        assert!(preview().unwrap().summary.contains(".gitignore"));
        fs::set_permissions(&tracked, permissions).unwrap();
        assert!(preview().is_none());
        git(
            directory,
            &["commit", "-q", "--allow-empty", "-m", "child-only commit"],
        );
        assert!(preview().unwrap().summary.contains(".git/HEAD"));
        assert!(
            fixture
                .parent
                .release_background_coding_task(&fixture.continuation.spec.task_id)
                .is_err()
        );
        assert!(directory.is_dir());
    }

    #[test]
    fn accepted_continuation_cancelled_before_start_invalidates_previous_token() {
        let mut fixture = completed_tasks();
        let parent = &mut fixture.parent;
        let previous = &fixture.continuation.spec.task_id;
        let prompt = parent
            .release_background_coding_task(previous)
            .unwrap_err()
            .to_string();
        let cancelled = dispatch_task(
            parent,
            "cancelled",
            json!({"child_session_id": fixture.continuation.spec.child_session_id}),
            true,
        );
        assert_eq!(cancelled.start_sequence, None);
        let latest = &cancelled.spec.task_id;
        let stale = parent
            .release_background_coding_task_with_discard(previous, Some(confirmation(&prompt)))
            .unwrap_err()
            .to_string();
        assert!(stale.contains(latest), "{stale}");
        let fresh = parent
            .release_background_coding_task(latest)
            .unwrap_err()
            .to_string();
        assert_ne!(confirmation(&prompt), confirmation(&fresh));
        fixture.assert_preserved(&fresh);
    }

    #[test]
    fn pending_release_before_any_unlink_can_be_abandoned_after_an_edit() {
        let mut fixture = completed_tasks();
        let parent = &mut fixture.parent;
        let child = &fixture.continuation.spec.child_session_id;
        let mut journal = codepursuit_storage::SqliteRuntimeJournal::open(
            fixture.directory.0.join("parent.db"),
            parent.projection().session_id().clone(),
        )
        .unwrap();
        let original = journal.background_coding_root(child).unwrap();
        assert!(
            journal
                .cancel_background_coding_root_release(child)
                .is_err()
        );
        journal
            .mark_background_coding_root_release_pending(child)
            .unwrap();
        drop(journal);
        assert!(
            parent
                .background_coding_dispatch_barrier()
                .unwrap()
                .is_some()
        );
        fs::write(&fixture.continuation_file, "after interruption").unwrap();
        let task = &fixture.continuation.spec.task_id;
        let prompt = parent
            .release_background_coding_task(task)
            .unwrap_err()
            .to_string();
        assert!(prompt.contains("result.txt"), "{prompt}");
        assert_eq!(
            fs::read(&fixture.continuation_file).unwrap(),
            b"after interruption"
        );
        let restored = parent
            .tool_output_store_handle()
            .read_background_coding_root(child)
            .unwrap();
        assert_eq!(restored.spec, original.spec);
        assert_eq!(restored.setup_phase, original.setup_phase);
        assert_eq!(restored.lifetime, BackgroundCodingRootLifetime::Retained);
        assert!(
            parent
                .background_coding_dispatch_barrier()
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn atomic_save_during_release_keeps_the_edit_and_unblocks_parent() {
        let mut fixture = completed_tasks();
        let parent = &mut fixture.parent;
        let task = &fixture.continuation.spec.task_id;
        let prompt = parent
            .release_background_coding_task(task)
            .unwrap_err()
            .to_string();
        let path = fixture.continuation_file.clone();
        let edit = fixture.directory.0.join("editor-save");
        fs::write(&edit, "replacement").unwrap();
        crate::coding_workspace::release_hooks::BEFORE_DETACH.set(Some(Box::new(move || {
            fs::rename(edit, path).unwrap();
        })));
        let outcome =
            parent.release_background_coding_task_with_discard(task, Some(confirmation(&prompt)));
        assert!(outcome.is_err(), "{outcome:?}");
        assert_eq!(
            fs::read(&fixture.continuation_file).unwrap(),
            b"replacement"
        );
        assert!(
            parent
                .background_coding_dispatch_barrier()
                .unwrap()
                .is_none()
        );
        assert_eq!(
            parent
                .tool_output_store_handle()
                .read_background_coding_root(&fixture.continuation.spec.child_session_id)
                .unwrap()
                .lifetime,
            BackgroundCodingRootLifetime::Retained
        );
        let fresh = parent
            .release_background_coding_task(task)
            .unwrap_err()
            .to_string();
        assert_ne!(confirmation(&prompt), confirmation(&fresh));
    }

    #[test]
    fn parent_cleanup_resumes_after_unlink_and_protects_late_files() {
        use crate::{SessionDeleteRequest, SessionDeleteStatus, delete_sessions};

        let fixture = completed_tasks();
        let session_id = fixture.parent.projection().session_id().clone();
        let directory = &fixture.directory.0;
        drop(fixture.parent);
        fs::remove_file(&fixture.continuation_file).unwrap();
        fs::remove_file(&fixture.independent_file).unwrap();
        let config_path = deletion_config(directory, &session_id);
        let preview = delete_sessions(
            &config_path,
            SessionDeleteRequest::Preview {
                session_id: session_id.clone(),
            },
        )
        .unwrap();
        crate::coding_workspace::release_hooks::INTERRUPT_AFTER_UNLINK.set(true);
        let report = delete_sessions(
            &config_path,
            SessionDeleteRequest::Apply {
                session_id,
                confirm_scope: preview.scope_token.unwrap(),
                discard_unresolved: false,
            },
        )
        .unwrap();
        assert_eq!(
            report.status,
            SessionDeleteStatus::CleanupPending,
            "{report:?}"
        );
        assert!(
            report
                .blockers
                .join(" ")
                .contains("interrupted after the first unlink"),
            "{report:?}"
        );
        let roots: Vec<_> = fs::read_dir(directory.join("parent.db.coding-roots"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_dir())
            .collect();
        assert_eq!(roots.len(), 1);
        let late = roots[0].join("late");
        fs::write(&late, "new work").unwrap();
        let retry = || delete_sessions(&config_path, SessionDeleteRequest::Retry).unwrap();
        let blocked = retry();
        assert_eq!(blocked.status, SessionDeleteStatus::CleanupPending);
        assert!(blocked.blockers.join(" ").contains("late"), "{blocked:?}");
        assert_eq!(fs::read(&late).unwrap(), b"new work");
        fs::rename(late, directory.join("saved")).unwrap();
        let done = retry();
        assert_eq!(done.status, SessionDeleteStatus::Deleted, "{done:?}");
        assert!(!roots[0].exists());
        assert_eq!(fs::read(directory.join("saved")).unwrap(), b"new work");
    }

    fn deletion_config(directory: &std::path::Path, session_id: &SessionId) -> PathBuf {
        let config_path = directory.join("config.json");
        let config = json!({
            "schema_version": 2,
            "database_path": directory.join("parent.db"),
            "workspace_root": directory.join("workspace"),
            "session_id": session_id, "workspace_id": "release-workspace",
            "provider": {
                "kind": "openai", "origin": "https://provider.invalid", "base_path": "/v1",
                "destination_fingerprint": "release-target", "api_revision": "2026-08-24",
                "model": "fixture-model", "transport_options_fingerprint": "release-transport",
                "credential_env": "CODEPURSUIT_RELEASE_UNUSED"
            },
            "builtin_policy": "coding", "approval_policy": "full", "instruction_policy": "disabled",
            "egress": {"expires_at_unix_ms": u64::MAX}
        });
        fs::write(&config_path, config.to_string()).unwrap();
        config_path
    }

    #[test]
    fn parent_delete_confirmation_expires_after_new_child_write() {
        use crate::{SessionDeleteRequest, SessionDeleteStatus, delete_sessions};

        let fixture = completed_tasks();
        let session_id = fixture.parent.projection().session_id().clone();
        drop(fixture.parent);
        let config_path = deletion_config(&fixture.directory.0, &session_id);
        let preview = delete_sessions(
            &config_path,
            SessionDeleteRequest::Preview {
                session_id: session_id.clone(),
            },
        )
        .unwrap();
        assert_eq!(preview.status, SessionDeleteStatus::Preview, "{preview:?}");
        assert!(
            preview
                .child_coding_ids
                .contains(&fixture.continuation.spec.child_session_id)
        );
        assert!(
            preview
                .child_coding_ids
                .contains(&fixture.independent.spec.child_session_id)
        );
        fs::write(&fixture.continuation_file, "B after preview").unwrap();
        let report = delete_sessions(
            &config_path,
            SessionDeleteRequest::Apply {
                session_id,
                confirm_scope: preview.scope_token.unwrap(),
                discard_unresolved: false,
            },
        )
        .unwrap();
        assert_eq!(
            report.status,
            SessionDeleteStatus::Blocked,
            "B {:?}, C {:?}, blockers {:?}",
            fs::read_to_string(&fixture.continuation_file),
            fs::read_to_string(&fixture.independent_file),
            report.blockers,
        );
        assert_eq!(fs::read(&fixture.independent_file).unwrap(), b"C");
        assert_eq!(
            fs::read(&fixture.continuation_file).unwrap(),
            b"B after preview"
        );
    }
}
