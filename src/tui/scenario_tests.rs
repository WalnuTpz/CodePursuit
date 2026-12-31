use super::{
    InspectorTarget, OwnerAdapter, OwnerEvent, RenderMailbox, TuiInput, previous_background_window,
    render, serve_terminal_events, serve_tui,
};
use crate::response_language::ResponseLanguage;
use crate::{
    BuiltinToolPolicy, CancellableProviderPort, DispatchCancellation, PROCESS_RUN_OPERATION,
    Product, ProductConfig, ProductViewContent, RunExit, SessionApproval, SessionRuntime, ToolView,
    ToolViewState, WORKSPACE_MOVE_OPERATION, WORKSPACE_PATCH_OPERATION, WORKSPACE_READ_OPERATION,
    WORKSPACE_WRITE_OPERATION, WorkspaceInstructionPolicy,
};
use codepursuit_core::{
    ProviderApiSurfaceV1, ProviderKind, ProviderModelIdentity, ProviderTargetV1,
};
use codepursuit_protocol::{
    AssistantItemId, ModelAttemptId, SessionId, ToolCallId, ToolOutputStream,
};
use codepursuit_providers::AvailableModel;
use codepursuit_storage::SessionDescriptor;
use codepursuit_storage::page_retained_background_output;
use codepursuit_testkit::{
    FixtureProvider, FixtureProviderEvent, FixtureProviderExchange, FixtureProviderRequest,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub(super) struct TestDirectory(PathBuf);

impl TestDirectory {
    pub(super) fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-tui-scenario-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn background_output_navigation_skips_the_gap_and_keeps_live_eof_pollable() {
    let head = b"head";
    let tail = b"tail";
    let gap = page_retained_background_output(head, tail, 100, 104, 4, true).unwrap();
    assert_eq!(gap.bytes, tail);
    assert_eq!(gap.offset, 104);
    assert_eq!(gap.next_offset, Some(108));
    assert_eq!(
        previous_background_window(&gap).map(|window| window.offset),
        Some(0)
    );

    let stale_cursor = page_retained_background_output(head, tail, 100, 6, 4, true).unwrap();
    assert!(stale_cursor.bytes.is_empty());
    assert_eq!(stale_cursor.next_offset, Some(104));
    assert_eq!(
        previous_background_window(&stale_cursor).map(|window| window.offset),
        Some(0)
    );

    let live_eof = page_retained_background_output(head, tail, 100, 108, 4, true).unwrap();
    let settled_eof = page_retained_background_output(head, tail, 100, 108, 4, false).unwrap();
    assert!(live_eof.bytes.is_empty());
    assert_eq!(live_eof.next_offset, Some(108));
    assert_eq!(settled_eof.next_offset, None);
    assert_eq!(
        previous_background_window(&live_eof).map(|window| window.offset),
        Some(104)
    );
    assert_eq!(
        previous_background_window(&settled_eof).map(|window| window.offset),
        Some(104)
    );

    let empty_head = page_retained_background_output(b"", tail, 100, 100, 4, false).unwrap();
    assert_eq!(
        previous_background_window(&empty_head).map(|window| window.offset),
        None
    );
}

#[test]
fn previous_page_can_end_with_a_binary_lead_byte() {
    let mut bytes = vec![b'a'; 4097];
    bytes[0] = 0xe6;
    let read = |window: super::OutputWindow| {
        let page =
            page_retained_background_output(&bytes, b"", 0, window.offset, window.max_bytes, false)
                .unwrap();
        window.text_page(page, crate::tools::output_text::background)
    };
    let last = read(super::latest_background_window(&read(
        super::OutputWindow::at(0),
    )));
    assert_eq!(last.offset, 1);
    let prefix = read(previous_background_window(&last).unwrap());
    assert_eq!(prefix.bytes, [0xe6]);
    assert_eq!(prefix.next_offset, Some(1));
}

#[test]
fn a_new_gap_can_shorten_the_latest_window_during_the_read() {
    let head = vec![b'h'; 8192];
    let tail = vec![b't'; 8192];
    let initial = page_retained_background_output(&head, &tail[..4098], 0, 0, 4096, true).unwrap();
    let window = super::latest_background_window(&initial);
    let page =
        page_retained_background_output(&head, &tail, 15, window.offset, window.max_bytes, true)
            .unwrap();
    let page = window.text_page(page, crate::tools::output_text::background);
    assert_eq!(page.bytes, b"h");
    assert_eq!(page.next_offset, Some(8207));
}

#[test]
fn latest_and_previous_background_pages_meet_at_a_character_boundary() {
    for gap in [0, 129] {
        let tail = format!("路径/{}🧪{}", "a".repeat(4090), "z".repeat(4094));
        let read = |window: super::OutputWindow| {
            let page = page_retained_background_output(
                b"head",
                tail.as_bytes(),
                gap,
                window.offset,
                window.max_bytes,
                false,
            )
            .unwrap();
            window.text_page(page, crate::tools::output_text::background)
        };
        let first = read(super::OutputWindow::at(0));
        let last = read(super::latest_background_window(&first));
        assert_eq!(last.bytes, vec![b'z'; 4094]);
        let previous = read(previous_background_window(&last).unwrap());
        assert_eq!(previous.offset + previous.bytes.len() as u64, last.offset);
        assert!(str::from_utf8(&previous.bytes).unwrap().ends_with('🧪'));
        assert_eq!(previous.next_offset, Some(last.offset));
        assert_eq!(read(super::OutputWindow::at(last.offset)), last);
    }
}

#[derive(Clone, Default)]
pub struct NoopCancellation;

impl DispatchCancellation for NoopCancellation {
    fn cancel(&self) {}
}

impl CancellableProviderPort for FixtureProvider {
    type Cancellation = NoopCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        NoopCancellation
    }

    fn set_tool_directory(
        &mut self,
        _tools: Vec<codepursuit_providers::ProviderToolDefinition>,
    ) -> Result<(), codepursuit_core::RuntimePortError> {
        Ok(())
    }

    fn select_model(
        &mut self,
        _model: codepursuit_core::ProviderModelIdentity,
        _effort: Option<codepursuit_providers::NativeReasoningEffort>,
        _anthropic_thinking: Option<codepursuit_providers::AnthropicThinking>,
        _gemini_thinking: Option<codepursuit_providers::GeminiThinking>,
    ) -> Result<(), codepursuit_core::RuntimePortError> {
        Ok(())
    }

    fn send_with_live(
        &mut self,
        request: codepursuit_core::ProviderRequest,
        emit: &mut dyn FnMut(codepursuit_protocol::ProviderLiveSignal),
    ) -> Result<Vec<codepursuit_core::ProviderEvent>, codepursuit_core::RuntimePortError> {
        let events = codepursuit_core::ProviderPort::send(self, request)?;
        let mut text = String::new();
        for event in &events {
            if let codepursuit_core::ProviderEvent::AssistantTextDelta {
                attempt_id,
                fragment,
                ..
            } = event
            {
                text.push_str(fragment);
                emit(codepursuit_protocol::ProviderLiveSignal::new(
                    attempt_id.clone(),
                    text.clone(),
                    String::new(),
                    Vec::new(),
                ));
            }
        }
        Ok(events)
    }
}

fn attempt(session_id: &SessionId, index: u64) -> ModelAttemptId {
    ModelAttemptId::new(format!("{}:runtime:0:attempt:{index}", session_id.as_str())).unwrap()
}

fn tool_exchange(
    attempt_id: &ModelAttemptId,
    tool_call_id: &ToolCallId,
    operation: &str,
    arguments: &str,
) -> FixtureProviderExchange {
    FixtureProviderExchange {
        expected_request: FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        events: vec![
            FixtureProviderEvent::ToolCallStarted {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                name: operation.to_owned(),
            },
            FixtureProviderEvent::ToolArgumentsDelta {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                fragment: arguments.to_owned(),
            },
            FixtureProviderEvent::ToolCallFinalized {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                arguments: arguments.to_owned(),
            },
            FixtureProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: Vec::new(),
                tool_call_ids: vec![tool_call_id.clone()],
            },
            FixtureProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            FixtureProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: codepursuit_core::ProviderTerminal::completed(),
            },
        ],
    }
}

fn final_exchange(
    request: FixtureProviderRequest,
    attempt_id: &ModelAttemptId,
    text: &str,
) -> FixtureProviderExchange {
    let assistant_item_id =
        AssistantItemId::new(format!("{}:assistant", attempt_id.as_str())).unwrap();
    FixtureProviderExchange {
        expected_request: request,
        events: vec![
            FixtureProviderEvent::AssistantItemStarted {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
            },
            FixtureProviderEvent::AssistantTextDelta {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
                fragment: text.to_owned(),
            },
            FixtureProviderEvent::AssistantItemFinalized {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_item_id.clone(),
            },
            FixtureProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: vec![assistant_item_id],
                tool_call_ids: Vec::new(),
            },
            FixtureProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            FixtureProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: codepursuit_core::ProviderTerminal::completed(),
            },
        ],
    }
}

fn config_for(directory: &TestDirectory) -> ProductConfig {
    let database_path = directory.path().join("runtime.db");
    let workspace_root = directory.path().join("workspace");
    fs::create_dir(&workspace_root).unwrap();
    ProductConfig::from_json(
        &serde_json::json!({
            "schema_version": 2,
            "database_path": database_path.display().to_string(),
            "workspace_root": workspace_root.display().to_string(),
            "session_id": "tui-scenario-session",
            "workspace_id": "tui-scenario-workspace",
            "provider": {
                "kind": "openai",
                "origin": "https://fixture.invalid",
                "base_path": "/v1",
                "destination_fingerprint": "fixture-destination-v1",
                "api_revision": "responses-v1",
                "model": "fixture-model",
                "transport_options_fingerprint": "fixture-transport-v1",
                "credential_env": "CODEPURSUIT_TUI_SCENARIO_CREDENTIAL"
            },
            "builtin_policy": "coding",
            "approval_policy": "interactive",
            "instruction_policy": "disabled",
            "egress": {"expires_at_unix_ms": 4102444800000u64}
        })
        .to_string(),
    )
    .unwrap()
}

fn configuration_change_fixture() -> (TestDirectory, serde_json::Value, ProductConfig, Product) {
    let directory = TestDirectory::new();
    let workspace = directory.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let mut wire: serde_json::Value =
        serde_json::from_str(include_str!("../../examples/config.v2.json")).unwrap();
    wire["database_path"] = directory
        .path()
        .join("runtime.db")
        .display()
        .to_string()
        .into();
    wire["workspace_root"] = workspace.display().to_string().into();
    wire["provider"]["origin"] = "https://fixture.invalid".into();
    wire["provider"]["model"] = "loaded-model".into();
    wire["provider"]["credential_env"] = "HOME".into();
    let config = ProductConfig::from_json(&wire.to_string()).unwrap();
    fs::write(directory.path().join("config.json"), wire.to_string()).unwrap();
    let product = Product::open_or_create(
        ProductConfig::from_json(&wire.to_string()).unwrap(),
        codepursuit_platform::ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    (directory, wire, config, product)
}

fn configuration_change_adapter(
    runtime: &SessionRuntime,
    config: &ProductConfig,
    config_path: PathBuf,
) -> super::TuiAdapter {
    let mut adapter = super::tests::adapter(&[]);
    adapter.local_config_display = crate::LocalConfigDisplay::from_config(
        config_path,
        "scenario fixture",
        config.workspace_root().to_path_buf(),
        config,
    );
    adapter.disclosure = Arc::new(config.invocation_disclosure());
    adapter.view = Arc::new(runtime.product_view());
    adapter.database_identity = Some(super::database_identity(runtime.database_path()).unwrap());
    adapter.initial_state(runtime).unwrap();
    adapter
}

fn preview_configuration(adapter: &mut super::TuiAdapter, runtime: &mut SessionRuntime) {
    adapter.replace_composer_input(Arc::new("/config preview".to_owned()));
    assert!(matches!(
        adapter.submit(runtime).unwrap(),
        super::OwnerAction::Ignore
    ));
    assert!(adapter.configuration_candidate.is_some());
}

#[test]
fn configuration_preview_keep_and_session_switch_leave_loaded_runtime_in_place() {
    let (directory, mut wire, config, mut product) = configuration_change_fixture();
    let runtime = product.parts_mut().0;
    runtime.select_language(ResponseLanguage::Chinese).unwrap();
    let mut adapter =
        configuration_change_adapter(runtime, &config, directory.path().join("config.json"));
    wire["provider"]["model"] = "preview-model".into();
    wire["response_language"] = "en".into();
    fs::write(directory.path().join("config.json"), wire.to_string()).unwrap();

    preview_configuration(&mut adapter, runtime);
    let preview = adapter.service_status.as_ref().unwrap().join("\n");
    assert!(preview.contains("loaded-model"), "{preview}");
    assert!(preview.contains("preview-model"), "{preview}");
    assert!(preview.contains("zh"), "{preview}");
    assert!(matches!(
        adapter
            .key_action(
                KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE),
                runtime
            )
            .unwrap(),
        super::OwnerAction::Ignore
    ));
    assert!(adapter.configuration_candidate.is_none());
    assert_eq!(
        runtime.response_language().unwrap(),
        ResponseLanguage::Chinese
    );
    assert_eq!(
        runtime
            .current_descriptor()
            .provider_target()
            .model()
            .as_str(),
        "loaded-model"
    );

    adapter.replace_composer_input(Arc::new("/config new".to_owned()));
    assert!(matches!(
        adapter.submit(runtime).unwrap(),
        super::OwnerAction::Ignore
    ));
    assert!(
        adapter
            .notice
            .as_deref()
            .unwrap()
            .contains("/config preview")
    );
    preview_configuration(&mut adapter, runtime);
    runtime.new_session().unwrap();
    adapter.session_changed(runtime, None).unwrap();
    assert!(adapter.configuration_candidate.is_none());
    assert_eq!(
        runtime
            .current_descriptor()
            .provider_target()
            .model()
            .as_str(),
        "loaded-model"
    );
}

#[test]
fn configuration_owner_adopts_captured_preview_and_preserves_the_old_draft() {
    let (directory, mut wire, config, mut product) = configuration_change_fixture();
    let runtime = product.parts_mut().0;
    let old_session = runtime.projection().session_id().clone();
    let mut adapter =
        configuration_change_adapter(runtime, &config, directory.path().join("config.json"));
    wire["provider"]["model"] = "preview-model".into();
    fs::write(directory.path().join("config.json"), wire.to_string()).unwrap();
    preview_configuration(&mut adapter, runtime);
    wire["provider"]["model"] = "later-disk-model".into();
    fs::write(directory.path().join("config.json"), wire.to_string()).unwrap();
    adapter.insert("unfinished old draft");
    adapter.input_cursor = 3;

    let (sender, receiver) = mpsc::sync_channel(4);
    adapter.worker_sender = sender.clone();
    key(&sender, KeyCode::Char('n'), KeyModifiers::NONE);
    let mut provider = FixtureProvider::new(Vec::new());
    let result = super::serve_owner(runtime, &mut provider, &mut adapter, &sender, &receiver);
    assert!(result.is_ok(), "{}", result.unwrap_err());
    assert!(adapter.prepared_configuration.is_some());
    assert_eq!(runtime.projection().session_id(), &old_session);
    assert_eq!(
        runtime.input_draft().unwrap().unwrap().input,
        "unfinished old draft"
    );

    let mut cache = super::TuiDraftCache::default();
    let super::TuiOutcome::ConfigurationChanged(prepared) =
        super::finish_tui_owner(&mut adapter, &mut cache, Ok(())).unwrap()
    else {
        panic!("a successfully prepared configuration must be returned after cleanup");
    };
    let super::PreparedConfiguration {
        mut product,
        display,
        disclosure,
    } = *prepared;
    let new_runtime = product.parts_mut().0;
    assert_ne!(new_runtime.projection().session_id(), &old_session);
    assert_eq!(
        new_runtime
            .current_descriptor()
            .provider_target()
            .model()
            .as_str(),
        "preview-model"
    );
    assert_eq!(display.loaded_model, "preview-model");
    let mut next = super::tests::adapter(&[]);
    next.local_config_display = display;
    next.disclosure = Arc::new(disclosure);
    next.view = Arc::new(new_runtime.product_view());
    next.database_identity = Some(super::database_identity(new_runtime.database_path()).unwrap());
    next.session_drafts = std::mem::take(&mut cache.drafts);
    next.restore_cached_draft(new_runtime);
    next.initial_state(new_runtime).unwrap();
    assert!(next.input.is_empty());
    assert!(next.attachments.is_empty());
    assert!(next.follow_ups.is_empty());
    assert_eq!(next.view.session_id, *new_runtime.projection().session_id());
}

#[test]
fn configuration_prepare_failure_keeps_the_tui_and_old_draft_usable() {
    let (directory, mut wire, config, mut product) = configuration_change_fixture();
    let runtime = product.parts_mut().0;
    let old_session = runtime.projection().session_id().clone();
    let mut adapter =
        configuration_change_adapter(runtime, &config, directory.path().join("config.json"));
    wire["workspace_root"] = directory
        .path()
        .join("missing-workspace")
        .display()
        .to_string()
        .into();
    fs::write(directory.path().join("config.json"), wire.to_string()).unwrap();
    preview_configuration(&mut adapter, runtime);
    adapter.insert("unfinished old draft");

    let (sender, receiver) = mpsc::sync_channel(4);
    adapter.worker_sender = sender.clone();
    let mailbox = Arc::clone(&adapter.mailbox);
    let ui_sender = sender.clone();
    let ui = thread::spawn(move || {
        let result = catch_unwind(AssertUnwindSafe(|| {
            key(&ui_sender, KeyCode::Char('n'), KeyModifiers::NONE);
            loop {
                let (snapshot, _) = next_snapshot(&mailbox).unwrap();
                if let Some(notice) = snapshot.notice.as_deref()
                    && notice.contains("Could not prepare configuration:")
                {
                    assert!(notice.contains("/config preview"), "{notice}");
                    assert!(
                        notice.contains("open Workspace root failed with errno 2"),
                        "{notice}"
                    );
                    assert_eq!(snapshot.input.as_str(), "unfinished old draft");
                    break;
                }
            }
            send(&ui_sender, Event::Paste(" still editable".to_owned()));
            key(&ui_sender, KeyCode::Char('q'), KeyModifiers::CONTROL);
        }));
        if result.is_err() {
            abort_owner(&ui_sender);
        }
        result.is_ok()
    });
    let mut provider = FixtureProvider::new(Vec::new());
    let result = super::serve_owner(runtime, &mut provider, &mut adapter, &sender, &receiver);
    assert!(ui.join().unwrap());
    result.unwrap();
    assert!(adapter.configuration_candidate.is_none());
    assert!(adapter.prepared_configuration.is_none());
    assert_eq!(runtime.projection().session_id(), &old_session);
    assert_eq!(
        runtime.input_draft().unwrap().unwrap().input,
        "unfinished old draft still editable"
    );
    assert!(provider.transcript().is_empty());
}

#[test]
fn configuration_owner_cleanup_failure_does_not_publish_the_prepared_product() {
    let (directory, mut wire, config, mut product) = configuration_change_fixture();
    let runtime = product.parts_mut().0;
    runtime.set_goal("finish the current task", None).unwrap();
    let mut adapter =
        configuration_change_adapter(runtime, &config, directory.path().join("config.json"));
    wire["provider"]["model"] = "preview-model".into();
    fs::write(directory.path().join("config.json"), wire.to_string()).unwrap();
    preview_configuration(&mut adapter, runtime);
    let connection = rusqlite::Connection::open(runtime.database_path()).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER fail_tui_config_cleanup BEFORE UPDATE OF status ON session_goals
         WHEN NEW.status = 'paused'
         BEGIN SELECT RAISE(ABORT, 'forced TUI configuration cleanup failure'); END;",
        )
        .unwrap();
    drop(connection);
    let (sender, receiver) = mpsc::sync_channel(4);
    adapter.worker_sender = sender.clone();
    key(&sender, KeyCode::Char('n'), KeyModifiers::NONE);
    let mut provider = FixtureProvider::new(Vec::new());
    let result = super::serve_owner(runtime, &mut provider, &mut adapter, &sender, &receiver);
    assert!(
        adapter.prepared_configuration.is_some(),
        "the real prepare callback must have succeeded"
    );
    let prepared_session = adapter
        .prepared_configuration
        .as_mut()
        .unwrap()
        .product
        .parts_mut()
        .0
        .projection()
        .session_id()
        .clone();
    let error = super::finish_tui_owner(&mut adapter, &mut super::TuiDraftCache::default(), result)
        .err()
        .expect("cleanup failure must prevent publication");
    assert!(
        error
            .to_string()
            .contains("forced TUI configuration cleanup failure"),
        "{error}"
    );
    assert!(
        error.to_string().contains(prepared_session.as_str()),
        "{error}"
    );
    assert!(adapter.prepared_configuration.is_none());
    assert_eq!(
        runtime
            .current_descriptor()
            .provider_target()
            .model()
            .as_str(),
        "loaded-model"
    );
}

#[test]
fn configuration_tui_worker_and_restore_failures_report_the_prepared_session() {
    for failure in ["reader", "renderer", "restore"] {
        let (directory, mut wire, config, mut product) = configuration_change_fixture();
        let runtime = product.parts_mut().0;
        let mut adapter =
            configuration_change_adapter(runtime, &config, directory.path().join("config.json"));
        wire["provider"]["model"] = "preview-model".into();
        fs::write(directory.path().join("config.json"), wire.to_string()).unwrap();
        preview_configuration(&mut adapter, runtime);
        let (sender, receiver) = mpsc::sync_channel(4);
        adapter.worker_sender = sender.clone();
        key(&sender, KeyCode::Char('n'), KeyModifiers::NONE);
        let mut provider = FixtureProvider::new(Vec::new());
        let result = super::serve_owner(runtime, &mut provider, &mut adapter, &sender, &receiver);
        let mut outcome =
            super::finish_tui_owner(&mut adapter, &mut super::TuiDraftCache::default(), result)
                .unwrap();
        let super::TuiOutcome::ConfigurationChanged(prepared) = &mut outcome else {
            panic!("the real prepare callback must return a prepared configuration");
        };
        let session_id = prepared
            .product
            .parts_mut()
            .0
            .projection()
            .session_id()
            .clone();
        let error = match failure {
            "reader" => {
                let (input_sender, input_receiver) = mpsc::sync_channel(1);
                drop(input_receiver);
                let reader = thread::spawn(move || {
                    super::terminal_read_failed(
                        &input_sender,
                        std::io::Error::other("terminal read failed"),
                    )
                })
                .join()
                .unwrap();
                super::finish_tui_workers(Ok(outcome), reader, Ok(()))
            }
            "renderer" => {
                let (render_sender, render_receiver) = mpsc::sync_channel(1);
                drop(render_receiver);
                let renderer = thread::spawn(move || {
                    super::supervise_renderer(&render_sender, || {
                        Err(std::io::Error::other("terminal render failed"))
                    })
                })
                .join()
                .unwrap();
                super::finish_tui_workers(Ok(outcome), Ok(()), renderer)
            }
            "restore" => super::finish_started_tui(
                Ok(outcome),
                Err(std::io::Error::other("terminal restore failed")),
            ),
            _ => unreachable!(),
        }
        .err()
        .expect("failure must prevent adoption");
        let cause = match failure {
            "reader" => "terminal read failed",
            "renderer" => "terminal render failed",
            "restore" => "terminal restore failed",
            _ => unreachable!(),
        };
        assert!(error.to_string().contains(cause), "{failure}: {error}");
        assert!(
            error.to_string().contains(session_id.as_str()),
            "{failure}: {error}"
        );
        assert!(
            error.to_string().contains("was not adopted"),
            "{failure}: {error}"
        );
    }
}

fn send(sender: &SyncSender<OwnerEvent<TuiInput>>, event: Event) {
    sender
        .send(OwnerEvent::Input(TuiInput::Terminal(event)))
        .unwrap();
}

fn key(sender: &SyncSender<OwnerEvent<TuiInput>>, code: KeyCode, modifiers: KeyModifiers) {
    send(sender, Event::Key(KeyEvent::new(code, modifiers)));
}

fn abort_owner(sender: &SyncSender<OwnerEvent<TuiInput>>) {
    let _ = sender.send(OwnerEvent::InputError(std::io::Error::other(
        "TUI scenario consumer failed",
    )));
}

fn next_snapshot(mailbox: &RenderMailbox) -> Option<(render::RenderSnapshot, bool)> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut slot = mailbox.slot.lock().unwrap();
    loop {
        if let Some(snapshot) = slot.latest.take() {
            let reset = std::mem::take(&mut slot.reset);
            return Some((snapshot, reset));
        }
        if slot.closed {
            return None;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for TUI snapshot");
        let (next, wait) = mailbox.ready.wait_timeout(slot, remaining).unwrap();
        slot = next;
        assert!(
            !(wait.timed_out() && slot.latest.is_none() && !slot.closed),
            "timed out waiting for TUI snapshot"
        );
    }
}

fn next_render(
    mailbox: &RenderMailbox,
    terminal: &mut Terminal<TestBackend>,
    renderer: &mut render::Renderer,
) -> (render::RenderSnapshot, String) {
    let (snapshot, _reset) =
        next_snapshot(mailbox).expect("TUI owner closed before scenario ended");
    terminal
        .draw(|frame| renderer.render(frame, &snapshot))
        .unwrap();
    let text = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    (snapshot, text)
}

fn wait_for_session_picker(
    mailbox: &RenderMailbox,
    sender: &SyncSender<OwnerEvent<TuiInput>>,
    terminal: &mut Terminal<TestBackend>,
    renderer: &mut render::Renderer,
    session_id: &SessionId,
    query: &str,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        sender
            .send(OwnerEvent::Input(TuiInput::ActivityTick))
            .unwrap();
        // The scenario harness has no terminal reader to send periodic ticks.
        // A resize to the existing owner area provides a render for each tick.
        send(sender, Event::Resize(120, 40));
        let (snapshot, text) = next_render(mailbox, terminal, renderer);
        if snapshot.view.session_id == *session_id
            && snapshot
                .sessions
                .as_ref()
                .is_some_and(|picker| picker.query() == query)
        {
            assert!(!text.contains("Could not read Sessions"), "{text}");
            if text.contains(" on page") {
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for Session catalog: {query}"
        );
    }
}

fn wait_for_adapter_session_picker(
    adapter: &mut super::TuiAdapter,
    runtime: &mut SessionRuntime,
    query: &str,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    loop {
        adapter.action(TuiInput::ActivityTick, runtime).unwrap();
        let picker = adapter
            .sessions
            .as_ref()
            .expect("Session picker must be open");
        assert_eq!(picker.query(), query);
        terminal.draw(|frame| picker.render(frame)).unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(!text.contains("Could not read Sessions"), "{text}");
        if text.contains(" on page") {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for Session catalog: {query}"
        );
        thread::yield_now();
    }
}

fn committed(snapshot: &render::RenderSnapshot) -> bool {
    snapshot
        .view
        .runtime
        .turn
        .as_ref()
        .is_some_and(|turn| turn.state == crate::SnapshotTurnState::Committed)
}

fn has_assistant(snapshot: &render::RenderSnapshot, expected: &str) -> bool {
    snapshot.view.items.iter().any(|item| {
        matches!(
            &item.content,
            ProductViewContent::Assistant { text, .. } if text == expected
        )
    })
}

fn pending_tool(snapshot: &render::RenderSnapshot) -> &ToolView {
    let approval = snapshot
        .view
        .runtime
        .turn
        .as_ref()
        .and_then(|turn| turn.pending_approvals.first())
        .expect("expected a pending TUI approval");
    snapshot
        .view
        .items
        .iter()
        .find_map(|item| match &item.content {
            ProductViewContent::Tool(tool) if tool.tool_call_id == approval.tool_call_id => {
                Some(tool.as_ref())
            }
            _ => None,
        })
        .expect("approval did not identify a TUI Tool")
}

fn consume_first_run(mailbox: &RenderMailbox, sender: &SyncSender<OwnerEvent<TuiInput>>) {
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    let mut renderer = render::Renderer::default();

    let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
    assert!(snapshot.view.runtime.turn.is_none());
    send(sender, Event::Paste("create created.txt".to_owned()));
    loop {
        let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
        if snapshot.view.runtime.turn.is_none() && snapshot.input.as_str() == "create created.txt" {
            break;
        }
    }
    key(sender, KeyCode::Enter, KeyModifiers::NONE);

    let (snapshot, text) = loop {
        let next = next_render(mailbox, &mut terminal, &mut renderer);
        if !snapshot_pending(&next.0) {
            continue;
        }
        if next.0.approval_waiting {
            assert!(next.1.contains("F2 review approval"), "{}", next.1);
            key(sender, KeyCode::F(2), KeyModifiers::NONE);
            continue;
        }
        break next;
    };
    let tool = pending_tool(&snapshot);
    assert_eq!(
        tool.operation,
        codepursuit_core::MANAGED_MUTATION_OPERATION_NAME_V1
    );
    assert!(
        tool.arguments
            .starts_with("skein-managed-mutation-intent-v1")
    );
    assert!(text.contains("Approval required"));
    assert!(text.contains("Write these contents"));
    assert!(text.contains("managed write"));
    assert!(!text.contains("skein-managed-mutation-intent-v1"));
    let pending_call = tool.tool_call_id.clone();
    key(sender, KeyCode::Char('f'), KeyModifiers::CONTROL);
    loop {
        let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
        if snapshot.search.is_some() {
            break;
        }
    }
    send(sender, Event::Paste("created.txt".to_owned()));
    key(sender, KeyCode::Down, KeyModifiers::NONE);
    loop {
        let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
        if snapshot
            .search
            .as_ref()
            .is_some_and(|search| search.selection == 1)
        {
            assert_eq!(pending_tool(&snapshot).tool_call_id, pending_call);
            break;
        }
    }
    key(sender, KeyCode::Esc, KeyModifiers::NONE);
    loop {
        let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
        if snapshot.search.is_none() {
            assert_eq!(pending_tool(&snapshot).tool_call_id, pending_call);
            break;
        }
    }
    key(sender, KeyCode::Enter, KeyModifiers::NONE);

    let write_turn_id = loop {
        let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
        if committed(&snapshot) {
            assert!(has_assistant(&snapshot, "write complete"));
            break snapshot.view.runtime.turn.as_ref().unwrap().turn_id.clone();
        }
    };
    send(sender, Event::Paste("read created.txt".to_owned()));
    loop {
        let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
        if committed(&snapshot) && snapshot.input.as_str() == "read created.txt" {
            break;
        }
    }
    key(sender, KeyCode::Enter, KeyModifiers::NONE);

    loop {
        let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
        assert!(
            !snapshot_pending(&snapshot),
            "an interactive workspace read must not prompt"
        );
        if committed(&snapshot)
            && snapshot
                .view
                .runtime
                .turn
                .as_ref()
                .is_some_and(|turn| turn.turn_id != write_turn_id)
        {
            assert!(has_assistant(&snapshot, "read complete"));
            key(sender, KeyCode::Char('q'), KeyModifiers::CONTROL);
            break;
        }
    }
}

fn snapshot_pending(snapshot: &render::RenderSnapshot) -> bool {
    snapshot
        .view
        .runtime
        .turn
        .as_ref()
        .is_some_and(|turn| !turn.pending_approvals.is_empty())
}

fn consume_reopened(mailbox: &RenderMailbox, sender: &SyncSender<OwnerEvent<TuiInput>>) {
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    let mut renderer = render::Renderer::default();
    let (snapshot, text) = next_render(mailbox, &mut terminal, &mut renderer);
    assert!(committed(&snapshot));
    assert!(text.contains("write complete"));
    assert!(text.contains("read complete"));
    key(sender, KeyCode::Char('f'), KeyModifiers::CONTROL);
    send(sender, Event::Paste("read complete".to_owned()));
    loop {
        let (snapshot, text) = next_render(mailbox, &mut terminal, &mut renderer);
        if snapshot
            .search
            .as_ref()
            .is_some_and(|search| search.query == "read complete")
        {
            assert!(text.contains("Conversation search"));
            assert!(text.contains("read complete"));
            assert!(committed(&snapshot));
            break;
        }
    }
    key(sender, KeyCode::Esc, KeyModifiers::NONE);
    key(sender, KeyCode::Char('o'), KeyModifiers::CONTROL);

    let (snapshot, text) = loop {
        let next = next_render(mailbox, &mut terminal, &mut renderer);
        if next.0.inspector.is_some() {
            break next;
        }
    };
    assert!(text.contains("Request"));
    let InspectorTarget::Tool(index) = snapshot.inspector.unwrap() else {
        panic!("latest tool inspector target missing");
    };
    assert_eq!(
        tool_at(&snapshot, index).operation,
        WORKSPACE_READ_OPERATION
    );
    key(sender, KeyCode::Left, KeyModifiers::NONE);

    let (_snapshot, text) = loop {
        let next = next_render(mailbox, &mut terminal, &mut renderer);
        if let Some(InspectorTarget::Tool(index)) = next.0.inspector
            && tool_at(&next.0, index).operation
                == codepursuit_core::MANAGED_MUTATION_OPERATION_NAME_V1
        {
            break next;
        }
    };
    assert!(text.contains("skein-managed-mutation-intent-v1"));
    key(sender, KeyCode::Char('q'), KeyModifiers::CONTROL);
}

fn consume_failed_provider_follow_up(
    mailbox: &RenderMailbox,
    sender: &SyncSender<OwnerEvent<TuiInput>>,
    release: &mpsc::Sender<()>,
) {
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    let mut renderer = render::Renderer::default();

    let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
    assert!(snapshot.view.runtime.turn.is_none());
    send(sender, Event::Paste("create created.txt".to_owned()));
    loop {
        let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
        if snapshot.view.runtime.turn.is_none() && snapshot.input.as_str() == "create created.txt" {
            break;
        }
    }
    key(sender, KeyCode::Enter, KeyModifiers::NONE);

    loop {
        let (snapshot, text) = next_render(mailbox, &mut terminal, &mut renderer);
        if snapshot_pending(&snapshot) {
            if snapshot.approval_waiting {
                assert!(text.contains("F2 review approval"), "{text}");
                key(sender, KeyCode::F(2), KeyModifiers::NONE);
                continue;
            }
            assert!(text.contains("Approval required"), "{text}");
            assert!(text.contains("Write these contents"), "{text}");
            key(sender, KeyCode::Enter, KeyModifiers::NONE);
            break;
        }
    }

    send(sender, Event::Paste("/resume --all".to_owned()));
    key(sender, KeyCode::Enter, KeyModifiers::NONE);
    loop {
        let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
        if snapshot
            .problem
            .as_ref()
            .is_some_and(|problem| problem.code == "interface.command_in_progress")
        {
            assert!(snapshot.queued_inputs.is_empty());
            assert_eq!(
                snapshot.view.runtime.turn.as_ref().unwrap().state,
                crate::SnapshotTurnState::Active
            );
            break;
        }
    }

    send(sender, Event::Paste("/attach queued.txt".to_owned()));
    key(sender, KeyCode::Enter, KeyModifiers::NONE);
    loop {
        let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
        if snapshot
            .attachments
            .iter()
            .any(|attachment| attachment.as_str() == "queued.txt")
        {
            break;
        }
    }
    send(sender, Event::Paste("discarded follow-up".to_owned()));
    key(sender, KeyCode::Enter, KeyModifiers::NONE);
    loop {
        let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
        if snapshot.queued_inputs.len() == 1 {
            assert_eq!(snapshot.queued_inputs[0].input, "discarded follow-up");
            assert_eq!(
                snapshot.queued_inputs[0].attachments[0].as_str(),
                "queued.txt"
            );
            break;
        }
    }

    send(sender, Event::Paste("/queue".to_owned()));
    key(sender, KeyCode::Enter, KeyModifiers::NONE);
    loop {
        let (snapshot, text) = next_render(mailbox, &mut terminal, &mut renderer);
        if snapshot.notice.as_deref().is_some_and(|notice| {
            notice.contains("Follow-ups: 1") && notice.contains("discarded follow-up")
        }) {
            assert_eq!(snapshot.queued_inputs.len(), 1);
            assert!(text.contains("Queued inputs: 1"), "{text}");
            assert!(text.contains("discarded follow-up"), "{text}");
            assert_eq!(
                snapshot.service_status_title.as_deref(),
                Some("Queued inputs")
            );
            key(sender, KeyCode::Esc, KeyModifiers::NONE);
            break;
        }
    }
    send(sender, Event::Paste("/queue send".to_owned()));
    key(sender, KeyCode::Enter, KeyModifiers::NONE);
    loop {
        let (snapshot, text) = next_render(mailbox, &mut terminal, &mut renderer);
        if snapshot
            .notice
            .as_deref()
            .is_some_and(|notice| notice.contains("Finish or interrupt the current Turn"))
        {
            assert_eq!(snapshot.queued_inputs.len(), 1);
            assert!(
                text.contains("Finish or interrupt the current Turn"),
                "{text}"
            );
            break;
        }
    }

    // `/queue clear` only discards pending follow-ups. A draft attachment in
    // the composer remains available for the next message.
    send(sender, Event::Paste("/attach queued.txt".to_owned()));
    key(sender, KeyCode::Enter, KeyModifiers::NONE);
    loop {
        let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
        if snapshot
            .attachments
            .iter()
            .any(|attachment| attachment.as_str() == "queued.txt")
        {
            break;
        }
    }
    send(sender, Event::Paste("/queue clear".to_owned()));
    key(sender, KeyCode::Enter, KeyModifiers::NONE);
    loop {
        let (snapshot, text) = next_render(mailbox, &mut terminal, &mut renderer);
        if snapshot.queued_inputs.is_empty()
            && snapshot
                .attachments
                .iter()
                .any(|attachment| attachment.as_str() == "queued.txt")
        {
            assert!(!snapshot.queue_paused);
            assert!(text.contains("Discarded 1 queued follow-ups"), "{text}");
            break;
        }
    }
    send(sender, Event::Paste("queued follow-up".to_owned()));
    key(sender, KeyCode::Enter, KeyModifiers::NONE);
    loop {
        let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
        if snapshot.queued_inputs.len() == 1 {
            assert_eq!(snapshot.queued_inputs[0].input, "queued follow-up");
            assert_eq!(
                snapshot.queued_inputs[0].attachments[0].as_str(),
                "queued.txt"
            );
            break;
        }
    }
    release
        .send(())
        .expect("the gated Provider request is waiting for release");

    let failed_snapshot = loop {
        let (snapshot, text) = next_render(mailbox, &mut terminal, &mut renderer);
        let failed = snapshot
            .view
            .runtime
            .turn
            .as_ref()
            .is_some_and(|turn| turn.state == crate::SnapshotTurnState::Failed);
        if failed {
            let write = tool_with_operation(
                &snapshot,
                codepursuit_core::MANAGED_MUTATION_OPERATION_NAME_V1,
            );
            assert_eq!(write.state, ToolViewState::Succeeded);
            assert!(write.outcome.is_some());
            assert!(text.contains("Request failed"), "{text}");
            assert!(
                text.contains("Provider response exceeds its byte bound"),
                "{text}"
            );
            let guidance = text
                .split(['│', ' '])
                .filter(|word| !word.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            assert!(guidance.contains("Send a follow-up"), "{text}");
            assert!(
                guidance.contains("Last confirmed edit was tui-scenario-workspace:created.txt")
                    && guidance.contains("Check the file or /changes"),
                "{text}"
            );
            assert!(
                text.contains("unfinished output observation saved"),
                "{text}"
            );
            assert!(text.contains("partial reply before disconnect"), "{text}");
            assert!(!text.contains("CodePursuit · responding"), "{text}");
            assert!(!has_assistant(&snapshot, "partial reply before disconnect"));
            break snapshot;
        }
    };

    send(sender, Event::Paste("/queue".to_owned()));
    key(sender, KeyCode::Enter, KeyModifiers::NONE);
    loop {
        let (snapshot, text) = next_render(mailbox, &mut terminal, &mut renderer);
        if snapshot.notice.as_deref().is_some_and(|notice| {
            notice.contains("Follow-ups: 1 (paused)") && notice.contains("queued follow-up")
        }) {
            assert_eq!(snapshot.queued_inputs.len(), 1);
            assert!(text.contains("Queued inputs: 1 (paused)"), "{text}");
            assert!(text.contains("queued follow-up"), "{text}");
            assert_eq!(
                snapshot.service_status_title.as_deref(),
                Some("Queued inputs")
            );
            key(sender, KeyCode::Esc, KeyModifiers::NONE);
            break;
        }
    }

    send(sender, Event::Paste("check created.txt".to_owned()));
    loop {
        let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
        if snapshot.input.as_str() == "check created.txt"
            && snapshot
                .view
                .runtime
                .turn
                .as_ref()
                .is_some_and(|turn| turn.state == crate::SnapshotTurnState::Failed)
        {
            break;
        }
    }
    key(sender, KeyCode::Enter, KeyModifiers::NONE);

    loop {
        let (snapshot, text) = next_render(mailbox, &mut terminal, &mut renderer);
        if committed(&snapshot) && has_assistant(&snapshot, "follow-up complete") {
            assert!(snapshot.queue_paused, "the failed queue must stay paused");
            assert_eq!(snapshot.queued_inputs.len(), 1);
            assert!(!has_assistant(&snapshot, "queued follow-up complete"));
            assert!(snapshot.live.is_none());
            let write = tool_with_operation(
                &snapshot,
                codepursuit_core::MANAGED_MUTATION_OPERATION_NAME_V1,
            );
            assert_eq!(write.state, ToolViewState::Succeeded);
            assert!(write.outcome.is_some());
            let read = tool_with_operation(&snapshot, WORKSPACE_READ_OPERATION);
            assert_eq!(read.state, ToolViewState::Succeeded);
            assert!(text.contains("follow-up complete"), "{text}");
            assert_eq!(
                failed_snapshot
                    .view
                    .runtime
                    .turn
                    .as_ref()
                    .map(|turn| turn.state),
                Some(crate::SnapshotTurnState::Failed)
            );
            send(sender, Event::Paste("/queue send".to_owned()));
            key(sender, KeyCode::Enter, KeyModifiers::NONE);
            loop {
                let (snapshot, text) = next_render(mailbox, &mut terminal, &mut renderer);
                if committed(&snapshot) && has_assistant(&snapshot, "queued follow-up complete") {
                    assert!(text.contains("queued follow-up complete"), "{text}");
                    break;
                }
            }
            key(sender, KeyCode::Char('q'), KeyModifiers::CONTROL);
            break;
        }
    }
}

fn tool_at(snapshot: &render::RenderSnapshot, index: usize) -> &ToolView {
    let ProductViewContent::Tool(tool) = &snapshot.view.items[index].content else {
        panic!("inspector did not target a Tool");
    };
    tool
}

fn tool_with_operation<'a>(snapshot: &'a render::RenderSnapshot, operation: &str) -> &'a ToolView {
    snapshot
        .view
        .items
        .iter()
        .find_map(|item| match &item.content {
            ProductViewContent::Tool(tool) if tool.operation == operation => Some(tool.as_ref()),
            _ => None,
        })
        .expect("expected a Tool with the requested operation")
}

struct GatedFixtureProvider {
    inner: FixtureProvider,
    blocked_attempt: ModelAttemptId,
    release: Option<mpsc::Receiver<()>>,
}

impl codepursuit_core::ProviderPort for GatedFixtureProvider {
    fn send(
        &mut self,
        request: codepursuit_core::ProviderRequest,
    ) -> Result<Vec<codepursuit_core::ProviderEvent>, codepursuit_core::RuntimePortError> {
        codepursuit_core::ProviderPort::send(&mut self.inner, request)
    }

    fn cancel(
        &mut self,
        attempt_id: &ModelAttemptId,
    ) -> Result<codepursuit_core::ProviderCancellationOutcome, codepursuit_core::RuntimePortError>
    {
        codepursuit_core::ProviderPort::cancel(&mut self.inner, attempt_id)
    }
}

impl CancellableProviderPort for GatedFixtureProvider {
    type Cancellation = NoopCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        NoopCancellation
    }

    fn send_with_live(
        &mut self,
        request: codepursuit_core::ProviderRequest,
        emit: &mut dyn FnMut(codepursuit_protocol::ProviderLiveSignal),
    ) -> Result<Vec<codepursuit_core::ProviderEvent>, codepursuit_core::RuntimePortError> {
        let attempt_id = request.attempt_id();
        if attempt_id == &self.blocked_attempt
            && let Some(release) = self.release.take()
        {
            release
                .recv()
                .expect("the scenario releases its blocked Provider request");
        }
        self.inner.send_with_live(request, emit)
    }
}

struct PanickingTuiProvider {
    dispatched: Arc<AtomicBool>,
}

impl codepursuit_core::ProviderPort for PanickingTuiProvider {
    fn send(
        &mut self,
        _request: codepursuit_core::ProviderRequest,
    ) -> Result<Vec<codepursuit_core::ProviderEvent>, codepursuit_core::RuntimePortError> {
        self.dispatched.store(true, Ordering::Release);
        panic!("injected Provider worker panic for TUI cleanup regression");
    }

    fn cancel(
        &mut self,
        _attempt_id: &ModelAttemptId,
    ) -> Result<codepursuit_core::ProviderCancellationOutcome, codepursuit_core::RuntimePortError>
    {
        Ok(codepursuit_core::ProviderCancellationOutcome::LocalTransportAborted)
    }
}

impl CancellableProviderPort for PanickingTuiProvider {
    type Cancellation = NoopCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        NoopCancellation
    }
}

const OWNER_PANIC_PTY_CHILD: &str = "CODEPURSUIT_TUI_OWNER_PANIC_PTY_CHILD";

#[test]
fn owner_worker_panic_exits_through_real_tui_and_restores_terminal() {
    if std::env::var_os(OWNER_PANIC_PTY_CHILD).is_some() {
        run_owner_panic_in_real_tui();
        return;
    }

    const PTY_RUNNER: &str = r#"
import fcntl, os, pty, select, struct, subprocess, sys, termios, time

binary, test_name = sys.argv[1:]
master, slave = pty.openpty()
original = termios.tcgetattr(slave)
fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", 100, 30, 0, 0))

def attach_terminal():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)

environment = os.environ.copy()
environment["CODEPURSUIT_TUI_OWNER_PANIC_PTY_CHILD"] = "1"
process = subprocess.Popen(
    [binary, "--exact", test_name, "--nocapture"],
    stdin=slave,
    stdout=slave,
    stderr=slave,
    env=environment,
    close_fds=True,
    preexec_fn=attach_terminal,
)
os.close(slave)
output = bytearray()

def collect_until(predicate, timeout):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if select.select([master], [], [], 0.1)[0]:
            try:
                output.extend(os.read(master, 65536))
            except OSError:
                pass
        if predicate():
            return True
        if process.poll() is not None:
            break
    return predicate()

# Ratatui can skip default-colored spaces with cursor movement. The prompt
# marker and first word identify the composer without assuming byte adjacency.
if not collect_until(lambda: "›".encode() in output and b"Ask" in output, 5):
    process.kill()
    process.wait()
    raise AssertionError("real TUI did not reach its composer: " + repr(bytes(output[-4000:])))

os.write(master, b"trigger the Provider worker panic\r")
exited = collect_until(lambda: process.poll() is not None, 8)
if not exited:
    process.kill()
    process.wait()
    raise AssertionError("TUI did not exit promptly after the owner panic: " + repr(bytes(output[-5000:])))

while select.select([master], [], [], 0.1)[0]:
    try:
        output.extend(os.read(master, 65536))
    except OSError:
        break

if process.returncode != 0:
    raise AssertionError("panic child test failed: " + repr(bytes(output[-5000:])))
if termios.tcgetattr(master) != original:
    raise AssertionError("TUI did not restore PTY termios after owner panic")
if b"injected Provider worker panic for TUI cleanup regression" not in output:
    raise AssertionError("fake Provider did not panic through the worker: " + repr(bytes(output[-5000:])))
if b"TUI owner panicked" not in output:
    raise AssertionError("TUI did not return its explicit owner failure: " + repr(bytes(output[-5000:])))
"#;

    let child_directory = TestDirectory::new();
    let output = Command::new("python3")
        .arg("-c")
        .arg(PTY_RUNNER)
        .arg(std::env::current_exe().unwrap())
        .arg("tui::scenario_tests::owner_worker_panic_exits_through_real_tui_and_restores_terminal")
        .env("TMPDIR", child_directory.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "real TUI panic PTY regression failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn run_owner_panic_in_real_tui() {
    let directory = TestDirectory::new();
    let config = config_for(&directory);
    let descriptor = SessionDescriptor::new(config.provider_target().clone(), "{}").unwrap();
    let mut runtime = SessionRuntime::create(
        config.database_path(),
        config.workspace_root(),
        config.session_id().clone(),
        config.workspace_id().clone(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::Interactive,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let provider_dispatched = Arc::new(AtomicBool::new(false));
    let mut provider = PanickingTuiProvider {
        dispatched: Arc::clone(&provider_dispatched),
    };
    let result = serve_tui(
        &mut runtime,
        &mut provider,
        true,
        false,
        &config.invocation_disclosure(),
        &crate::LocalConfigDisplay::from_config(
            PathBuf::from("/tmp/codepursuit-config.json"),
            "scenario fixture",
            config.workspace_root().to_path_buf(),
            &config,
        ),
        &mut super::TuiDraftCache::default(),
        |_, _| Ok(None),
        None,
    );
    let error = result
        .err()
        .expect("owner panic must remain a failed TUI invocation");
    eprintln!("observed TUI failure after Provider worker panic: {error}");
    assert!(provider_dispatched.load(Ordering::Acquire));
    assert!(error.to_string().contains("TUI owner panicked"));
    let turn = runtime
        .projection()
        .current_turn()
        .expect("the submitted task must remain in the Session projection");
    assert!(
        turn.terminal().is_none(),
        "owner panic must not manufacture a completed or failed Turn"
    );
}

fn run_tui_session<P, C>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    disclosure: &crate::InvocationDisclosure,
    consumer: C,
) -> RunExit
where
    P: CancellableProviderPort,
    C: FnOnce(&RenderMailbox, &SyncSender<OwnerEvent<TuiInput>>) + Send + 'static,
{
    run_tui_session_with_cache(
        runtime,
        provider,
        disclosure,
        &mut super::TuiDraftCache::default(),
        None,
        consumer,
    )
}

fn run_tui_session_with_cache<P, C>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    disclosure: &crate::InvocationDisclosure,
    drafts: &mut super::TuiDraftCache,
    initial_notice: Option<String>,
    consumer: C,
) -> RunExit
where
    P: CancellableProviderPort,
    C: FnOnce(&RenderMailbox, &SyncSender<OwnerEvent<TuiInput>>) + Send + 'static,
{
    let mailbox = Arc::new(RenderMailbox::default());
    let (sender, receiver) = mpsc::sync_channel(1);
    let ui_mailbox = Arc::clone(&mailbox);
    let ui_sender = sender.clone();
    let ui = thread::spawn(move || {
        let result = catch_unwind(AssertUnwindSafe(|| consumer(&ui_mailbox, &ui_sender)));
        if result.is_err() {
            abort_owner(&ui_sender);
            false
        } else {
            true
        }
    });
    let fixture_config =
        crate::ProductConfig::from_json(include_str!("../../examples/config.v2.json")).unwrap();
    let mut local_config_display = crate::LocalConfigDisplay::from_config(
        std::path::PathBuf::from("/tmp/codepursuit-config.json"),
        "explicit --config",
        std::path::PathBuf::from("/tmp"),
        &fixture_config,
    );
    local_config_display.loaded_model = disclosure.provider.model.clone();
    let owner_result = serve_terminal_events(
        runtime,
        provider,
        Arc::clone(&mailbox),
        Rect::new(0, 0, 120, 40),
        true,
        false,
        disclosure,
        &local_config_display,
        &sender,
        &receiver,
        Arc::new(super::FairMutex::new(())),
        Arc::new(Mutex::new(())),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        drafts,
        None,
        initial_notice,
    );
    drop(receiver);
    mailbox.close();
    assert!(ui.join().unwrap(), "TUI scenario consumer failed");
    match owner_result.unwrap() {
        super::TuiOutcome::Exit(exit) => exit,
        super::TuiOutcome::SwitchProject(_) => panic!("this scenario does not select a project"),
        super::TuiOutcome::ConfigurationChanged(_) => {
            panic!("this scenario does not change configuration")
        }
    }
}

#[test]
fn tui_reads_retained_output_with_page_keys_and_keeps_page_body_visible() {
    let directory = TestDirectory::new();
    let config = config_for(&directory);
    let descriptor = SessionDescriptor::new(config.provider_target().clone(), "{}").unwrap();
    let mut runtime = SessionRuntime::create(
        config.database_path(),
        config.workspace_root(),
        config.session_id().clone(),
        config.workspace_id().clone(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::Full,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let first_attempt = attempt(config.session_id(), 1);
    let second_attempt = attempt(config.session_id(), 2);
    let tool_call_id = ToolCallId::new("tui-retained-output-call").unwrap();
    let arguments = r#"{"schema_version":1,"argv":["/bin/sh","-c","i=0; while [ \"$i\" -lt 1200 ]; do printf 'stdout-line-%04d\\n' \"$i\"; if [ \"$i\" = 240 ]; then printf 'stderr-line-024路径/🧪.rs:7\\n' >&2; else printf 'stderr-line-%04d\\n' \"$i\" >&2; fi; i=$((i+1)); done"],"cwd":null,"timeout_ms":2000,"filesystem_scope":"host","network_scope":"denied"}"#;
    let mut provider = FixtureProvider::new(vec![
        tool_exchange(
            &first_attempt,
            &tool_call_id,
            PROCESS_RUN_OPERATION,
            arguments,
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: second_attempt.clone(),
            },
            &second_attempt,
            "retained output complete",
        ),
    ]);
    assert_eq!(
        run_tui_session(
            &mut runtime,
            &mut provider,
            &config.invocation_disclosure(),
            |mailbox, sender| {
                let mut terminal = Terminal::new(TestBackend::new(45, 14)).unwrap();
                let mut renderer = render::Renderer::default();
                let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                assert!(snapshot.view.runtime.turn.is_none());
                send(sender, Event::Resize(45, 14));
                send(sender, Event::Paste("run retained output".to_owned()));
                loop {
                    let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                    if snapshot.input.as_str() == "run retained output" {
                        break;
                    }
                }
                key(sender, KeyCode::Enter, KeyModifiers::NONE);
                loop {
                    let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                    if committed(&snapshot) {
                        assert!(has_assistant(&snapshot, "retained output complete"));
                        break;
                    }
                }

                key(sender, KeyCode::Char('o'), KeyModifiers::CONTROL);
                let (_snapshot, text) = loop {
                    let next = next_render(mailbox, &mut terminal, &mut renderer);
                    if next.0.inspector.is_some() {
                        break next;
                    }
                };
                assert!(!text.contains("Retained output page"), "{text}");

                key(sender, KeyCode::Char('o'), KeyModifiers::NONE);
                let (snapshot, text) = loop {
                    let next = next_render(mailbox, &mut terminal, &mut renderer);
                    if next.0.tool_output_page.is_some() {
                        break next;
                    }
                };
                assert!(text.contains("Retained output page"), "{text}");
                assert!(text.contains("stdout-line-0000"), "{text}");
                assert!(text.contains("n: next"), "{text}");
                assert!(!text.contains("Principal"), "{text}");
                assert!(!text.contains("Intent"), "{text}");
                assert!(!text.contains("Outcome"), "{text}");
                assert_eq!(
                    snapshot.tool_output_page.as_ref().unwrap().stream,
                    ToolOutputStream::Stdout
                );
                assert_eq!(snapshot.tool_output_page.as_ref().unwrap().page.offset, 0);
                assert_eq!(snapshot.inspector_scroll, 0);
                let first_page_text = text;

                key(sender, KeyCode::PageDown, KeyModifiers::NONE);
                let (snapshot, text) = next_render(mailbox, &mut terminal, &mut renderer);
                assert_eq!(snapshot.tool_output_page.as_ref().unwrap().page.offset, 0);
                assert!(snapshot.inspector_scroll > 0);
                assert!(text.contains("stdout-line-0006"), "{text}");
                assert!(!first_page_text.contains("stdout-line-0006"));

                key(sender, KeyCode::Down, KeyModifiers::NONE);
                let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                assert!(snapshot.inspector_scroll > 1);

                key(sender, KeyCode::Char('n'), KeyModifiers::NONE);
                let (snapshot, text) = loop {
                    let next = next_render(mailbox, &mut terminal, &mut renderer);
                    if next
                        .0
                        .tool_output_page
                        .as_ref()
                        .is_some_and(|page| page.page.offset == 4096)
                    {
                        break next;
                    }
                };
                assert_eq!(snapshot.inspector_scroll, 0);
                assert!(text.contains("bytes 4096.."), "{text}");
                assert!(text.contains("Page bytes"), "{text}");
                assert!(text.contains("stdout-line-0241"), "{text}");

                key(sender, KeyCode::Char('p'), KeyModifiers::NONE);
                let (snapshot, text) = loop {
                    let next = next_render(mailbox, &mut terminal, &mut renderer);
                    if next
                        .0
                        .tool_output_page
                        .as_ref()
                        .is_some_and(|page| page.page.offset == 0)
                    {
                        break next;
                    }
                };
                assert_eq!(snapshot.inspector_scroll, 0);
                assert!(text.contains("stdout-line-0000"), "{text}");

                key(sender, KeyCode::Char('s'), KeyModifiers::NONE);
                let (snapshot, text) = loop {
                    let next = next_render(mailbox, &mut terminal, &mut renderer);
                    if next
                        .0
                        .tool_output_page
                        .as_ref()
                        .is_some_and(|page| page.stream == ToolOutputStream::Stderr)
                    {
                        break next;
                    }
                };
                assert_eq!(snapshot.tool_output_page.as_ref().unwrap().page.offset, 0);
                assert!(text.contains("stderr-line-0000"), "{text}");
                let first = &snapshot.tool_output_page.as_ref().unwrap().page;
                assert_eq!(first.next_offset, Some(4095));
                assert!(str::from_utf8(&first.bytes).is_ok());

                key(sender, KeyCode::Char('n'), KeyModifiers::NONE);
                let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                let next = &snapshot.tool_output_page.as_ref().unwrap().page;
                assert_eq!(next.offset, 4095);
                assert!(next.bytes.starts_with("路径/🧪.rs:7".as_bytes()));
                // TestBackend's display skips cells covered by wide symbols.
                let text = terminal.backend().to_string();
                assert!(text.contains("路径/🧪.rs:7"), "{text}");
                assert!(!text.contains('�'), "{text}");
                key(sender, KeyCode::Char('p'), KeyModifiers::NONE);
                let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                assert_eq!(&snapshot.tool_output_page.as_ref().unwrap().page, first);

                key(sender, KeyCode::Char('o'), KeyModifiers::NONE);
                let (snapshot, text) = loop {
                    let next = next_render(mailbox, &mut terminal, &mut renderer);
                    if next.0.tool_output_page.is_none() {
                        break next;
                    }
                };
                assert!(snapshot.inspector.is_some());
                assert!(text.contains("Operation"), "{text}");
                assert!(!text.contains("Page bytes"), "{text}");
                key(sender, KeyCode::Char('q'), KeyModifiers::CONTROL);
            },
        ),
        RunExit::Success
    );
    assert_eq!(provider.transcript().len(), 2);
}

#[test]
fn tui_reopens_a_saved_provider_only_recovery_without_locking_input() {
    use codepursuit_core::{ReducerAction, ReducerCommand, RuntimeJournal, reduce};
    use codepursuit_protocol::{CommandId, TurnId};

    let directory = TestDirectory::new();
    let config = config_for(&directory);
    let descriptor = SessionDescriptor::new(config.provider_target().clone(), "{}").unwrap();
    let mut runtime = SessionRuntime::create(
        config.database_path(),
        config.workspace_root(),
        config.session_id().clone(),
        config.workspace_id().clone(),
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    runtime
        .start_turn_step(
            CommandId::new("start").unwrap(),
            TurnId::new("stopped").unwrap(),
            "original task".to_owned(),
            Vec::new(),
        )
        .unwrap();
    drop(runtime);

    // Reproduce the actual old journal tail: Started followed by bare RecoveryRequired.
    let mut journal = codepursuit_storage::SqliteRuntimeJournal::open(
        config.database_path(),
        config.session_id().clone(),
    )
    .unwrap();
    let revision = journal.projection().revision();
    let reduction = reduce(
        journal.projection(),
        ReducerCommand {
            expected_revision: revision,
            action: ReducerAction::RequireRecovery,
        },
    )
    .unwrap();
    RuntimeJournal::commit(
        &mut journal,
        CommandId::new("old-recovery").unwrap(),
        revision,
        reduction,
        Vec::new(),
    )
    .unwrap();
    let history = journal.records().to_vec();
    let seed = journal.projection().revision().0;
    drop(journal);

    let mut runtime = SessionRuntime::open(
        config.database_path(),
        config.workspace_root(),
        config.session_id().clone(),
        config.workspace_id().clone(),
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(codepursuit_core::TurnTerminalState::Failed)
    );
    assert_eq!(
        runtime.projection().current_attempt().unwrap().outcome(),
        Some(codepursuit_core::ModelAttemptOutcome::OutcomeUnknown)
    );
    let attempt_id = ModelAttemptId::new(format!(
        "{}:runtime:{seed}:attempt:1",
        config.session_id().as_str()
    ))
    .unwrap();
    let mut provider = FixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        &attempt_id,
        "continued task",
    )]);
    assert_eq!(
        run_tui_session(
            &mut runtime,
            &mut provider,
            &config.invocation_disclosure(),
            |mailbox, sender| {
                let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
                let mut renderer = render::Renderer::default();
                let (_, text) = next_render(mailbox, &mut terminal, &mut renderer);
                assert!(text.contains("completion was not recorded"), "{text}");
                send(sender, Event::Paste("continue".to_owned()));
                key(sender, KeyCode::Enter, KeyModifiers::NONE);
                loop {
                    let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                    if committed(&snapshot) {
                        assert!(has_assistant(&snapshot, "continued task"));
                        key(sender, KeyCode::Char('q'), KeyModifiers::CONTROL);
                        break;
                    }
                }
            }
        ),
        RunExit::Success
    );
    assert_eq!(provider.transcript().len(), 1);
    drop(runtime);
    let journal = codepursuit_storage::SqliteRuntimeJournal::open(
        config.database_path(),
        config.session_id().clone(),
    )
    .unwrap();
    assert_eq!(
        &journal.records()[..history.len()],
        history,
        "old events must not be rewritten"
    );
}

#[test]
fn conversation_search_keeps_the_draft_and_attachments_untouched() {
    let directory = TestDirectory::new();
    let config = config_for(&directory);
    let descriptor = SessionDescriptor::new(config.provider_target().clone(), "{}").unwrap();
    let mut runtime = SessionRuntime::create(
        config.database_path(),
        config.workspace_root(),
        config.session_id().clone(),
        config.workspace_id().clone(),
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let mut adapter = super::tests::adapter(&["old request"]);
    adapter.insert("unfinished draft");
    adapter.attachments.push(
        codepursuit_core::InputAttachmentPath::new("design.png")
            .unwrap()
            .into(),
    );
    adapter.input_cursor = 3;
    adapter.scroll_back = 9;
    let key = |code, modifiers| KeyEvent::new(code, modifiers);
    adapter
        .key_action(key(KeyCode::Char('t'), KeyModifiers::CONTROL), &mut runtime)
        .unwrap();
    assert!(adapter.expanded_activity);
    assert_eq!(adapter.input.as_str(), "unfinished draft");
    assert_eq!(adapter.input_cursor, 3);
    assert_eq!(adapter.scroll_back, 9);
    adapter
        .key_action(key(KeyCode::Char('t'), KeyModifiers::CONTROL), &mut runtime)
        .unwrap();
    assert!(!adapter.expanded_activity);
    adapter
        .key_action(key(KeyCode::Char('f'), KeyModifiers::CONTROL), &mut runtime)
        .unwrap();
    adapter
        .action(
            TuiInput::Terminal(Event::Paste("设计e\u{301}\r\n".to_owned())),
            &mut runtime,
        )
        .unwrap();
    adapter
        .key_action(key(KeyCode::Backspace, KeyModifiers::NONE), &mut runtime)
        .unwrap();
    assert_eq!(adapter.search.as_ref().unwrap().query, "设计");
    for code in [
        KeyCode::Enter,
        KeyCode::Up,
        KeyCode::PageUp,
        KeyCode::PageDown,
    ] {
        assert!(matches!(
            adapter
                .key_action(key(code, KeyModifiers::NONE), &mut runtime)
                .unwrap(),
            super::OwnerAction::Ignore
        ));
    }
    adapter
        .key_action(key(KeyCode::Esc, KeyModifiers::NONE), &mut runtime)
        .unwrap();
    assert!(adapter.search.is_none());
    assert_eq!(adapter.input.as_str(), "unfinished draft");
    assert_eq!(adapter.input_cursor, 3);
    assert_eq!(adapter.attachments[0].as_str(), "design.png");
    assert_eq!(adapter.scroll_back, 9);
    assert!(runtime.projection().current_turn().is_none());
    adapter.clear_input();
    adapter.insert("/search old request");
    assert!(matches!(
        adapter
            .key_action(key(KeyCode::Enter, KeyModifiers::NONE), &mut runtime)
            .unwrap(),
        super::OwnerAction::Ignore
    ));
    assert_eq!(adapter.search.as_ref().unwrap().query, "old request");
    adapter
        .key_action(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &mut runtime)
        .unwrap();
    assert!(adapter.search.is_none());
    assert!(adapter.input.is_empty());
    assert_eq!(adapter.attachments.len(), 1);
}

#[test]
fn project_reopen_cache_isolates_equal_session_ids_and_restores_each_caret() {
    let a_directory = TestDirectory::new();
    let b_directory = TestDirectory::new();
    let a_config = config_for(&a_directory);
    let b_config = config_for(&b_directory);
    assert_eq!(a_config.session_id(), b_config.session_id());
    for (config, label) in [(&a_config, "A"), (&b_config, "B")] {
        let descriptor = SessionDescriptor::new(config.provider_target().clone(), "{}").unwrap();
        let mut runtime = SessionRuntime::create(
            config.database_path(),
            config.workspace_root(),
            config.session_id().clone(),
            config.workspace_id().clone(),
            &descriptor,
            BuiltinToolPolicy::ReadOnly,
            SessionApproval::Deny,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        runtime
            .save_input_draft(
                format!("draft {label}"),
                vec![
                    codepursuit_core::InputAttachmentPath::new(format!("{label}.png"))
                        .unwrap()
                        .into(),
                ],
            )
            .unwrap();
        runtime
            .enqueue_follow_up(format!("queued {label}"), Vec::new(), false)
            .unwrap();
    }
    let mut drafts = super::TuiDraftCache::default();
    for (config, label, expected_cursor, next_cursor) in [
        (&a_config, "A", 7, Some(2)),
        (&b_config, "B", 7, Some(4)),
        (&a_config, "A", 2, None),
        (&b_config, "B", 4, None),
    ] {
        let descriptor = SessionDescriptor::new(config.provider_target().clone(), "{}").unwrap();
        let mut runtime = SessionRuntime::open(
            config.database_path(),
            config.workspace_root(),
            config.session_id().clone(),
            config.workspace_id().clone(),
            &descriptor,
            BuiltinToolPolicy::ReadOnly,
            SessionApproval::Deny,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        let mut provider = FixtureProvider::new(Vec::new());
        assert_eq!(
            run_tui_session_with_cache(
                &mut runtime,
                &mut provider,
                &config.invocation_disclosure(),
                &mut drafts,
                None,
                move |mailbox, sender| {
                    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
                    let mut renderer = render::Renderer::default();
                    let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                    assert_eq!(snapshot.input.as_str(), format!("draft {label}"));
                    assert_eq!(snapshot.input_cursor, expected_cursor);
                    assert_eq!(snapshot.attachments[0].as_str(), format!("{label}.png"));
                    assert_eq!(snapshot.queued_inputs.len(), 1);
                    assert_eq!(snapshot.queued_inputs[0].input, format!("queued {label}"));
                    assert!(snapshot.queue_paused);
                    if let Some(cursor) = next_cursor {
                        key(sender, KeyCode::Home, KeyModifiers::NONE);
                        for _ in 0..cursor {
                            key(sender, KeyCode::Right, KeyModifiers::NONE);
                        }
                        loop {
                            let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                            if snapshot.input_cursor == cursor {
                                break;
                            }
                        }
                    }
                    key(sender, KeyCode::Char('q'), KeyModifiers::CONTROL);
                },
            ),
            RunExit::Success
        );
        assert!(provider.transcript().is_empty());
        assert_eq!(runtime.cursor().0, 0);
        assert!(runtime.projection().current_turn().is_none());
    }
}

#[test]
fn project_failure_notice_survives_the_owner_startup_extension_warning() {
    let directory = TestDirectory::new();
    let config = config_for(&directory);
    let descriptor = SessionDescriptor::new(config.provider_target().clone(), "{}").unwrap();
    let mut runtime = SessionRuntime::create(
        config.database_path(),
        config.workspace_root(),
        config.session_id().clone(),
        config.workspace_id().clone(),
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let registry = crate::lsp::LspRegistry::load(
        runtime.workspace_handle(),
        [(
            "deadline-regression".to_owned(),
            vec!["not-executed".to_owned()],
            "python".to_owned(),
            codepursuit_extensions::LspReadiness::Initialize,
        )],
        codepursuit_platform::ProcessCancellation::default(),
        Instant::now(),
        |_| panic!("an expired startup deadline must not spawn a server"),
    );
    runtime.attach_lsp_registry(Arc::new(registry)).unwrap();
    let mut provider = FixtureProvider::new(Vec::new());
    let exit = run_tui_session_with_cache(
        &mut runtime,
        &mut provider,
        &config.invocation_disclosure(),
        &mut super::TuiDraftCache::default(),
        Some("Project switch failed; reopened original task: session.owner_busy".to_owned()),
        |mailbox, sender| {
            let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
            let mut renderer = render::Renderer::default();
            loop {
                let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                if snapshot.notice.as_deref().is_some_and(|notice| {
                    notice.contains("LSP startup deadline elapsed")
                        && notice.contains("Project switch failed; reopened original task")
                }) {
                    break;
                }
            }
            key(sender, KeyCode::Char('q'), KeyModifiers::CONTROL);
        },
    );
    assert_eq!(exit, RunExit::Success);
    assert!(provider.transcript().is_empty());
    assert!(runtime.projection().current_turn().is_none());
}

#[test]
fn failed_project_draft_save_clears_destination_before_an_ordinary_exit() {
    let directory = TestDirectory::new();
    let target_directory = TestDirectory::new();
    let config = config_for(&directory);
    let target_config = config_for(&target_directory);
    let descriptor = SessionDescriptor::new(config.provider_target().clone(), "{}").unwrap();
    let mut runtime = SessionRuntime::create(
        config.database_path(),
        config.workspace_root(),
        config.session_id().clone(),
        config.workspace_id().clone(),
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let connection = rusqlite::Connection::open(config.database_path()).unwrap();
    connection.execute_batch("CREATE TRIGGER fail_navigation_draft_save BEFORE INSERT ON session_input_drafts BEGIN SELECT RAISE(ABORT, 'navigation draft storage unavailable'); END;").unwrap();
    let mailbox = Arc::new(RenderMailbox::default());
    let (sender, receiver) = mpsc::sync_channel(1);
    let mut adapter = super::tests::adapter(&[]);
    adapter.mailbox = Arc::clone(&mailbox);
    adapter.worker_sender = sender.clone();
    adapter.view = Arc::new(runtime.product_view());
    adapter.insert("keep this draft");
    adapter.input_cursor = 3;
    adapter.pending_project = Some(super::SelectedProjectSession {
        config_path: target_directory.path().join("config.json"),
        session_id: target_config.session_id().clone(),
        config: target_config,
    });
    let ui_mailbox = Arc::clone(&mailbox);
    let ui_sender = sender.clone();
    let ui = thread::spawn(move || {
        let result = catch_unwind(AssertUnwindSafe(|| {
            let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
            let mut renderer = render::Renderer::default();
            next_render(&ui_mailbox, &mut terminal, &mut renderer);
            key(&ui_sender, KeyCode::Char('q'), KeyModifiers::CONTROL);
            loop {
                let (snapshot, _) = next_render(&ui_mailbox, &mut terminal, &mut renderer);
                if snapshot
                    .notice
                    .as_deref()
                    .is_some_and(|notice| notice.contains("Unsent input was not saved"))
                {
                    assert_eq!(snapshot.input.as_str(), "keep this draft");
                    assert_eq!(snapshot.input_cursor, 3);
                    break;
                }
            }
            connection
                .execute_batch("DROP TRIGGER fail_navigation_draft_save")
                .unwrap();
            key(&ui_sender, KeyCode::Char('q'), KeyModifiers::CONTROL);
        }));
        if result.is_err() {
            abort_owner(&ui_sender);
        }
        result.is_ok()
    });
    let mut provider = FixtureProvider::new(Vec::new());
    let result = super::serve_owner(
        &mut runtime,
        &mut provider,
        &mut adapter,
        &sender,
        &receiver,
    );
    assert!(ui.join().unwrap(), "draft-save scenario consumer failed");
    result.unwrap();
    assert!(adapter.pending_project.is_none());
    assert_eq!(adapter.exit, Some(RunExit::Success));
    assert_eq!(
        runtime.input_draft().unwrap().unwrap().input,
        "keep this draft"
    );
    assert!(provider.transcript().is_empty());
    assert!(runtime.projection().current_turn().is_none());
}

#[test]
fn task_switching_preserves_each_draft_and_never_sends_its_queue() {
    use codepursuit_core::{RuntimeProgress, RuntimeStep, ToolHandlerReturn, TurnTerminalState};
    use codepursuit_protocol::{
        EffectOutcome, ToolResult, ToolResultInjectionBoundary, ToolResultSensitivity,
    };

    let directory = TestDirectory::new();
    let config = config_for(&directory);
    let descriptor = SessionDescriptor::new(config.provider_target().clone(), "{}").unwrap();
    let mut runtime = SessionRuntime::create(
        config.database_path(),
        config.workspace_root(),
        config.session_id().clone(),
        config.workspace_id().clone(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let mut adapter = super::tests::adapter(&[]);
    adapter.view = Arc::new(runtime.product_view());
    let old_id = runtime.projection().session_id().clone();
    adapter.insert("unfinished old draft");
    adapter.input_cursor = 3;
    adapter.attachments.push(
        codepursuit_core::InputAttachmentPath::new("old.png")
            .unwrap()
            .into(),
    );
    runtime
        .enqueue_follow_up("old follow-up".to_owned(), Vec::new(), false)
        .unwrap();
    adapter.sync_durable_queue(&runtime).unwrap();
    adapter.open_sessions(&runtime).unwrap();
    wait_for_adapter_session_picker(&mut adapter, &mut runtime, "");
    assert!(matches!(
        adapter
            .key_action(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &mut runtime
            )
            .unwrap(),
        super::OwnerAction::Ignore
    ));
    assert!(adapter.sessions.is_none());
    assert_eq!(adapter.input.as_str(), "unfinished old draft");
    let action = adapter
        .key_action(
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
            &mut runtime,
        )
        .unwrap();
    assert!(matches!(
        action,
        super::OwnerAction::SwitchSession {
            destination: super::SessionDestination::New
        }
    ));
    runtime.new_session().unwrap();
    adapter.session_changed(&runtime, None).unwrap();
    let new_id = runtime.projection().session_id().clone();
    assert!(adapter.input.is_empty());
    assert!(adapter.attachments.is_empty());
    assert!(adapter.follow_ups.is_empty());
    adapter.insert("new draft");
    adapter
        .key_action(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            &mut runtime,
        )
        .unwrap();
    adapter
        .action(
            TuiInput::Terminal(Event::Paste(old_id.as_str().to_owned())),
            &mut runtime,
        )
        .unwrap();
    wait_for_adapter_session_picker(&mut adapter, &mut runtime, old_id.as_str());
    assert_eq!(adapter.input.as_str(), "new draft");
    let action = adapter
        .key_action(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut runtime,
        )
        .unwrap();
    assert!(
        matches!(action, super::OwnerAction::SwitchSession { destination: super::SessionDestination::Existing(ref id) } if id == &old_id)
    );
    runtime = runtime.prepare_session(old_id).unwrap();
    adapter.session_changed(&runtime, None).unwrap();
    assert_eq!(adapter.input.as_str(), "unfinished old draft");
    assert_eq!(adapter.input_cursor, 3);
    assert_eq!(adapter.attachments[0].as_str(), "old.png");
    assert_eq!(adapter.follow_ups[0].input, "old follow-up");
    assert!(adapter.queue_paused);
    assert!(adapter.queued_follow_up(&runtime).unwrap().is_none());
    runtime = runtime.prepare_session(new_id).unwrap();
    adapter.session_changed(&runtime, None).unwrap();
    assert_eq!(adapter.input.as_str(), "new draft");
    assert!(adapter.follow_ups.is_empty());
    assert_eq!(runtime.cursor().0, 0);

    // A durable unfinished task can be inspected or left without closing the TUI.
    runtime.set_permission_mode(SessionApproval::Full).unwrap();
    let RuntimeStep::ProviderDispatch {
        attempt_id,
        request,
    } = runtime
        .start_turn_step(
            codepursuit_protocol::CommandId::new("unfinished-start").unwrap(),
            codepursuit_protocol::TurnId::new("unfinished-turn").unwrap(),
            "unfinished task".to_owned(),
            Vec::new(),
        )
        .unwrap()
    else {
        panic!("the unfinished task must start a Provider request");
    };
    adapter.view = Arc::new(runtime.product_view());
    adapter.initial_notice =
        Some("Project switch failed; reopened original task: session.owner_busy".to_owned());
    assert!(matches!(
        adapter.initial_state(&runtime).unwrap(),
        super::OwnerControl::Continue
    ));
    assert!(adapter.exit.is_none());
    adapter.startup_complete().unwrap();
    let notice = adapter.render_snapshot().notice.unwrap();
    assert!(notice.contains("Project switch failed; reopened original task"));
    assert!(notice.contains("unfinished Turn is durable"));
    assert!(adapter.initial_notice.is_none());
    // An unknown tool outcome must preserve recovery guidance during initialization.
    let tool_call_id = ToolCallId::new("unfinished-process-call").unwrap();
    let mut provider = FixtureProvider::new(vec![tool_exchange(
        &attempt_id,
        &tool_call_id,
        PROCESS_RUN_OPERATION,
        r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":1000}"#,
    )]);
    let completion = codepursuit_core::ProviderPort::send(&mut provider, request);
    let RuntimeStep::EffectDispatch(dispatch) = runtime
        .complete_provider_step(attempt_id.clone(), completion)
        .unwrap()
    else {
        panic!("the accepted process.run Tool must reach its effect boundary");
    };
    let effect_id = dispatch.request().effect().effect_id().clone();
    let intent_digest = dispatch.request().intent().digest().clone();
    // Supply the effect completion without executing the command.
    assert!(matches!(
        runtime.complete_effect_step(
            attempt_id,
            tool_call_id,
            intent_digest,
            effect_id.clone(),
            Ok(ToolHandlerReturn::new(
                effect_id,
                EffectOutcome::OutcomeUnknown,
                ToolResult::json(
                    r#"{"state":"outcome_unknown"}"#,
                    ToolResultSensitivity::Workspace,
                    ToolResultInjectionBoundary::ToolOutput,
                )
                .unwrap(),
            )),
        ),
        Ok(RuntimeStep::Blocked(RuntimeProgress::Terminal(
            TurnTerminalState::RecoveryRequired
        )))
    ));
    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::RecoveryRequired)
    );
    adapter.initial_notice =
        Some("Project switch failed; reopened original task: session.owner_busy".to_owned());
    assert!(matches!(
        adapter.initial_state(&runtime).unwrap(),
        super::OwnerControl::Continue
    ));
    adapter
        .problem(
            &mut runtime,
            &crate::owner::extension_loading_problem(
                "lsp",
                "not started: LSP startup deadline elapsed",
            ),
        )
        .unwrap();
    adapter.startup_complete().unwrap();
    let notice = adapter.render_snapshot().notice.unwrap();
    assert!(notice.contains("Project switch failed; reopened original task"));
    assert!(notice.contains("Recovery required"));
    assert!(
        adapter
            .problem
            .as_ref()
            .unwrap()
            .message
            .contains("LSP startup deadline elapsed")
    );
    assert!(adapter.initial_notice.is_none());
    adapter.clear_notice();
    adapter.initial_state(&runtime).unwrap();
    assert!(
        !adapter
            .render_snapshot()
            .notice
            .unwrap()
            .contains("Project switch failed")
    );
    let cursor = runtime.cursor();
    adapter
        .key_action(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            &mut runtime,
        )
        .unwrap();
    assert!(adapter.sessions.is_some());
    assert_eq!(runtime.cursor(), cursor);
}

#[test]
fn tui_request_fork_selects_a_prefix_refills_without_execution_and_preserves_parent_caret() {
    let directory = TestDirectory::new();
    let config = config_for(&directory);
    let descriptor = SessionDescriptor::new(config.provider_target().clone(), "{}").unwrap();
    let mut runtime = SessionRuntime::create(
        config.database_path(),
        config.workspace_root(),
        config.session_id().clone(),
        config.workspace_id().clone(),
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    fs::write(config.workspace_root().join("note.txt"), "original bytes\n").unwrap();
    fs::write(
        config.workspace_root().join("parent.txt"),
        "parent selection\n",
    )
    .unwrap();
    let old_input = format!(
        "!this must not run on refill {}旧请求末尾",
        "full editable user input ".repeat(12)
    );
    for (index, text) in ["/fork --from", old_input.as_str()].into_iter().enumerate() {
        let attempt_id = ModelAttemptId::new(format!(
            "{}:runtime:0:attempt:{}",
            config.session_id().as_str(),
            index + 1
        ))
        .unwrap();
        let mut provider = FixtureProvider::new(vec![final_exchange(
            FixtureProviderRequest::Start {
                attempt_id: attempt_id.clone(),
            },
            &attempt_id,
            &format!("answer {}", index + 1),
        )]);
        let attachments = if index == 1 {
            vec![
                codepursuit_core::InputAttachmentPath::new("note.txt")
                    .unwrap()
                    .into(),
            ]
        } else {
            Vec::new()
        };
        // The Runtime's typed user-input entry point accepts literal slash and
        // bang text. The interactive CLI deliberately reserves leading bang
        // input for its separate local-shell command.
        let codepursuit_core::RuntimeStep::ProviderDispatch {
            attempt_id,
            request,
        } = runtime
            .start_turn_step(
                codepursuit_protocol::CommandId::new(format!("request-fork-seed-{index}")).unwrap(),
                codepursuit_protocol::TurnId::new(format!("request-fork-seed-{index}")).unwrap(),
                text.to_owned(),
                attachments,
            )
            .unwrap()
        else {
            panic!("the literal user-input fixture must dispatch")
        };
        let completion = codepursuit_core::ProviderPort::send(&mut provider, request);
        runtime
            .complete_provider_step(attempt_id, completion)
            .unwrap();
    }
    let parent_id = config.session_id().clone();
    let parent = codepursuit_storage::SqliteRuntimeJournal::open_read_only(
        config.database_path(),
        parent_id.clone(),
    )
    .unwrap();
    let requests = parent.fork_requests();
    let prefix = parent.ledger()[..requests[1].ledger_index].to_vec();
    let parent_ledger = parent.ledger().to_vec();
    drop(parent);
    runtime
        .save_input_draft(
            "parent unsent".to_owned(),
            vec![
                codepursuit_core::InputAttachmentPath::new("parent.txt")
                    .unwrap()
                    .into(),
            ],
        )
        .unwrap();
    fs::write(
        config.workspace_root().join("note.txt"),
        "current bytes used only on send\n",
    )
    .unwrap();
    let ui_parent = parent_id.clone();
    let ui_input = old_input.clone();
    let mut provider = FixtureProvider::new(Vec::new());
    assert_eq!(
        run_tui_session(
            &mut runtime,
            &mut provider,
            &config.invocation_disclosure(),
            move |mailbox, sender| {
                let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
                let mut renderer = render::Renderer::default();
                let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                assert_eq!(snapshot.input.as_str(), "parent unsent");
                key(sender, KeyCode::Home, KeyModifiers::NONE);
                for _ in 0..5 {
                    key(sender, KeyCode::Right, KeyModifiers::NONE);
                }
                // Recalling a prior slash-shaped request keeps the original draft and
                // caret in the existing history-recall snapshot.
                key(sender, KeyCode::Up, KeyModifiers::NONE);
                key(sender, KeyCode::Up, KeyModifiers::NONE);
                key(sender, KeyCode::Enter, KeyModifiers::NONE);
                loop {
                    let (snapshot, text) = next_render(mailbox, &mut terminal, &mut renderer);
                    if let Some(picker) = &snapshot.option_picker {
                        assert_eq!(picker.title, "Fork before request");
                        assert_eq!(picker.selected, 1);
                        assert_eq!(picker.options[0].value, "1");
                        assert_eq!(picker.options[1].value, "2");
                        assert!(picker.options[1].label.starts_with("1 attachment(s)"));
                        assert!(text.contains("Fork before request"));
                        assert_eq!(snapshot.input.as_str(), "/fork --from");
                        assert!(snapshot.attachments.is_empty());
                        break;
                    }
                }
                key(sender, KeyCode::Esc, KeyModifiers::NONE);
                loop {
                    let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                    if snapshot.option_picker.is_none() {
                        assert_eq!(snapshot.view.session_id, ui_parent);
                        assert_eq!(snapshot.input.as_str(), "/fork --from");
                        assert_eq!(snapshot.input_cursor, "/fork --from".len());
                        assert!(snapshot.attachments.is_empty());
                        break;
                    }
                }
                key(sender, KeyCode::Enter, KeyModifiers::NONE);
                loop {
                    let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                    if snapshot.option_picker.is_some() {
                        break;
                    }
                }
                key(sender, KeyCode::Enter, KeyModifiers::NONE);
                let child_id = loop {
                    let (snapshot, text) = next_render(mailbox, &mut terminal, &mut renderer);
                    if snapshot.view.session_id != ui_parent
                        && snapshot.option_picker.is_none()
                        && snapshot
                            .notice
                            .as_deref()
                            .is_some_and(|notice| notice.starts_with("Fork before request:"))
                    {
                        assert_eq!(snapshot.input.as_str(), ui_input);
                        assert_eq!(snapshot.attachments[0].as_str(), "note.txt");
                        assert!(snapshot.view.runtime.turn.is_none());
                        assert!(text.contains("files shared (no rollback)"), "{text}");
                        assert!(text.contains("Draft restored; not sent"), "{text}");
                        break snapshot.view.session_id.clone();
                    }
                };
                key(sender, KeyCode::Char('p'), KeyModifiers::CONTROL);
                send(sender, Event::Paste("/fork --from".to_owned()));
                wait_for_session_picker(
                    mailbox,
                    sender,
                    &mut terminal,
                    &mut renderer,
                    &child_id,
                    "/fork --from",
                );
                key(sender, KeyCode::Enter, KeyModifiers::NONE);
                loop {
                    let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                    if snapshot.view.session_id == ui_parent && snapshot.sessions.is_none() {
                        assert_eq!(snapshot.input.as_str(), "parent unsent");
                        assert_eq!(snapshot.input_cursor, 5);
                        assert_eq!(snapshot.attachments[0].as_str(), "parent.txt");
                        break;
                    }
                }
                key(sender, KeyCode::Char('p'), KeyModifiers::CONTROL);
                send(sender, Event::Paste(child_id.as_str().to_owned()));
                wait_for_session_picker(
                    mailbox,
                    sender,
                    &mut terminal,
                    &mut renderer,
                    &ui_parent,
                    child_id.as_str(),
                );
                key(sender, KeyCode::Enter, KeyModifiers::NONE);
                loop {
                    let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                    if snapshot.view.session_id == child_id && snapshot.sessions.is_none() {
                        assert_eq!(snapshot.input.as_str(), ui_input);
                        assert_eq!(snapshot.attachments[0].as_str(), "note.txt");
                        break;
                    }
                }
                key(sender, KeyCode::Char('q'), KeyModifiers::CONTROL);
            }
        ),
        RunExit::Success
    );
    assert!(provider.transcript().is_empty());
    let child_id = runtime.projection().session_id().clone();
    let child = codepursuit_storage::SqliteRuntimeJournal::open_read_only(
        config.database_path(),
        child_id.clone(),
    )
    .unwrap();
    assert_eq!(child.ledger(), prefix);
    assert_eq!(child.input_draft().unwrap().unwrap().input, old_input);
    drop(child);
    let parent = codepursuit_storage::SqliteRuntimeJournal::open_read_only(
        config.database_path(),
        parent_id.clone(),
    )
    .unwrap();
    assert_eq!(parent.ledger(), parent_ledger);
    assert_eq!(
        parent.input_draft().unwrap().unwrap().input,
        "parent unsent"
    );
    drop(parent);
    let attempt_id =
        ModelAttemptId::new(format!("{}:runtime:0:attempt:1", child_id.as_str())).unwrap();
    let mut provider = FixtureProvider::new(vec![final_exchange(
        FixtureProviderRequest::Start {
            attempt_id: attempt_id.clone(),
        },
        &attempt_id,
        "edited response",
    )]);
    assert_eq!(
        run_tui_session(
            &mut runtime,
            &mut provider,
            &config.invocation_disclosure(),
            move |mailbox, sender| {
                let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
                let mut renderer = render::Renderer::default();
                let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                assert!(snapshot.input.starts_with("!this must not run"));
                key(sender, KeyCode::Char('u'), KeyModifiers::CONTROL);
                send(sender, Event::Paste("Edited old request".to_owned()));
                key(sender, KeyCode::Enter, KeyModifiers::NONE);
                loop {
                    let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                    if committed(&snapshot) {
                        break;
                    }
                }
                key(sender, KeyCode::Char('q'), KeyModifiers::CONTROL);
            }
        ),
        RunExit::Success
    );
    assert_eq!(provider.transcript().len(), 1);
    let child =
        codepursuit_storage::SqliteRuntimeJournal::open_read_only(config.database_path(), child_id)
            .unwrap();
    let codepursuit_core::SemanticLedgerEntry::UserInputAccepted {
        input, attachments, ..
    } = &child.ledger()[prefix.len()]
    else {
        panic!("edited child input must be accepted")
    };
    assert_eq!(input, "Edited old request");
    assert_eq!(
        child
            .read_cas_blob(
                config.database_path().with_extension("db.cas"),
                attachments[0].blob()
            )
            .unwrap(),
        b"current bytes used only on send\n"
    );
    drop(child);
    runtime = runtime.prepare_session(parent_id).unwrap();
    let first = runtime.fork_requests()[0].clone();
    runtime.fork_before_request(&first).unwrap();
    let literal_child = runtime.projection().session_id().clone();
    for _ in 0..2 {
        let mut provider = FixtureProvider::new(Vec::new());
        run_tui_session(
            &mut runtime,
            &mut provider,
            &config.invocation_disclosure(),
            move |mailbox, sender| {
                let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
                let mut renderer = render::Renderer::default();
                let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                assert_eq!(snapshot.input.as_str(), "/fork --from");
                assert!(snapshot.option_picker.is_none());
                key(sender, KeyCode::Char('q'), KeyModifiers::CONTROL);
            },
        );
        assert!(provider.transcript().is_empty());
        let child = codepursuit_storage::SqliteRuntimeJournal::open_read_only(
            config.database_path(),
            literal_child.clone(),
        )
        .unwrap();
        assert!(child.ledger().is_empty());
        assert_eq!(child.input_draft().unwrap().unwrap().input, "/fork --from");
        drop(child);
        runtime = runtime.prepare_session(literal_child.clone()).unwrap();
    }
}

#[test]
fn tui_current_fork_uses_the_owner_and_keeps_each_draft_and_caret() {
    let directory = TestDirectory::new();
    let config = config_for(&directory);
    let descriptor = SessionDescriptor::new(config.provider_target().clone(), "{}").unwrap();
    let mut runtime = SessionRuntime::create(
        config.database_path(),
        config.workspace_root(),
        config.session_id().clone(),
        config.workspace_id().clone(),
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    fs::write(
        config.workspace_root().join("note.txt"),
        "shared current files\n",
    )
    .unwrap();
    runtime
        .save_input_draft(
            String::new(),
            vec![
                codepursuit_core::InputAttachmentPath::new("note.txt")
                    .unwrap()
                    .into(),
            ],
        )
        .unwrap();
    runtime
        .enqueue_follow_up("parent queued".to_owned(), Vec::new(), false)
        .unwrap();
    let parent_id = config.session_id().clone();
    let ui_parent = parent_id.clone();
    let mut provider = FixtureProvider::new(Vec::new());
    assert_eq!(
        run_tui_session(
            &mut runtime,
            &mut provider,
            &config.invocation_disclosure(),
            move |mailbox, sender| {
                let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
                let mut renderer = render::Renderer::default();
                let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                assert_eq!(snapshot.attachments[0].as_str(), "note.txt");
                assert_eq!(snapshot.queued_inputs.len(), 1);
                send(sender, Event::Paste("/fork --from".to_owned()));
                key(sender, KeyCode::Enter, KeyModifiers::NONE);
                loop {
                    let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                    if snapshot.notice.as_deref().is_some_and(|notice| {
                        notice == "No user requests to select in this Session."
                    }) {
                        assert_eq!(snapshot.view.session_id, ui_parent);
                        assert_eq!(snapshot.input.as_str(), "/fork --from");
                        break;
                    }
                }
                key(sender, KeyCode::Char('u'), KeyModifiers::CONTROL);
                send(sender, Event::Paste("/fork".to_owned()));
                key(sender, KeyCode::Enter, KeyModifiers::NONE);
                let child_id = loop {
                    let (snapshot, text) = next_render(mailbox, &mut terminal, &mut renderer);
                    if snapshot
                        .notice
                        .as_deref()
                        .is_some_and(|notice| notice.starts_with("Fork: history inherited"))
                    {
                        let notice = snapshot.notice.as_deref().unwrap();
                        assert!(notice.contains(ui_parent.as_str()));
                        assert!(notice.contains(snapshot.view.session_id.as_str()));
                        assert!(notice.contains("history inherited"));
                        assert!(notice.contains("no rollback"));
                        assert!(text.contains("files shared"), "80-column screen: {text}");
                        assert!(snapshot.input.is_empty());
                        assert!(snapshot.attachments.is_empty());
                        assert!(snapshot.queued_inputs.is_empty());
                        break snapshot.view.session_id.clone();
                    }
                };
                send(sender, Event::Paste("child unsent".to_owned()));
                key(sender, KeyCode::Home, KeyModifiers::NONE);
                for _ in 0..3 {
                    key(sender, KeyCode::Right, KeyModifiers::NONE);
                }
                key(sender, KeyCode::Char('p'), KeyModifiers::CONTROL);
                // A child also matches its parent's ID through lineage. Select
                // the root's unique visible description instead of the current child.
                send(sender, Event::Paste("(no requests yet)".to_owned()));
                wait_for_session_picker(
                    mailbox,
                    sender,
                    &mut terminal,
                    &mut renderer,
                    &child_id,
                    "(no requests yet)",
                );
                key(sender, KeyCode::Enter, KeyModifiers::NONE);
                loop {
                    let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                    if snapshot.view.session_id == ui_parent {
                        assert!(snapshot.input.is_empty());
                        assert_eq!(snapshot.attachments[0].as_str(), "note.txt");
                        assert_eq!(snapshot.queued_inputs[0].input, "parent queued");
                        assert!(snapshot.queue_paused);
                        break;
                    }
                }
                send(sender, Event::Paste("parent unsent".to_owned()));
                key(sender, KeyCode::Home, KeyModifiers::NONE);
                for _ in 0..5 {
                    key(sender, KeyCode::Right, KeyModifiers::NONE);
                }
                key(sender, KeyCode::Char('p'), KeyModifiers::CONTROL);
                send(sender, Event::Paste(child_id.as_str().to_owned()));
                wait_for_session_picker(
                    mailbox,
                    sender,
                    &mut terminal,
                    &mut renderer,
                    &ui_parent,
                    child_id.as_str(),
                );
                key(sender, KeyCode::Enter, KeyModifiers::NONE);
                loop {
                    let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                    if snapshot.view.session_id == child_id && snapshot.sessions.is_none() {
                        assert_eq!(snapshot.input.as_str(), "child unsent");
                        assert_eq!(snapshot.input_cursor, 3);
                        assert!(snapshot.attachments.is_empty());
                        assert!(snapshot.queued_inputs.is_empty());
                        break;
                    }
                }
                key(sender, KeyCode::Char('p'), KeyModifiers::CONTROL);
                send(sender, Event::Paste("(no requests yet)".to_owned()));
                wait_for_session_picker(
                    mailbox,
                    sender,
                    &mut terminal,
                    &mut renderer,
                    &child_id,
                    "(no requests yet)",
                );
                key(sender, KeyCode::Enter, KeyModifiers::NONE);
                loop {
                    let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                    if snapshot.view.session_id == ui_parent && snapshot.sessions.is_none() {
                        assert_eq!(snapshot.input.as_str(), "parent unsent");
                        assert_eq!(snapshot.input_cursor, 5);
                        assert_eq!(snapshot.attachments[0].as_str(), "note.txt");
                        break;
                    }
                }
                key(sender, KeyCode::Char('q'), KeyModifiers::CONTROL);
            },
        ),
        RunExit::Success
    );
    assert_eq!(runtime.projection().session_id(), &parent_id);
    assert!(provider.transcript().is_empty());
    assert_eq!(
        runtime.input_draft().unwrap().unwrap().input,
        "parent unsent"
    );
    assert_eq!(
        fs::read_to_string(config.workspace_root().join("note.txt")).unwrap(),
        "shared current files\n"
    );
}

#[test]
fn task_switching_preserves_mixed_durable_fifo_order() {
    let directory = TestDirectory::new();
    let config = config_for(&directory);
    let descriptor = SessionDescriptor::new(config.provider_target().clone(), "{}").unwrap();
    let mut runtime = SessionRuntime::create(
        config.database_path(),
        config.workspace_root(),
        config.session_id().clone(),
        config.workspace_id().clone(),
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let mut adapter = super::tests::adapter(&[]);
    adapter.view = Arc::new(runtime.product_view());
    runtime
        .enqueue_follow_up("saved first".to_owned(), Vec::new(), false)
        .unwrap();
    runtime
        .enqueue_follow_up("saved second".to_owned(), Vec::new(), false)
        .unwrap();
    adapter.sync_durable_queue(&runtime).unwrap();
    runtime
        .enqueue_follow_up("saved third".to_owned(), Vec::new(), false)
        .unwrap();
    adapter.sync_durable_queue(&runtime).unwrap();
    let old_id = runtime.projection().session_id().clone();

    runtime.new_session().unwrap();
    adapter.session_changed(&runtime, None).unwrap();
    let new_id = runtime.projection().session_id().clone();
    assert!(adapter.follow_ups.is_empty());

    runtime = runtime.prepare_session(old_id).unwrap();
    adapter.session_changed(&runtime, None).unwrap();
    assert_eq!(
        adapter
            .follow_ups
            .iter()
            .map(|queued| queued.input.as_str())
            .collect::<Vec<_>>(),
        ["saved first", "saved second", "saved third"]
    );

    runtime = runtime.prepare_session(new_id).unwrap();
    adapter.session_changed(&runtime, None).unwrap();
    assert!(adapter.follow_ups.is_empty());
}

#[test]
fn model_picker_filters_real_catalog_and_preserves_draft_through_header_update() {
    let directory = TestDirectory::new();
    let config = config_for(&directory);
    let descriptor = SessionDescriptor::new(config.provider_target().clone(), "{}").unwrap();
    let mut runtime = SessionRuntime::create(
        config.database_path(),
        config.workspace_root(),
        config.session_id().clone(),
        config.workspace_id().clone(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::Interactive,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let mut adapter = super::tests::adapter(&[]);
    adapter.local_config_display.loaded_model =
        config.provider_target().model().as_str().to_owned();
    adapter.view = Arc::new(runtime.product_view());
    adapter.input = Arc::new("unfinished draft".to_owned());
    adapter.input_cursor = 7;
    adapter.attachments = vec![
        codepursuit_core::InputAttachmentPath::new("notes.md")
            .unwrap()
            .into(),
    ];
    adapter.history_query = Some("older task".to_owned());
    adapter.history_draft = Some((Arc::new("unfinished draft".to_owned()), 7));

    let models = vec![
        AvailableModel {
            id: "fixture-model".to_owned(),
            name: Some("Current".to_owned()),
            context_tokens: Some(128000),
            input_tokens: None,
            output_tokens: Some(4096),
            effort_tokens: Vec::new(),
            anthropic_thinking_adaptive: None,
            anthropic_thinking_enabled: None,
            anthropic_image_input_supported: None,
        },
        AvailableModel {
            id: "fixture-model-next".to_owned(),
            name: Some("Display\u{001b}[31m\nnext".to_owned()),
            context_tokens: None,
            input_tokens: None,
            output_tokens: None,
            effort_tokens: Vec::new(),
            anthropic_thinking_adaptive: None,
            anthropic_thinking_enabled: None,
            anthropic_image_input_supported: None,
        },
    ];
    adapter.models_loaded(&runtime, models.clone()).unwrap();
    adapter.draw().unwrap();
    let snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
    assert_eq!(snapshot.loaded_config_model, "fixture-model");
    assert_eq!(snapshot.disclosure.provider.model, "fixture-model");
    let mut renderer = render::Renderer::default();
    let mut terminal = Terminal::new(TestBackend::new(45, 14)).unwrap();
    terminal
        .draw(|frame| renderer.render(frame, &snapshot))
        .unwrap();
    let text: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(text.contains("fixture-model"), "{text}");
    assert!(text.contains("Display\\u{001B}[31m\\nnext"), "{text}");
    assert!(text.contains("limits (tokens):"), "{text}");
    assert!(text.contains("context: 128000"), "{text}");
    assert!(text.contains("input: unknown"), "{text}");
    assert!(text.contains("output: 4096"), "{text}");

    let cancel = adapter
        .key_action(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut runtime,
        )
        .unwrap();
    assert!(matches!(cancel, super::OwnerAction::Ignore));
    assert!(adapter.model_picker.is_none());
    adapter.models_loaded(&runtime, models).unwrap();
    adapter.draw().unwrap();
    let _ = adapter.mailbox.slot.lock().unwrap().latest.take();

    adapter
        .action(
            TuiInput::Terminal(Event::Paste("next".to_owned())),
            &mut runtime,
        )
        .unwrap();
    let filtered_snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
    terminal
        .draw(|frame| renderer.render(frame, &filtered_snapshot))
        .unwrap();
    let filtered_text: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(
        filtered_text.contains("limits (tokens): unknown"),
        "{filtered_text}"
    );
    let action = adapter
        .key_action(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut runtime,
        )
        .unwrap();
    let (selected, selected_limits_observed) = match action {
        super::OwnerAction::SelectModel {
            model,
            effort,
            limits_observed,
            ..
        } => {
            assert!(effort.is_none());
            (model, limits_observed)
        }
        _ => panic!("expected model selection action"),
    };
    assert_eq!(selected.as_str(), "fixture-model-next");
    assert!(selected_limits_observed);
    assert_eq!(adapter.input.as_str(), "unfinished draft");
    assert_eq!(adapter.input_cursor, 7);
    assert_eq!(adapter.attachments[0].as_str(), "notes.md");
    assert_eq!(adapter.history_query.as_deref(), Some("older task"));
    assert_eq!(
        adapter.history_draft.as_ref().map(|(_, cursor)| *cursor),
        Some(7)
    );

    let mut provider = FixtureProvider::new(Vec::new());
    runtime
        .select_model_with_limits(&mut provider, selected, None, None, None, None, true)
        .unwrap();
    adapter.model_changed(&runtime, false, false).unwrap();
    adapter.draw().unwrap();
    let snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
    assert_eq!(snapshot.loaded_config_model, "fixture-model");
    assert_eq!(snapshot.disclosure.provider.model, "fixture-model-next");
    let mut wide_terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    wide_terminal
        .draw(|frame| renderer.render(frame, &snapshot))
        .unwrap();
    let text: String = wide_terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(text.contains("openai/fixture-model-next"), "{text}");
    assert!(!text.contains("default?"), "{text}");
    assert_eq!(adapter.input.as_str(), "unfinished draft");
    assert_eq!(adapter.attachments[0].as_str(), "notes.md");
    assert_eq!(adapter.history_query.as_deref(), Some("older task"));

    adapter.history_query = None;
    adapter.input = Arc::new("/model direct-model".to_owned());
    adapter.input_cursor = adapter.input.len();
    let direct_action = adapter
        .key_action(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut runtime,
        )
        .unwrap();
    let (direct_model, direct_limits_observed) = match direct_action {
        super::OwnerAction::SelectModel {
            model,
            effort,
            limits_observed,
            ..
        } => {
            assert!(effort.is_none());
            (model, limits_observed)
        }
        _ => panic!("expected direct model selection action"),
    };
    assert_eq!(adapter.input.as_str(), "/model direct-model");
    assert!(!direct_limits_observed);
    runtime
        .select_model_with_limits(&mut provider, direct_model, None, None, None, None, false)
        .unwrap();
    adapter.model_changed(&runtime, false, false).unwrap();
    assert!(adapter.input.is_empty());
    assert_eq!(adapter.attachments[0].as_str(), "notes.md");

    adapter.input = Arc::new("/model fixture-model".to_owned());
    adapter.input_cursor = adapter.input.len();
    let action = adapter
        .key_action(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut runtime,
        )
        .unwrap();
    let super::OwnerAction::SelectModel { model, .. } = action else {
        panic!("expected direct model selection action");
    };
    runtime
        .select_model_with_limits(&mut provider, model, None, None, None, None, false)
        .unwrap();
    adapter.model_changed(&runtime, false, false).unwrap();
    adapter.draw().unwrap();
    let snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
    assert_eq!(snapshot.loaded_config_model, "fixture-model");
    assert_eq!(snapshot.disclosure.provider.model, "fixture-model");
    let saved = codepursuit_storage::SqliteRuntimeJournal::read_session_descriptor(
        config.database_path(),
        config.session_id().clone(),
    )
    .unwrap();
    assert_eq!(saved.provider_target().model().as_str(), "fixture-model");
}

#[test]
fn gemini_thinking_command_dispatches_and_renders_native_choice() {
    let directory = TestDirectory::new();
    let config = config_for(&directory);
    let base = config.provider_target();
    let target = ProviderTargetV1::new(
        ProviderKind::new("gemini").unwrap(),
        base.endpoint().clone(),
        base.account_profile().clone(),
        ProviderApiSurfaceV1::new("generate_content", "fixture").unwrap(),
        ProviderModelIdentity::new("gemini-fixture-model").unwrap(),
        base.transport_options_fingerprint().clone(),
    );
    let descriptor = SessionDescriptor::new(target, "{}").unwrap();
    let mut runtime = SessionRuntime::create(
        config.database_path(),
        config.workspace_root(),
        config.session_id().clone(),
        config.workspace_id().clone(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::Interactive,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let mut adapter = super::tests::adapter(&[]);
    adapter.local_config_display.loaded_settings.gemini_thinking =
        Some(codepursuit_storage::GeminiThinkingSelection::budget(0).unwrap());
    let mut disclosure = config.invocation_disclosure();
    disclosure.provider.kind = "gemini".to_owned();
    disclosure.provider.api_surface = "generate_content".to_owned();
    adapter.disclosure = Arc::new(disclosure);
    adapter.view = Arc::new(runtime.product_view());
    adapter.initial_state(&runtime).unwrap();
    assert!(adapter.disclosure.provider.anthropic_thinking.is_none());
    adapter.input = Arc::new("/thinking level future".to_owned());
    adapter.input_cursor = adapter.input.len();
    let action = adapter
        .key_action(KeyEvent::from(KeyCode::Enter), &mut runtime)
        .unwrap();
    let (model, effort, anthropic_thinking, gemini_thinking) = match action {
        super::OwnerAction::SelectModel {
            model,
            effort,
            anthropic_thinking,
            gemini_thinking,
            ..
        } => (model, effort, anthropic_thinking, gemini_thinking),
        _ => panic!("expected Gemini thinking selection action"),
    };
    assert_eq!(model.as_str(), "gemini-fixture-model");
    assert!(effort.is_none());
    assert!(anthropic_thinking.is_none());
    assert_eq!(
        gemini_thinking,
        Some(codepursuit_providers::GeminiThinking::level("future").unwrap())
    );
    let mut provider = FixtureProvider::new(Vec::new());
    runtime
        .select_model_with_limits(
            &mut provider,
            model,
            effort,
            anthropic_thinking,
            gemini_thinking,
            None,
            false,
        )
        .unwrap();
    assert_eq!(
        runtime.current_descriptor().gemini_thinking(),
        Some(&codepursuit_storage::GeminiThinkingSelection::level("future").unwrap())
    );
    assert!(
        crate::model_settings::summary(&runtime).contains("future"),
        "{}",
        crate::model_settings::summary(&runtime)
    );
    adapter.model_changed(&runtime, false, false).unwrap();
    assert!(
        adapter
            .notice
            .as_deref()
            .unwrap_or_default()
            .contains("future"),
        "{}",
        adapter.notice.as_deref().unwrap_or_default()
    );
    adapter.notice = None;
    adapter.draw().unwrap();
    let snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    let mut renderer = render::Renderer::default();
    terminal
        .draw(|frame| renderer.render(frame, &snapshot))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let width = usize::from(buffer.area.width);
    let footer_start = usize::from(buffer.area.height.saturating_sub(2));
    let footer_text: String = buffer
        .content()
        .chunks(width)
        .skip(footer_start)
        .flat_map(|row| row.iter().map(|cell| cell.symbol()))
        .collect();
    assert!(footer_text.contains("level future?"), "{footer_text}");
    assert!(
        !footer_text.contains("Model settings saved"),
        "{footer_text}"
    );

    adapter.input = Arc::new("/thinking".to_owned());
    adapter.input_cursor = adapter.input.len();
    assert!(matches!(
        adapter
            .key_action(KeyEvent::from(KeyCode::Enter), &mut runtime)
            .unwrap(),
        super::OwnerAction::Ignore
    ));
    let notice = adapter.notice.as_deref().unwrap_or_default();
    assert!(notice.contains("Gemini thinking"), "{notice}");
    assert!(notice.contains("future"), "{notice}");

    for (command, expected) in [
        ("/thinking budget 0", Some(0)),
        ("/thinking budget -1", Some(-1)),
        ("/thinking default", None),
        ("/thinking budget -1", Some(-1)),
    ] {
        adapter.input = Arc::new(command.to_owned());
        adapter.input_cursor = adapter.input.len();
        let action = adapter
            .key_action(KeyEvent::from(KeyCode::Enter), &mut runtime)
            .unwrap();
        let super::OwnerAction::SelectModel {
            model,
            effort,
            anthropic_thinking,
            gemini_thinking,
            ..
        } = action
        else {
            panic!("expected typed thinking selection for {command}");
        };
        runtime
            .select_model_with_limits(
                &mut provider,
                model,
                effort,
                anthropic_thinking,
                gemini_thinking,
                None,
                false,
            )
            .unwrap();
        adapter.model_changed(&runtime, false, false).unwrap();
        let saved = adapter.saved_settings.as_ref().unwrap();
        assert_eq!(
            saved.gemini_thinking,
            expected.map(
                |budget| codepursuit_storage::GeminiThinkingSelection::budget(budget).unwrap()
            ),
            "{command}",
        );
        assert_eq!(
            adapter.local_config_display.loaded_settings.gemini_thinking,
            Some(codepursuit_storage::GeminiThinkingSelection::budget(0).unwrap()),
        );
    }

    let original_session = runtime.projection().session_id().clone();
    runtime.new_session().unwrap();
    adapter.session_changed(&runtime, None).unwrap();
    assert_eq!(
        adapter.saved_settings.as_ref().unwrap().gemini_thinking,
        Some(codepursuit_storage::GeminiThinkingSelection::budget(-1).unwrap()),
    );
    runtime = runtime.prepare_session(original_session).unwrap();
    adapter.session_changed(&runtime, None).unwrap();
    assert_eq!(
        adapter.saved_settings.as_ref().unwrap().gemini_thinking,
        Some(codepursuit_storage::GeminiThinkingSelection::budget(-1).unwrap()),
    );

    adapter.input = Arc::new("/model gemini-next".to_owned());
    adapter.input_cursor = adapter.input.len();
    let action = adapter
        .key_action(KeyEvent::from(KeyCode::Enter), &mut runtime)
        .unwrap();
    let super::OwnerAction::SelectModel {
        model,
        effort,
        anthropic_thinking,
        gemini_thinking,
        ..
    } = action
    else {
        panic!("expected model selection");
    };
    assert!(gemini_thinking.is_none());
    runtime
        .select_model_with_limits(
            &mut provider,
            model,
            effort,
            anthropic_thinking,
            gemini_thinking,
            None,
            false,
        )
        .unwrap();
    adapter.model_changed(&runtime, false, true).unwrap();
    assert!(
        adapter
            .saved_settings
            .as_ref()
            .unwrap()
            .gemini_thinking
            .is_none()
    );
    assert_eq!(
        adapter.local_config_display.loaded_settings.gemini_thinking,
        Some(codepursuit_storage::GeminiThinkingSelection::budget(0).unwrap()),
    );
}

#[test]
fn local_effort_and_language_pickers_show_real_choices_and_preserve_cancel() {
    let directory = TestDirectory::new();
    let config = config_for(&directory);
    let base = config.provider_target();
    let native = ProviderTargetV1::new(
        ProviderKind::new("deepseek").unwrap(),
        base.endpoint().clone(),
        base.account_profile().clone(),
        ProviderApiSurfaceV1::new("chat_completions", "fixture").unwrap(),
        ProviderModelIdentity::new("deepseek-v4-flash").unwrap(),
        base.transport_options_fingerprint().clone(),
    );
    let descriptor = SessionDescriptor::new(native, "{}").unwrap();
    let mut runtime = SessionRuntime::create(
        config.database_path(),
        config.workspace_root(),
        config.session_id().clone(),
        config.workspace_id().clone(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::Interactive,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let mut adapter = super::tests::adapter(&[]);
    adapter
        .local_config_display
        .loaded_settings
        .reasoning_effort = Some("future-level".to_owned());
    adapter
        .local_config_display
        .loaded_settings
        .response_language = ResponseLanguage::Chinese;
    adapter.view = Arc::new(runtime.product_view());
    adapter.initial_state(&runtime).unwrap();
    let mut provider = FixtureProvider::new(Vec::new());
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    let mut renderer = render::Renderer::default();

    adapter.input = Arc::new("/effort".to_owned());
    adapter.input_cursor = adapter.input.len();
    assert!(matches!(
        adapter
            .key_action(KeyEvent::from(KeyCode::Enter), &mut runtime)
            .unwrap(),
        super::OwnerAction::Ignore
    ));
    let snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
    terminal
        .draw(|frame| renderer.render(frame, &snapshot))
        .unwrap();
    let text: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(text.contains("Reasoning effort"), "{text}");
    assert!(text.contains("default (native)"), "{text}");
    assert!(
        text.contains("low") && text.contains("high") && text.contains("max"),
        "{text}"
    );
    assert!(matches!(
        adapter
            .key_action(KeyEvent::from(KeyCode::Esc), &mut runtime)
            .unwrap(),
        super::OwnerAction::Ignore
    ));
    assert_eq!(runtime.reasoning_effort().unwrap(), None);
    assert_eq!(adapter.input.as_str(), "/effort");

    // An explicit token outside the confirmed menu remains a selected,
    // unconfirmed choice. Confirming without navigation must preserve it.
    let future_effort = codepursuit_providers::NativeReasoningEffort::new("future-level").unwrap();
    runtime
        .select_model_with_limits(
            &mut provider,
            ProviderModelIdentity::new("deepseek-v4-flash").unwrap(),
            Some(future_effort.clone()),
            None,
            None,
            None,
            false,
        )
        .unwrap();
    adapter.model_changed(&runtime, false, false).unwrap();
    assert!(matches!(
        adapter
            .key_action(KeyEvent::from(KeyCode::Enter), &mut runtime)
            .unwrap(),
        super::OwnerAction::Ignore
    ));
    let snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
    terminal
        .draw(|frame| renderer.render(frame, &snapshot))
        .unwrap();
    let text: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(text.contains("future-level"), "{text}");
    assert!(text.contains("support unconfirmed"), "{text}");
    let action = adapter
        .key_action(KeyEvent::from(KeyCode::Enter), &mut runtime)
        .unwrap();
    let (model, effort) = match action {
        super::OwnerAction::SelectModel { model, effort, .. } => (model, effort),
        _ => panic!("expected current unconfirmed effort selection"),
    };
    assert_eq!(effort, Some(future_effort.clone()));
    runtime
        .select_model_with_limits(
            &mut provider,
            model,
            effort.clone(),
            None,
            None,
            None,
            false,
        )
        .unwrap();
    adapter.model_changed(&runtime, false, false).unwrap();
    assert_eq!(runtime.reasoning_effort().unwrap(), effort);
    assert_eq!(
        adapter.saved_settings.as_ref().unwrap().reasoning_effort,
        adapter
            .local_config_display
            .loaded_settings
            .reasoning_effort,
    );
    assert_eq!(
        adapter.disclosure.provider.reasoning_effort.as_deref(),
        Some("configured future-level (support unconfirmed)")
    );
    let footer_snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
    let mut wide_footer = Terminal::new(TestBackend::new(100, 30)).unwrap();
    wide_footer
        .draw(|frame| renderer.render(frame, &footer_snapshot))
        .unwrap();
    let wide_footer_text: String = wide_footer
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(
        wide_footer_text.contains("future-level?"),
        "{wide_footer_text}"
    );
    let mut narrow_footer = Terminal::new(TestBackend::new(45, 14)).unwrap();
    narrow_footer
        .draw(|frame| renderer.render(frame, &footer_snapshot))
        .unwrap();
    let narrow_footer_text: String = narrow_footer
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(
        narrow_footer_text.contains("future-level?"),
        "{narrow_footer_text}"
    );

    // Switching to another known model clears the unconfirmed token and
    // exposes the reset reason in the actual TUI success notice.
    adapter.input = Arc::new("/model deepseek-v4-pro".to_owned());
    adapter.input_cursor = adapter.input.len();
    let action = adapter
        .key_action(KeyEvent::from(KeyCode::Enter), &mut runtime)
        .unwrap();
    let (model, effort) = match action {
        super::OwnerAction::SelectModel { model, effort, .. } => (model, effort),
        _ => panic!("expected model selection action"),
    };
    assert!(effort.is_none());
    runtime
        .select_model_with_limits(&mut provider, model, effort, None, None, None, false)
        .unwrap();
    adapter.model_changed(&runtime, true, false).unwrap();
    assert!(
        adapter
            .saved_settings
            .as_ref()
            .unwrap()
            .reasoning_effort
            .is_none()
    );
    assert_eq!(
        adapter
            .local_config_display
            .loaded_settings
            .reasoning_effort
            .as_deref(),
        Some("future-level")
    );
    assert!(
        adapter
            .notice
            .as_deref()
            .is_some_and(|notice| notice.contains("previous native effort was cleared"))
    );

    // Reopen the same menu and apply one of the actual native choices. The
    // owner receives a typed model-selection action and no Provider request.
    adapter.input = Arc::new("/effort".to_owned());
    adapter.input_cursor = adapter.input.len();
    assert!(matches!(
        adapter
            .key_action(KeyEvent::from(KeyCode::Enter), &mut runtime)
            .unwrap(),
        super::OwnerAction::Ignore
    ));
    assert!(matches!(
        adapter
            .key_action(KeyEvent::from(KeyCode::Down), &mut runtime)
            .unwrap(),
        super::OwnerAction::Ignore
    ));
    adapter
        .key_action(KeyEvent::from(KeyCode::Down), &mut runtime)
        .unwrap();
    let action = adapter
        .key_action(KeyEvent::from(KeyCode::Enter), &mut runtime)
        .unwrap();
    let (model, effort) = match action {
        super::OwnerAction::SelectModel { model, effort, .. } => (model, effort),
        _ => panic!("expected native effort selection"),
    };
    assert_eq!(
        effort,
        Some(codepursuit_providers::NativeReasoningEffort::new("low").unwrap())
    );
    runtime
        .select_model_with_limits(
            &mut provider,
            model,
            effort.clone(),
            None,
            None,
            None,
            false,
        )
        .unwrap();
    adapter.model_changed(&runtime, false, false).unwrap();
    assert_eq!(runtime.reasoning_effort().unwrap(), effort);
    assert!(adapter.input.is_empty());

    adapter.input = Arc::new("/language".to_owned());
    adapter.input_cursor = adapter.input.len();
    assert!(matches!(
        adapter
            .key_action(KeyEvent::from(KeyCode::Enter), &mut runtime)
            .unwrap(),
        super::OwnerAction::Ignore
    ));
    let snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
    terminal
        .draw(|frame| renderer.render(frame, &snapshot))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let width = usize::from(buffer.area.width);
    let text = buffer
        .content()
        .chunks(width)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("Reply language"), "{text}");
    assert!(text.contains("Auto (follow user)"), "{text}");
    assert!(text.contains("English"), "{text}");
    for symbol in ["中", "文", "日", "本", "語", "한", "국", "어"] {
        assert!(text.contains(symbol), "{symbol}: {text}");
    }
    assert!(matches!(
        adapter
            .key_action(
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                &mut runtime
            )
            .unwrap(),
        super::OwnerAction::Ignore
    ));
    assert_eq!(runtime.response_language().unwrap(), ResponseLanguage::Auto);
    assert_eq!(adapter.input.as_str(), "/language");

    assert!(matches!(
        adapter
            .key_action(KeyEvent::from(KeyCode::Enter), &mut runtime)
            .unwrap(),
        super::OwnerAction::Ignore
    ));
    adapter
        .key_action(KeyEvent::from(KeyCode::Down), &mut runtime)
        .unwrap();
    let action = adapter
        .key_action(KeyEvent::from(KeyCode::Enter), &mut runtime)
        .unwrap();
    let language = match action {
        super::OwnerAction::SelectLanguage { language } => language,
        _ => panic!("expected typed response-language selection"),
    };
    assert_eq!(language, ResponseLanguage::Chinese);
    runtime.select_language(language).unwrap();
    adapter.language_changed(&runtime).unwrap();
    assert_eq!(
        runtime.response_language().unwrap(),
        ResponseLanguage::Chinese
    );
    assert!(adapter.input.is_empty());
    assert_eq!(
        adapter.saved_settings.as_ref().unwrap().response_language,
        ResponseLanguage::Chinese
    );
    assert_eq!(
        adapter
            .local_config_display
            .loaded_settings
            .response_language,
        ResponseLanguage::Chinese
    );
}

#[test]
fn anthropic_reported_effort_is_rendered_in_the_shared_tui_picker() {
    let directory = TestDirectory::new();
    let config = config_for(&directory);
    let base = config.provider_target();
    let target = ProviderTargetV1::new(
        ProviderKind::new("anthropic").unwrap(),
        base.endpoint().clone(),
        base.account_profile().clone(),
        ProviderApiSurfaceV1::new("messages", "fixture").unwrap(),
        ProviderModelIdentity::new("claude-fixture-current").unwrap(),
        base.transport_options_fingerprint().clone(),
    );
    let descriptor = SessionDescriptor::new(target, "{}").unwrap();
    let mut runtime = SessionRuntime::create(
        config.database_path(),
        config.workspace_root(),
        config.session_id().clone(),
        config.workspace_id().clone(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::Interactive,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let reported_models = vec![AvailableModel {
        id: "claude-fixture-current".to_owned(),
        name: Some("Claude Fixture".to_owned()),
        context_tokens: Some(200_000),
        input_tokens: Some(190_000),
        output_tokens: Some(8_192),
        effort_tokens: vec!["future-level".to_owned(), "high".to_owned()],
        anthropic_thinking_adaptive: Some(true),
        anthropic_thinking_enabled: Some(false),
        anthropic_image_input_supported: None,
    }];

    let mut adapter = super::tests::adapter(&[]);
    let mut disclosure = config.invocation_disclosure();
    disclosure.provider.kind = "anthropic".to_owned();
    disclosure.provider.api_surface = "messages".to_owned();
    adapter.disclosure = Arc::new(disclosure);
    adapter.view = Arc::new(runtime.product_view());
    adapter.initial_state(&runtime).unwrap();
    adapter.input = Arc::new("/thinking".to_owned());
    adapter.input_cursor = adapter.input.len();
    assert!(matches!(
        adapter
            .key_action(KeyEvent::from(KeyCode::Enter), &mut runtime)
            .unwrap(),
        super::OwnerAction::ListModels
    ));
    runtime.observe_model_directory(reported_models.clone());
    adapter.models_loaded(&runtime, reported_models).unwrap();
    adapter.draw().unwrap();
    let thinking_snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
    for (width, height) in [(132, 40), (80, 40)] {
        let mut thinking_terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut thinking_renderer = render::Renderer::default();
        thinking_terminal
            .draw(|frame| thinking_renderer.render(frame, &thinking_snapshot))
            .unwrap();
        let rendered = thinking_terminal
            .backend()
            .buffer()
            .content()
            .chunks(width as usize)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            rendered.contains("adaptive: reported supported"),
            "{width}x{height}: {rendered}"
        );
        assert!(
            rendered.contains("enabled: reported not supported"),
            "{width}x{height}: {rendered}"
        );
        assert!(
            rendered.contains("Current: default (native; omitted)"),
            "{width}x{height}: {rendered}"
        );
        assert!(
            rendered.contains("Default omits the thinking parameter."),
            "{width}x{height}: {rendered}"
        );
        assert!(
            rendered.contains("Use /thinking enabled N for an explicit budget."),
            "{width}x{height}: {rendered}"
        );
        assert!(
            rendered.contains("No budget is selected automatically."),
            "{width}x{height}: {rendered}"
        );
    }
    assert!(adapter.option_picker.is_some());
    assert!(matches!(
        adapter
            .key_action(KeyEvent::from(KeyCode::Esc), &mut runtime)
            .unwrap(),
        super::OwnerAction::Ignore
    ));
    assert!(adapter.option_picker.is_none());
    assert!(runtime.current_descriptor().anthropic_thinking().is_none());

    adapter.input = Arc::new("/thinking".to_owned());
    adapter.input_cursor = adapter.input.len();
    assert!(matches!(
        adapter
            .key_action(KeyEvent::from(KeyCode::Enter), &mut runtime)
            .unwrap(),
        super::OwnerAction::Ignore
    ));
    adapter
        .key_action(KeyEvent::from(KeyCode::Down), &mut runtime)
        .unwrap();
    let selected = adapter
        .key_action(KeyEvent::from(KeyCode::Enter), &mut runtime)
        .unwrap();
    assert!(matches!(
        selected,
        super::OwnerAction::SelectModel {
            model,
            anthropic_thinking: Some(codepursuit_providers::AnthropicThinking::Adaptive),
            ..
        } if model.as_str() == "claude-fixture-current"
    ));

    adapter.input = Arc::new("/effort".to_owned());
    adapter.input_cursor = adapter.input.len();
    assert!(matches!(
        adapter
            .key_action(KeyEvent::from(KeyCode::Enter), &mut runtime)
            .unwrap(),
        super::OwnerAction::Ignore
    ));

    let snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    let mut renderer = render::Renderer::default();
    terminal
        .draw(|frame| renderer.render(frame, &snapshot))
        .unwrap();
    let text: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(text.contains("Reasoning effort"), "{text}");
    assert!(text.contains("future-level"), "{text}");
    assert!(text.contains("high"), "{text}");
    assert!(!text.contains("low"), "{text}");
    assert!(matches!(
        adapter
            .key_action(KeyEvent::from(KeyCode::Esc), &mut runtime)
            .unwrap(),
        super::OwnerAction::Ignore
    ));

    adapter.input = Arc::new("/thinking enabled 4096".to_owned());
    adapter.input_cursor = adapter.input.len();
    let action = adapter
        .key_action(KeyEvent::from(KeyCode::Enter), &mut runtime)
        .unwrap();
    let (model, thinking) = match action {
        super::OwnerAction::SelectModel {
            model,
            anthropic_thinking,
            ..
        } => (model, anthropic_thinking),
        _ => panic!("reported unsupported thinking remains an explicit selection"),
    };
    assert_eq!(model.as_str(), "claude-fixture-current");
    assert_eq!(
        thinking,
        Some(codepursuit_providers::AnthropicThinking::Enabled {
            budget_tokens: 4096,
        })
    );
    let mut provider = FixtureProvider::new(Vec::new());
    runtime
        .select_model_with_limits(&mut provider, model, None, thinking, None, None, false)
        .unwrap();
    adapter.model_changed(&runtime, false, false).unwrap();
    assert!(
        adapter
            .notice
            .as_deref()
            .is_some_and(|notice| notice.contains("/thinking default")),
        "{:?}",
        adapter.notice
    );

    let snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
    for (width, height) in [(132, 40), (80, 40)] {
        let mut notice_terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut notice_renderer = render::Renderer::default();
        notice_terminal
            .draw(|frame| notice_renderer.render(frame, &snapshot))
            .unwrap();
        let rendered = notice_terminal
            .backend()
            .buffer()
            .content()
            .chunks(width as usize)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            rendered.contains("/thinking default"),
            "{width}x{height}: {rendered}"
        );
    }

    adapter.inspector = Some(InspectorTarget::Session);
    adapter.inspector_scroll = 4;
    adapter.draw().unwrap();
    let snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
    terminal
        .draw(|frame| renderer.render(frame, &snapshot))
        .unwrap();
    let inspector: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(inspector.contains("Anthropic thinking"), "{inspector}");
    assert!(inspector.contains("enabled 4096"), "{inspector}");
    assert!(inspector.contains("reported not supported"), "{inspector}");

    adapter.inspector = None;
    adapter.input = Arc::new("/thinking".to_owned());
    adapter.input_cursor = adapter.input.len();
    assert!(matches!(
        adapter
            .key_action(KeyEvent::from(KeyCode::Enter), &mut runtime)
            .unwrap(),
        super::OwnerAction::Ignore
    ));
    let snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
    let mut budget_terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
    let mut budget_renderer = render::Renderer::default();
    budget_terminal
        .draw(|frame| budget_renderer.render(frame, &snapshot))
        .unwrap();
    let budget_screen: String = budget_terminal
        .backend()
        .buffer()
        .content()
        .chunks(80)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        budget_screen.contains("Current: enabled 4096"),
        "{budget_screen}"
    );
    assert!(
        budget_screen.contains("enabled 4096 · enabled (configured budget)"),
        "{budget_screen}"
    );
}

#[test]
fn anthropic_directory_refresh_updates_footer_confirmation_without_changing_saved_effort() {
    let directory = TestDirectory::new();
    let config = config_for(&directory);
    let base = config.provider_target();
    let target = ProviderTargetV1::new(
        ProviderKind::new("anthropic").unwrap(),
        base.endpoint().clone(),
        base.account_profile().clone(),
        ProviderApiSurfaceV1::new("messages", "fixture").unwrap(),
        ProviderModelIdentity::new("claude-fixture-current").unwrap(),
        base.transport_options_fingerprint().clone(),
    );
    let descriptor = SessionDescriptor::new(target, "{}")
        .unwrap()
        .with_reasoning_effort(Some("qa_next".to_owned()));
    let mut runtime = SessionRuntime::create(
        config.database_path(),
        config.workspace_root(),
        config.session_id().clone(),
        config.workspace_id().clone(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::Interactive,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();

    let mut adapter = super::tests::adapter(&[]);
    let mut disclosure = config.invocation_disclosure();
    disclosure.provider.kind = "anthropic".to_owned();
    disclosure.provider.api_surface = "messages".to_owned();
    adapter.disclosure = Arc::new(disclosure);
    adapter.view = Arc::new(runtime.product_view());
    adapter.initial_state(&runtime).unwrap();

    let render_footer = |adapter: &mut super::TuiAdapter| {
        adapter.draw().unwrap();
        let snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        let mut renderer = render::Renderer::default();
        terminal
            .draw(|frame| renderer.render(frame, &snapshot))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
    };

    let initial = render_footer(&mut adapter);
    assert!(initial.contains("qa_next?"), "{initial}");

    let positive_models = vec![AvailableModel {
        id: "claude-fixture-current".to_owned(),
        name: Some("Claude Fixture".to_owned()),
        context_tokens: None,
        input_tokens: None,
        output_tokens: None,
        effort_tokens: vec!["qa_next".to_owned(), "high".to_owned()],
        anthropic_thinking_adaptive: None,
        anthropic_thinking_enabled: None,
        anthropic_image_input_supported: None,
    }];
    runtime.observe_model_directory(positive_models.clone());
    adapter.models_loaded(&runtime, positive_models).unwrap();
    adapter.model_picker = None;
    let confirmed = render_footer(&mut adapter);
    assert!(confirmed.contains("qa_next"), "{confirmed}");
    assert!(!confirmed.contains("qa_next?"), "{confirmed}");
    assert_eq!(
        runtime
            .reasoning_effort()
            .unwrap()
            .map(|effort| effort.as_str().to_owned()),
        Some("qa_next".to_owned())
    );

    runtime.observe_model_directory(Vec::new());
    adapter.models_loaded(&runtime, Vec::new()).unwrap();
    let unconfirmed = render_footer(&mut adapter);
    assert!(unconfirmed.contains("qa_next?"), "{unconfirmed}");
    assert_eq!(
        runtime
            .reasoning_effort()
            .unwrap()
            .map(|effort| effort.as_str().to_owned()),
        Some("qa_next".to_owned())
    );
}

#[test]
fn model_discovery_cancel_keeps_the_composer_draft_intact() {
    let directory = TestDirectory::new();
    let config = config_for(&directory);
    let descriptor = SessionDescriptor::new(config.provider_target().clone(), "{}").unwrap();
    let mut runtime = SessionRuntime::create(
        config.database_path(),
        config.workspace_root(),
        config.session_id().clone(),
        config.workspace_id().clone(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::Interactive,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let mut adapter = super::tests::adapter(&[]);
    adapter.input = Arc::new("keep this while loading".to_owned());
    adapter.input_cursor = 5;
    adapter.attachments = vec![
        codepursuit_core::InputAttachmentPath::new("notes.md")
            .unwrap()
            .into(),
    ];
    adapter.models_loading().unwrap();
    assert!(adapter.model_discovery_loading);
    assert_eq!(
        adapter.notice.as_deref(),
        Some("Loading models… Esc/Ctrl+C cancels")
    );

    let action = adapter
        .key_action(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut runtime,
        )
        .unwrap();
    assert!(matches!(action, super::OwnerAction::CancelModelDiscovery));
    assert!(adapter.model_discovery_cancelled);
    assert_eq!(adapter.input.as_str(), "keep this while loading");
    assert_eq!(adapter.input_cursor, 5);
    assert_eq!(adapter.attachments[0].as_str(), "notes.md");

    adapter.models_finished().unwrap();
    assert!(!adapter.model_discovery_loading);
    assert!(!adapter.model_discovery_cancelled);
    assert!(adapter.model_picker.is_none());
    assert_eq!(adapter.input.as_str(), "keep this while loading");
    assert_eq!(adapter.attachments[0].as_str(), "notes.md");
}

#[test]
fn tui_allows_two_managed_edits_with_one_explicit_choice() {
    let directory = TestDirectory::new();
    let config = config_for(&directory);
    let session_id = config.session_id().clone();
    let descriptor = SessionDescriptor::new(
        config.provider_target().clone(),
        r#"{"mode":"tui-turn-edits"}"#,
    )
    .unwrap();
    let first = attempt(&session_id, 1);
    let second = attempt(&session_id, 2);
    let third = attempt(&session_id, 3);
    let mut second_edit = tool_exchange(
        &second,
        &ToolCallId::new("second-edit").unwrap(),
        WORKSPACE_WRITE_OPERATION,
        r#"{"schema_version":1,"path":"second.txt","content":"second\n"}"#,
    );
    second_edit.expected_request = FixtureProviderRequest::Continue {
        attempt_id: second.clone(),
    };
    let mut provider = FixtureProvider::new(vec![
        tool_exchange(
            &first,
            &ToolCallId::new("first-edit").unwrap(),
            WORKSPACE_WRITE_OPERATION,
            &serde_json::json!({
                "schema_version": 1,
                "path": "first.txt",
                "content": "first\n".repeat(100),
            })
            .to_string(),
        ),
        second_edit,
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: third.clone(),
            },
            &third,
            "two files created",
        ),
    ]);
    let mut runtime = SessionRuntime::create(
        config.database_path(),
        config.workspace_root(),
        session_id,
        config.workspace_id().clone(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::Interactive,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();

    let exit = run_tui_session(
        &mut runtime,
        &mut provider,
        &config.invocation_disclosure(),
        |mailbox, sender| {
            let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
            let mut renderer = render::Renderer::default();
            next_render(mailbox, &mut terminal, &mut renderer);
            send(sender, Event::Paste("create two files".to_owned()));
            key(sender, KeyCode::Enter, KeyModifiers::NONE);
            loop {
                let (snapshot, text) = next_render(mailbox, &mut terminal, &mut renderer);
                if snapshot_pending(&snapshot) {
                    if snapshot.approval_waiting {
                        assert!(text.contains("F2 review approval"), "{text}");
                        key(sender, KeyCode::F(2), KeyModifiers::NONE);
                        continue;
                    }
                    assert!(snapshot.can_allow_turn_edits);
                    assert!(!snapshot.turn_edits_allowed);
                    assert!(text.contains("A edits"), "{text}");
                    assert!(
                        text.contains(
                            "A allows workspace file creation, editing, deletion, and moves for this request"
                        ),
                        "{text}"
                    );
                    assert!(text.contains("Commands still need approval"), "{text}");
                    key(sender, KeyCode::Char('a'), KeyModifiers::NONE);
                    break;
                }
            }
            loop {
                let (snapshot, text) = next_render(mailbox, &mut terminal, &mut renderer);
                if snapshot.turn_edits_allowed {
                    assert!(text.contains("Edits allowed"), "{text}");
                }
                assert!(!snapshot_pending(&snapshot), "second edit asked again");
                if committed(&snapshot) {
                    assert!(!snapshot.turn_edits_allowed);
                    assert!(has_assistant(&snapshot, "two files created"));
                    key(sender, KeyCode::Char('q'), KeyModifiers::CONTROL);
                    break;
                }
            }
        },
    );
    assert_eq!(exit, RunExit::Success);
    assert_eq!(provider.transcript().len(), 3);
    assert_eq!(runtime.projection().managed_mutations().len(), 2);
    assert_eq!(
        fs::read(config.workspace_root().join("first.txt")).unwrap(),
        b"first\n".repeat(100)
    );
    assert_eq!(
        fs::read(config.workspace_root().join("second.txt")).unwrap(),
        b"second\n"
    );
}

#[test]
fn tui_executes_and_reopens_a_managed_write_scenario() {
    let directory = TestDirectory::new();
    let config = config_for(&directory);
    let database = config.database_path().to_owned();
    let workspace_root = config.workspace_root().to_owned();
    let session_id = config.session_id().clone();
    let workspace_id = config.workspace_id().clone();
    let descriptor = SessionDescriptor::new(
        config.provider_target().clone(),
        r#"{"mode":"tui-scenario"}"#,
    )
    .unwrap();
    let disclosure = config.invocation_disclosure();
    let first_attempt = attempt(&session_id, 1);
    let second_attempt = attempt(&session_id, 2);
    let third_attempt = attempt(&session_id, 3);
    let fourth_attempt = attempt(&session_id, 4);
    let write_call = ToolCallId::new("tui-managed-write").unwrap();
    let read_call = ToolCallId::new("tui-read-created").unwrap();
    let mut provider = FixtureProvider::new(vec![
        tool_exchange(
            &first_attempt,
            &write_call,
            WORKSPACE_WRITE_OPERATION,
            r#"{"schema_version":1,"path":"created.txt","content":"managed write\n"}"#,
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: second_attempt.clone(),
            },
            &second_attempt,
            "write complete",
        ),
        tool_exchange(
            &third_attempt,
            &read_call,
            WORKSPACE_READ_OPERATION,
            r#"{"schema_version":1,"path":"created.txt"}"#,
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: fourth_attempt.clone(),
            },
            &fourth_attempt,
            "read complete",
        ),
    ]);
    let mut runtime = SessionRuntime::create(
        &database,
        &workspace_root,
        session_id.clone(),
        workspace_id.clone(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::Interactive,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();

    assert_eq!(
        run_tui_session(&mut runtime, &mut provider, &disclosure, consume_first_run),
        RunExit::Success
    );
    assert_eq!(
        fs::read(workspace_root.join("created.txt")).unwrap(),
        b"managed write\n"
    );
    assert_eq!(provider.transcript().len(), 4);
    let mutation_id = runtime.projection().managed_mutations()[0]
        .mutation_id()
        .clone();
    assert_eq!(
        runtime.projection().managed_mutation_phase(&mutation_id),
        Some(codepursuit_core::ManagedMutationPhase::Finalized)
    );
    assert_eq!(
        runtime
            .projection()
            .current_turn()
            .and_then(|turn| turn.terminal()),
        Some(codepursuit_core::TurnTerminalState::Committed)
    );
    drop(runtime);

    let mut reopened = SessionRuntime::open(
        &database,
        &workspace_root,
        session_id,
        workspace_id,
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::Interactive,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let mut empty_provider = FixtureProvider::new(Vec::new());
    assert_eq!(
        run_tui_session(
            &mut reopened,
            &mut empty_provider,
            &disclosure,
            consume_reopened,
        ),
        RunExit::Success
    );
    assert_eq!(
        reopened.projection().managed_mutation_phase(&mutation_id),
        Some(codepursuit_core::ManagedMutationPhase::Finalized)
    );
}

#[test]
fn changes_switch_between_git_diff_and_session_managed_history_for_selected_path() {
    let directory = TestDirectory::new();
    let config = config_for(&directory);
    let workspace_root = config.workspace_root().to_owned();
    let session_id = config.session_id().clone();
    let descriptor = SessionDescriptor::new(
        config.provider_target().clone(),
        r#"{"mode":"tui-managed-history"}"#,
    )
    .unwrap();

    fs::write(workspace_root.join("baseline.txt"), "committed baseline\n").unwrap();
    fs::write(workspace_root.join("dirty-baseline.txt"), "user change\n").unwrap();
    let git = |arguments: &[&str]| {
        let output = Command::new("/usr/bin/git")
            .current_dir(&workspace_root)
            .args(arguments)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            arguments,
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&["add", "baseline.txt"]);
    git(&[
        "-c",
        "user.name=CodePursuit test",
        "-c",
        "user.email=codepursuit-test@example.invalid",
        "commit",
        "-qm",
        "baseline",
    ]);

    let first_attempt = attempt(&session_id, 1);
    let second_attempt = attempt(&session_id, 2);
    let third_attempt = attempt(&session_id, 3);
    let write_call = ToolCallId::new("history-write").unwrap();
    let patch_call = ToolCallId::new("history-patch").unwrap();
    let mut patch = tool_exchange(
        &second_attempt,
        &patch_call,
        WORKSPACE_PATCH_OPERATION,
        r#"{"schema_version":1,"path":"tracked.txt","edits":[{"old_text":"managed first","new_text":"managed second"}]}"#,
    );
    patch.expected_request = FixtureProviderRequest::Continue {
        attempt_id: second_attempt.clone(),
    };
    let mut provider = FixtureProvider::new(vec![
        tool_exchange(
            &first_attempt,
            &write_call,
            WORKSPACE_WRITE_OPERATION,
            r#"{"schema_version":1,"path":"tracked.txt","content":"managed first\n"}"#,
        ),
        patch,
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: third_attempt.clone(),
            },
            &third_attempt,
            "managed edits ready",
        ),
    ]);
    let mut runtime = SessionRuntime::create(
        config.database_path(),
        &workspace_root,
        session_id.clone(),
        config.workspace_id().clone(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::Interactive,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let disclosure = config.invocation_disclosure();
    let external_workspace_root = workspace_root.clone();

    let edit_exit = run_tui_session(
        &mut runtime,
        &mut provider,
        &disclosure,
        move |mailbox, sender| {
            let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
            let mut renderer = render::Renderer::default();
            next_render(mailbox, &mut terminal, &mut renderer);
            send(sender, Event::Paste("edit tracked.txt".to_owned()));
            loop {
                let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                if snapshot.input.as_str() == "edit tracked.txt" {
                    break;
                }
            }
            key(sender, KeyCode::Enter, KeyModifiers::NONE);
            loop {
                let (snapshot, text) = next_render(mailbox, &mut terminal, &mut renderer);
                if snapshot_pending(&snapshot) {
                    if snapshot.approval_waiting {
                        assert!(text.contains("F2 review approval"), "{text}");
                        key(sender, KeyCode::F(2), KeyModifiers::NONE);
                        continue;
                    }
                    assert!(text.contains("Approval required"), "{text}");
                    key(sender, KeyCode::Char('a'), KeyModifiers::NONE);
                    continue;
                }
                if committed(&snapshot) {
                    assert!(has_assistant(&snapshot, "managed edits ready"));
                    break;
                }
            }
            key(sender, KeyCode::Char('q'), KeyModifiers::CONTROL);
        },
    );
    assert_eq!(edit_exit, RunExit::Success);
    assert_eq!(provider.transcript().len(), 3);

    let tracked_path = codepursuit_core::WorkspaceRelativePathV1::new("tracked.txt").unwrap();
    let workspace = codepursuit_platform::ManagedWorkspace::open(
        &workspace_root,
        config.workspace_id().clone(),
    )
    .unwrap();
    let read_version = workspace
        .read_file_metadata(&tracked_path)
        .unwrap()
        .read_version()
        .to_owned();
    drop(workspace);

    let move_attempt = attempt(&session_id, 4);
    let final_attempt = attempt(&session_id, 5);
    let move_call = ToolCallId::new("history-move").unwrap();
    let mut move_provider = FixtureProvider::new(vec![
        tool_exchange(
            &move_attempt,
            &move_call,
            WORKSPACE_MOVE_OPERATION,
            &serde_json::json!({
                "schema_version": 1,
                "source": "tracked.txt",
                "destination": "moved.txt",
                "read_version": read_version,
            })
            .to_string(),
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: final_attempt.clone(),
            },
            &final_attempt,
            "managed history ready",
        ),
    ]);

    let exit = run_tui_session(
        &mut runtime,
        &mut move_provider,
        &disclosure,
        move |mailbox, sender| {
            let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
            let mut renderer = render::Renderer::default();
            let (before_move, _) = next_render(mailbox, &mut terminal, &mut renderer);
            let previous_turn = before_move
                .view
                .runtime
                .turn
                .as_ref()
                .map(|turn| turn.turn_id.clone());
            send(sender, Event::Paste("move tracked.txt".to_owned()));
            loop {
                let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                if snapshot.input.as_str() == "move tracked.txt" {
                    break;
                }
            }
            key(sender, KeyCode::Enter, KeyModifiers::NONE);
            loop {
                let (snapshot, text) = next_render(mailbox, &mut terminal, &mut renderer);
                if snapshot_pending(&snapshot) {
                    if snapshot.approval_waiting {
                        assert!(text.contains("F2 review approval"), "{text}");
                        key(sender, KeyCode::F(2), KeyModifiers::NONE);
                        continue;
                    }
                    assert!(text.contains("Approval required"), "{text}");
                    key(sender, KeyCode::Char('a'), KeyModifiers::NONE);
                    continue;
                }
                if committed(&snapshot)
                    && snapshot
                        .view
                        .runtime
                        .turn
                        .as_ref()
                        .is_some_and(|turn| Some(&turn.turn_id) != previous_turn.as_ref())
                {
                    assert!(has_assistant(&snapshot, "managed history ready"));
                    break;
                }
            }

            // These edits happen outside CodePursuit after the durable managed records settle.
            fs::write(
                external_workspace_root.join("tracked.txt"),
                "external after\n",
            )
            .unwrap();
            fs::write(
                external_workspace_root.join("external-only.txt"),
                "outside only\n",
            )
            .unwrap();

            send(sender, Event::Paste("/changes".to_owned()));
            loop {
                let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                if snapshot.input.as_str() == "/changes" {
                    break;
                }
            }
            key(sender, KeyCode::Enter, KeyModifiers::NONE);
            loop {
                let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
                if let Some(changes) = snapshot.changes.as_ref() {
                    assert!(
                        changes.error.is_none(),
                        "Git listing failed: {:?}",
                        changes.error
                    );
                    if changes.listing.is_some() {
                        break;
                    }
                }
            }
            let select_path = |sender: &SyncSender<OwnerEvent<TuiInput>>,
                               mailbox: &RenderMailbox,
                               terminal: &mut Terminal<TestBackend>,
                               renderer: &mut render::Renderer,
                               path: &str| {
                key(sender, KeyCode::Char('/'), KeyModifiers::NONE);
                key(sender, KeyCode::Char('u'), KeyModifiers::CONTROL);
                send(sender, Event::Paste(path.to_owned()));
                loop {
                    let (snapshot, _) = next_render(mailbox, terminal, renderer);
                    if snapshot
                        .changes
                        .as_ref()
                        .is_some_and(|changes| changes.query == path)
                    {
                        break;
                    }
                }
                key(sender, KeyCode::Enter, KeyModifiers::NONE);
                loop {
                    let (snapshot, _) = next_render(mailbox, terminal, renderer);
                    if let Some(changes) = snapshot.changes.as_ref()
                        && !changes.loading
                        && changes.patch.is_some()
                        && changes.listing.as_ref().and_then(|listing| {
                            changes
                                .matching_files
                                .get(changes.selected)
                                .map(|index| listing.files[*index].path.as_str())
                        }) == Some(path)
                    {
                        break snapshot;
                    }
                    if let Some(changes) = snapshot.changes.as_ref()
                        && !changes.loading
                        && let Some(error) = &changes.error
                    {
                        panic!("Git patch failed: {error}");
                    }
                }
            };
            let wait_for_changes_mode = |mailbox: &RenderMailbox,
                                         terminal: &mut Terminal<TestBackend>,
                                         renderer: &mut render::Renderer,
                                         expected: bool| {
                loop {
                    let (snapshot, _) = next_render(mailbox, terminal, renderer);
                    if snapshot
                        .changes
                        .as_ref()
                        .is_some_and(|changes| changes.managed_mode == expected)
                    {
                        break snapshot;
                    }
                }
            };

            let git_snapshot =
                select_path(sender, mailbox, &mut terminal, &mut renderer, "tracked.txt");
            let git_changes = git_snapshot.changes.unwrap();
            assert_eq!(git_changes.scope, crate::ChangeScope::Worktree);
            assert!(!git_changes.managed_mode);
            let git_patch = git_changes.patch.unwrap().text.clone();
            assert!(git_patch.contains("external after"), "{git_patch}");
            assert!(!git_patch.contains("managed first"), "{git_patch}");
            assert!(!git_patch.contains("managed second"), "{git_patch}");

            key(sender, KeyCode::Char('m'), KeyModifiers::NONE);
            let history_snapshot =
                wait_for_changes_mode(mailbox, &mut terminal, &mut renderer, true);
            let history = history_snapshot.changes.unwrap();
            assert_eq!(history.scope, crate::ChangeScope::Worktree);
            assert!(history.managed_mode);
            let history_text = history.patch.unwrap().text.clone();
            assert!(
                history_text.contains("not the current Workspace"),
                "{history_text}"
            );
            assert!(history_text.contains("Record 1/3"), "{history_text}");
            assert!(history_text.contains("Record 2/3"), "{history_text}");
            assert!(history_text.contains("Record 3/3"), "{history_text}");
            assert!(history_text.contains("managed first"), "{history_text}");
            assert!(history_text.contains("managed second"), "{history_text}");
            assert!(
                history_text.contains("move tracked.txt → moved.txt"),
                "{history_text}"
            );
            assert!(!history_text.contains("external after"), "{history_text}");

            key(sender, KeyCode::Char('m'), KeyModifiers::NONE);
            let back_to_git = wait_for_changes_mode(mailbox, &mut terminal, &mut renderer, false);
            let back = back_to_git.changes.unwrap();
            assert!(!back.managed_mode);
            assert_eq!(back.scope, crate::ChangeScope::Worktree);
            assert_eq!(back.patch.unwrap().text, git_patch);

            let move_git = select_path(sender, mailbox, &mut terminal, &mut renderer, "moved.txt");
            let move_git = move_git.changes.unwrap();
            assert!(!move_git.managed_mode);
            assert!(move_git.patch.unwrap().text.contains("managed second"));
            key(sender, KeyCode::Char('m'), KeyModifiers::NONE);
            let move_history = wait_for_changes_mode(mailbox, &mut terminal, &mut renderer, true);
            let move_history = move_history.changes.unwrap();
            let move_history_text = move_history.patch.unwrap().text.clone();
            assert!(move_history.managed_mode);
            assert!(
                move_history_text.contains("Record 1/1"),
                "{move_history_text}"
            );
            assert!(
                move_history_text.contains("move tracked.txt → moved.txt"),
                "{move_history_text}"
            );
            assert!(
                !move_history_text.contains("managed first"),
                "{move_history_text}"
            );

            let outside_git = select_path(
                sender,
                mailbox,
                &mut terminal,
                &mut renderer,
                "external-only.txt",
            );
            assert!(
                outside_git
                    .changes
                    .as_ref()
                    .unwrap()
                    .patch
                    .as_ref()
                    .unwrap()
                    .text
                    .contains("outside only")
            );
            key(sender, KeyCode::Char('m'), KeyModifiers::NONE);
            let no_history = wait_for_changes_mode(mailbox, &mut terminal, &mut renderer, true);
            let no_history = no_history.changes.unwrap();
            let no_history_text = no_history.patch.unwrap().text.clone();
            assert!(
                no_history_text.contains("No recorded managed mutation"),
                "{no_history_text}"
            );
            assert!(
                !no_history_text.contains("outside only"),
                "{no_history_text}"
            );

            key(sender, KeyCode::Char('q'), KeyModifiers::NONE);
            key(sender, KeyCode::Char('q'), KeyModifiers::CONTROL);
        },
    );
    assert_eq!(exit, RunExit::Success);
    assert_eq!(move_provider.transcript().len(), 2);
    assert_eq!(runtime.projection().managed_mutations().len(), 3);
    assert_eq!(
        fs::read(workspace_root.join("tracked.txt")).unwrap(),
        b"external after\n"
    );
    assert_eq!(
        fs::read(workspace_root.join("moved.txt")).unwrap(),
        b"managed second\n"
    );
}

#[test]
fn linked_workspace_changes_load_git_patch_from_selected_root() {
    let directory = TestDirectory::new();
    let primary_root = directory.path().join("primary");
    let linked_root = directory.path().join("billing");
    fs::create_dir(&primary_root).unwrap();
    fs::create_dir(&linked_root).unwrap();
    let init_repo = |root: &Path, initial: &str, changed: &str| {
        fs::write(root.join("README.md"), initial).unwrap();
        let git = |arguments: &[&str]| {
            let output = Command::new("/usr/bin/git")
                .current_dir(root)
                .args(arguments)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {:?} failed: {}",
                arguments,
                String::from_utf8_lossy(&output.stderr)
            );
        };
        fs::write(root.join("second.txt"), "second base\n").unwrap();
        git(&["init", "-q"]);
        git(&["add", "README.md", "second.txt"]);
        git(&[
            "-c",
            "user.name=CodePursuit test",
            "-c",
            "user.email=codepursuit-test@example.invalid",
            "commit",
            "-qm",
            "baseline",
        ]);
        fs::write(root.join("second.txt"), format!("second {changed}")).unwrap();
        fs::write(root.join("README.md"), changed).unwrap();
    };
    init_repo(&primary_root, "PRIMARY_BASE\n", "PRIMARY_WORKTREE\n");
    init_repo(&linked_root, "BILLING_BASE\n", "BILLING_WORKTREE\n");

    let config_text = serde_json::json!({
        "schema_version": 2,
        "database_path": directory.path().join("runtime.db"),
        "workspace_root": primary_root,
        "workspace_id": "tui-patch-primary",
        "linked_workspace": {"workspace_id": "billing", "root": linked_root},
        "session_id": "tui-linked-root-patch",
        "provider": {
            "kind": "custom",
            "api_surface": "chat_completions",
            "origin": "http://127.0.0.1:11434",
            "base_path": "/v1",
            "destination_fingerprint": "tui-linked-root-patch-v1",
            "account_profile": null,
            "api_revision": "fixture",
            "model": "fixture-model",
            "transport_options_fingerprint": "tui-linked-root-patch-transport-v1"
        },
        "builtin_policy": "coding",
        "approval_policy": "interactive",
        "instruction_policy": "disabled",
        "egress": {"expires_at_unix_ms": 4102444800000u64}
    })
    .to_string();
    let config = ProductConfig::from_json(&config_text).unwrap();
    let disclosure = config.invocation_disclosure();
    let mut product = Product::open_or_create(
        config,
        codepursuit_platform::ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let mut provider = FixtureProvider::new(Vec::new());
    let (runtime, _, _) = product.parts_mut();

    let exit = run_tui_session(runtime, &mut provider, &disclosure, |mailbox, sender| {
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        let mut renderer = render::Renderer::default();
        next_render(mailbox, &mut terminal, &mut renderer);
        send(
            sender,
            Event::Paste("/changes --workspace billing".to_owned()),
        );
        loop {
            let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
            if snapshot.input.as_str() == "/changes --workspace billing" {
                break;
            }
        }
        key(sender, KeyCode::Enter, KeyModifiers::NONE);
        let mut wait_patch = |query: &str| loop {
            let (snapshot, _) = next_render(mailbox, &mut terminal, &mut renderer);
            let Some(changes) = snapshot.changes.as_ref() else {
                continue;
            };
            if let Some(error) = &changes.error {
                panic!("linked Git patch failed: {error}");
            }
            if changes.query == query
                && changes.selected == 0
                && let Some(patch) = changes.patch.as_ref()
            {
                let expected = if query.is_empty() {
                    "+BILLING_WORKTREE"
                } else {
                    "+second BILLING_WORKTREE"
                };
                assert!(patch.text.contains(expected), "{}", patch.text);
                assert!(!patch.text.contains("PRIMARY_WORKTREE"), "{}", patch.text);
                break (changes.patch_scroll, patch.text.clone());
            }
        };
        wait_patch("");
        key(sender, KeyCode::Char('/'), KeyModifiers::NONE);
        key(sender, KeyCode::Char('s'), KeyModifiers::NONE);
        let typed = wait_patch("s");
        key(sender, KeyCode::Esc, KeyModifiers::NONE);
        key(sender, KeyCode::Up, KeyModifiers::NONE);
        wait_patch("");
        key(sender, KeyCode::Char('/'), KeyModifiers::NONE);
        send(sender, Event::Paste("s".to_owned()));
        assert_eq!(typed, wait_patch("s"));
        key(sender, KeyCode::Char('q'), KeyModifiers::CONTROL);
    });
    assert_eq!(exit, RunExit::Success);
}

#[test]
fn tui_continues_after_unknown_provider_response_without_replaying_managed_write() {
    let directory = TestDirectory::new();
    let config = config_for(&directory);
    let session_id = config.session_id().clone();
    let descriptor = SessionDescriptor::new(
        config.provider_target().clone(),
        r#"{"mode":"tui-provider-failure-continuation"}"#,
    )
    .unwrap();
    let first_attempt = attempt(&session_id, 1);
    let failed_attempt = attempt(&session_id, 2);
    let follow_up_attempt = attempt(&session_id, 3);
    let follow_up_continuation = attempt(&session_id, 4);
    let queued_attempt = attempt(&session_id, 5);
    let write_call = ToolCallId::new("tui-provider-failure-write").unwrap();
    let read_call = ToolCallId::new("tui-provider-failure-read").unwrap();
    let (release_sender, release_receiver) = mpsc::channel();
    let provider = FixtureProvider::new(vec![
        tool_exchange(
            &first_attempt,
            &write_call,
            WORKSPACE_WRITE_OPERATION,
            r#"{"schema_version":1,"path":"created.txt","content":"managed write\n"}"#,
        ),
        FixtureProviderExchange {
            expected_request: FixtureProviderRequest::Continue {
                attempt_id: failed_attempt.clone(),
            },
            events: vec![
                FixtureProviderEvent::AssistantItemStarted {
                    attempt_id: failed_attempt.clone(),
                    assistant_item_id: AssistantItemId::new("unfinished-reply").unwrap(),
                },
                FixtureProviderEvent::AssistantTextDelta {
                    attempt_id: failed_attempt.clone(),
                    assistant_item_id: AssistantItemId::new("unfinished-reply").unwrap(),
                    fragment: "partial reply before disconnect".to_owned(),
                },
                FixtureProviderEvent::TransportEnded {
                    attempt_id: failed_attempt.clone(),
                },
                FixtureProviderEvent::Terminal {
                    attempt_id: failed_attempt.clone(),
                    terminal: codepursuit_core::ProviderTerminal::unknown_lifecycle(
                        "Provider response exceeds its byte bound",
                    )
                    .unwrap(),
                },
            ],
        },
        tool_exchange(
            &follow_up_attempt,
            &read_call,
            WORKSPACE_READ_OPERATION,
            r#"{"schema_version":1,"path":"created.txt"}"#,
        ),
        final_exchange(
            FixtureProviderRequest::Continue {
                attempt_id: follow_up_continuation.clone(),
            },
            &follow_up_continuation,
            "follow-up complete",
        ),
        final_exchange(
            FixtureProviderRequest::Start {
                attempt_id: queued_attempt.clone(),
            },
            &queued_attempt,
            "queued follow-up complete",
        ),
    ]);
    let mut provider = GatedFixtureProvider {
        inner: provider,
        blocked_attempt: failed_attempt.clone(),
        release: Some(release_receiver),
    };
    let mut runtime = SessionRuntime::create(
        config.database_path(),
        config.workspace_root(),
        session_id,
        config.workspace_id().clone(),
        &descriptor,
        BuiltinToolPolicy::Coding,
        SessionApproval::Interactive,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    fs::write(
        config.workspace_root().join("queued.txt"),
        "queued attachment\n",
    )
    .unwrap();

    assert_eq!(
        run_tui_session(
            &mut runtime,
            &mut provider,
            &config.invocation_disclosure(),
            move |mailbox, sender| {
                consume_failed_provider_follow_up(mailbox, sender, &release_sender)
            },
        ),
        RunExit::Success
    );
    assert_eq!(
        provider.inner.transcript(),
        &[
            FixtureProviderRequest::Start {
                attempt_id: first_attempt,
            },
            FixtureProviderRequest::Continue {
                attempt_id: failed_attempt,
            },
            FixtureProviderRequest::Start {
                attempt_id: follow_up_attempt,
            },
            FixtureProviderRequest::Continue {
                attempt_id: follow_up_continuation,
            },
            FixtureProviderRequest::Start {
                attempt_id: queued_attempt,
            },
        ]
    );
    assert_eq!(
        fs::read(config.workspace_root().join("created.txt")).unwrap(),
        b"managed write\n"
    );
    assert_eq!(
        runtime
            .projection()
            .current_turn()
            .and_then(|turn| turn.terminal()),
        Some(codepursuit_core::TurnTerminalState::Committed)
    );
    let view = runtime.product_view();
    assert_eq!(
        view.items
            .iter()
            .filter(|item| matches!(
                &item.content,
                ProductViewContent::Tool(tool)
                    if tool.operation == codepursuit_core::MANAGED_MUTATION_OPERATION_NAME_V1
            ))
            .count(),
        1
    );
    assert!(view.items.iter().any(|item| {
        matches!(
            &item.content,
            ProductViewContent::Assistant { text, .. } if text == "follow-up complete"
        )
    }));
    assert!(view.items.iter().any(|item| {
        matches!(
            &item.content,
            ProductViewContent::User {
                text,
                attachments,
                ..
            } if text == "queued follow-up"
                && attachments.iter().any(|attachment| attachment.path == "queued.txt")
        )
    }));
}
