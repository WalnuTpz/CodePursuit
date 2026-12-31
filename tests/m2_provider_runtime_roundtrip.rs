use codepursuit::{
    BuiltinToolPolicy, CancellableProviderPort, CliOptions, Product, ProductConfig, ProductView,
    ProductViewContent, RunExit, SessionApproval, SessionRuntime, WorkspaceInstructionPolicy,
    serve_cli,
};
use codepursuit_core::{
    AccountProfileIdentity, AuthorizationDecision, ContextCompiler, ContextFragmentContent,
    EffectExecutor, EffectRecovery, FinalizedToolCall, PlannedEffect, ProviderApiSurfaceV1,
    ProviderCancellationOutcome, ProviderEndpointV1, ProviderKind, ProviderModelIdentity,
    ProviderPort, ProviderRequest, ProviderTargetV1, ProviderTransportOptionsFingerprint,
    ReducerEvent, RuntimeDriver, RuntimePortError, RuntimeProgress, RuntimeStep,
    SemanticLedgerEntry, SessionState, ToolIntent, ToolPlanner, ToolPrincipal, ToolPrincipalKind,
    TurnTerminalState,
};
use codepursuit_platform::ProcessCancellation;
use codepursuit_protocol::{
    ApprovalDecision, CanonicalToolOutcome, CommandId, EffectId, EffectOutcome, ModelAttemptId,
    SessionId, ToolNotExecutedReason, ToolResultContent, TurnId, WorkspaceId,
};
use codepursuit_providers::{
    AnthropicMessagesAdapter, ChatCompletionsAdapter, ChatCompletionsDialect,
    GeminiGenerateContentAdapter, NativeProviderAdapter, NativeTransportEnd,
    OpenAiResponsesAdapter,
};
use codepursuit_storage::{SessionDescriptor, SessionGoalStore, SqliteRuntimeJournal};
use codepursuit_testkit::{
    DeterministicIds, FakeEffectExecutor, FakeEffectStep, FakeToolPlanner, RecordingAuthorizer,
    ScriptedApproval,
};
use serde_json::{Value, json};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(case: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-m2-provider-{case}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

const HISTORY_IMAGE_FIRST_PROMPT: &str =
    "Remember the attached image as the original design reference.";
const HISTORY_IMAGE_SECOND_PROMPT: &str = "Keep the later layout simple.";
const HISTORY_IMAGE_FOLLOWUP_PROMPT: &str =
    "Find the earlier reference image in our history and inspect it.";
const HISTORY_IMAGE_SUMMARY: &str =
    "The earlier design reference and the later simple layout were discussed.";
const HISTORY_IMAGE_LIST_CALL: &str = "history-image-list-call";
const HISTORY_IMAGE_READ_CALL: &str = "history-image-read-call";
const HISTORY_IMAGE_PIXEL_CALL: &str = "history-image-pixel-call";

fn history_image_text_response(ordinal: usize, text: &str) -> Vec<u8> {
    let response_id = format!("history-image-response-{ordinal}");
    let item_id = format!("history-image-message-{ordinal}");
    let completed = json!({"id":item_id,"type":"message","role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":text,"annotations":[]}]});
    openai_sse(vec![
        json!({"type":"response.created","response":{"id":response_id,"object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":item_id,"type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.content_part.added","item_id":item_id,"output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        json!({"type":"response.output_text.delta","item_id":item_id,"output_index":0,"content_index":0,"delta":text}),
        json!({"type":"response.output_text.done","item_id":item_id,"output_index":0,"content_index":0,"text":text}),
        json!({"type":"response.content_part.done","item_id":item_id,"output_index":0,"content_index":0,"part":{"type":"output_text","text":text,"annotations":[]}}),
        json!({"type":"response.output_item.done","output_index":0,"item":completed}),
        json!({"type":"response.completed","response":{"id":response_id,"object":"response","status":"completed","output":[completed],"usage":{"input_tokens":10,"output_tokens":3,"total_tokens":13}}}),
    ]).into_bytes()
}

fn history_image_tool_response(
    ordinal: usize,
    name: &str,
    call_id: &str,
    arguments: Value,
) -> Vec<u8> {
    let response_id = format!("history-image-response-{ordinal}");
    let item_id = format!("history-image-item-{ordinal}");
    let arguments = arguments.to_string();
    let completed = json!({"id":item_id,"type":"function_call","call_id":call_id,
        "name":name,"arguments":arguments,"status":"completed"});
    openai_sse(vec![
        json!({"type":"response.created","response":{"id":response_id,"object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":item_id,"type":"function_call","call_id":call_id,"name":name,"arguments":"","status":"in_progress"}}),
        json!({"type":"response.function_call_arguments.delta","item_id":item_id,"output_index":0,"delta":arguments}),
        json!({"type":"response.function_call_arguments.done","item_id":item_id,"output_index":0,"name":name,"arguments":arguments}),
        json!({"type":"response.output_item.done","output_index":0,"item":completed}),
        json!({"type":"response.completed","response":{"id":response_id,"object":"response","status":"completed","output":[completed],"usage":{"input_tokens":10,"output_tokens":3,"total_tokens":13}}}),
    ]).into_bytes()
}

fn history_image_advertised_tool<'a>(body: &'a Value, name: &str) -> &'a Value {
    body["tools"]
        .as_array()
        .expect("the Owner advertised a tool directory")
        .iter()
        .find(|tool| tool["name"] == name)
        .unwrap_or_else(|| panic!("the actual encoded directory does not advertise {name}"))
}

fn history_image_tool_result(body: &Value, call_id: &str) -> Value {
    let output = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == call_id)
        .unwrap_or_else(|| panic!("encoded request has no output for {call_id}"));
    let output = &output["output"];
    let text = output
        .as_str()
        .or_else(|| {
            output.as_array().and_then(|parts| {
                parts
                    .iter()
                    .find(|part| part["type"] == "input_text")
                    .and_then(|part| part["text"].as_str())
            })
        })
        .expect("function output contains the canonical outcome text");
    let outcome: CanonicalToolOutcome = serde_json::from_str(text).unwrap();
    let CanonicalToolOutcome::Effect(effect) = outcome else {
        panic!("history must settle one observed effect");
    };
    assert_eq!(effect.outcome, EffectOutcome::Applied);
    let result = effect.result.expect("history effect has a result");
    serde_json::from_str(result.content().as_str()).unwrap()
}

fn history_image_wire_images(body: &Value) -> Vec<(String, Option<String>, Vec<u8>)> {
    use base64::Engine as _;

    let mut images = Vec::new();
    for item in body["input"].as_array().unwrap() {
        let (owner, call_id, parts) = if item["role"] == "user" {
            ("user", None, item["content"].as_array())
        } else if item["type"] == "function_call_output" {
            (
                "function_call_output",
                item["call_id"].as_str().map(str::to_owned),
                item["output"].as_array(),
            )
        } else {
            continue;
        };
        for part in parts
            .into_iter()
            .flatten()
            .filter(|part| part["type"] == "input_image")
        {
            let encoded = part["image_url"]
                .as_str()
                .unwrap()
                .strip_prefix("data:image/png;base64,")
                .expect("fixture image is PNG");
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .unwrap();
            images.push((owner.to_owned(), call_id.clone(), bytes));
        }
    }
    images
}

struct HistoryImageNativeProvider {
    adapter: Box<dyn NativeProviderAdapter>,
    target: ProviderTargetV1,
    requests: Vec<Value>,
}

impl HistoryImageNativeProvider {
    fn new(target: ProviderTargetV1) -> Self {
        Self {
            adapter: Box::new(OpenAiResponsesAdapter::new(target.clone()).unwrap()),
            target,
            requests: Vec::new(),
        }
    }
}

impl ProviderPort for HistoryImageNativeProvider {
    fn send(
        &mut self,
        request: ProviderRequest,
    ) -> Result<Vec<codepursuit_core::ProviderEvent>, RuntimePortError> {
        let ordinal = self.requests.len();
        let encoded = self
            .adapter
            .encode_request(&request, None)
            .map_err(|error| RuntimePortError::new(error.to_string()))?;
        let body: Value = serde_json::from_slice(encoded.test_body())
            .map_err(|error| RuntimePortError::new(error.to_string()))?;
        self.requests.push(
            json!({"ordinal":ordinal,"attempt_id":request.attempt_id().as_str(),"body":body}),
        );
        let response = match ordinal {
            0 => history_image_text_response(ordinal, "The original reference was received."),
            1 => history_image_text_response(ordinal, "The later layout is noted."),
            2 => history_image_text_response(ordinal, HISTORY_IMAGE_SUMMARY),
            3 => {
                let tool = history_image_advertised_tool(&body, "history.list");
                history_image_tool_response(
                    ordinal,
                    tool["name"].as_str().unwrap(),
                    HISTORY_IMAGE_LIST_CALL,
                    json!({"kind":"user","limit":20}),
                )
            }
            4 => {
                let listing = history_image_tool_result(&body, HISTORY_IMAGE_LIST_CALL);
                let source = listing["entries"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|entry| entry["preview"] == HISTORY_IMAGE_FIRST_PROMPT)
                    .expect("the actual history.list output contains the original User source");
                let tool = history_image_advertised_tool(&body, "history.read");
                history_image_tool_response(
                    ordinal,
                    tool["name"].as_str().unwrap(),
                    HISTORY_IMAGE_READ_CALL,
                    json!({"ledger_index":source["ledger_index"],"source_id":source["source_id"]}),
                )
            }
            5 => {
                let page = history_image_tool_result(&body, HISTORY_IMAGE_READ_CALL);
                assert_eq!(page["eof"], true);
                let record: Value = serde_json::from_str(page["text"].as_str().unwrap()).unwrap();
                let attachment_index = record["attachments"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .position(|attachment| {
                        attachment["path"] == "input.png"
                            && attachment["blob"]["media_type"] == "image/png"
                    })
                    .expect("the actual history.read output selects the original image");
                let tool = history_image_advertised_tool(&body, "history.image.read");
                history_image_tool_response(
                    ordinal,
                    tool["name"].as_str().unwrap(),
                    HISTORY_IMAGE_PIXEL_CALL,
                    json!({"ledger_index":page["source"]["ledger_index"],"source_id":page["source"]["source_id"],"attachment_index":attachment_index}),
                )
            }
            6 => {
                let metadata = history_image_tool_result(&body, HISTORY_IMAGE_PIXEL_CALL);
                assert_eq!(metadata["attachment"]["blob"]["media_type"], "image/png");
                history_image_text_response(ordinal, "The historical image was received.")
            }
            _ => {
                return Err(RuntimePortError::new(
                    "history image fixture exhausted its seven exchanges",
                ));
            }
        };
        Ok(self.adapter.normalize_for_encoded_request(
            &request,
            &encoded,
            &self.target,
            request.attempt_id(),
            &[response],
            NativeTransportEnd::CleanEof,
        ))
    }

    fn cancel(
        &mut self,
        _: &ModelAttemptId,
    ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
        Ok(ProviderCancellationOutcome::LocalTransportAborted)
    }
}

impl CancellableProviderPort for HistoryImageNativeProvider {
    type Cancellation = ProcessCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        ProcessCancellation::default()
    }

    fn context_budget_consumer(
        &self,
        limits: Option<codepursuit_core::ModelContextLimits>,
    ) -> Result<Option<std::sync::Arc<dyn codepursuit_core::ContextBudgetConsumer>>, RuntimePortError>
    {
        self.adapter
            .context_budget_consumer(None, limits)
            .map(Some)
            .map_err(|error| RuntimePortError::new(error.to_string()))
    }

    fn set_tool_directory(
        &mut self,
        tools: Vec<codepursuit_providers::ProviderToolDefinition>,
    ) -> Result<(), RuntimePortError> {
        self.adapter
            .set_tool_directory(tools)
            .map_err(|error| RuntimePortError::new(error.to_string()))
    }
}

fn history_image_cli(
    runtime: &mut SessionRuntime,
    provider: &mut HistoryImageNativeProvider,
    stage: &str,
    prompt: Option<&str>,
    attachments: Vec<codepursuit_core::InputAttachmentPath>,
    input: &[u8],
    console: &mut String,
) {
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        runtime,
        provider,
        Cursor::new(input.to_vec()),
        &mut output,
        &mut diagnostics,
        CliOptions {
            prompt: prompt.map(str::to_owned),
            attachments,
            interactive: prompt.is_none(),
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: false,
            local_config_display: None,
        },
    )
    .unwrap();
    console.push_str(&format!(
        "[{stage}]\n{}{}\n",
        String::from_utf8_lossy(&output),
        String::from_utf8_lossy(&diagnostics)
    ));
    assert_eq!(exit, RunExit::Success, "{stage}: {console}");
}

#[test]
fn history_image_read_roundtrips_original_pixels_after_compaction() {
    use codepursuit_core::TurnInputSource;
    use sha2::{Digest, Sha256};

    const TEST: &str = "history_image_read_roundtrips_original_pixels_after_compaction";
    const CHILD_ENV: &str = "CODEPURSUIT_HISTORY_IMAGE_CHILD";
    const CREDENTIAL_ENV: &str = "CODEPURSUIT_HISTORY_IMAGE_CREDENTIAL";
    const ARTIFACT_ENV: &str = "CODEPURSUIT_HISTORY_IMAGE_ARTIFACT_DIR";
    const PNG: &[u8] = b"\x89\x50\x4e\x47\x0d\x0a\x1a\x0a\x00\x00\x00\x0d\x49\x48\x44\x52\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00\x90\x77\x53\xde\x00\x00\x00\x0c\x49\x44\x41\x54\x78\x9c\x63\xf8\xff\xff\x3f\x00\x05\xfe\x02\xfe\x0d\xef\x46\xb8\x00\x00\x00\x00\x49\x45\x4e\x44\xae\x42\x60\x82";

    if std::env::var_os(CHILD_ENV).is_none() {
        let artifact_root = std::env::var_os(ARTIFACT_ENV);
        let xdg_directory = artifact_root
            .is_none()
            .then(|| TestDirectory::new("history-image-xdg"));
        let xdg_home = artifact_root
            .map(|root| PathBuf::from(root).join("xdg"))
            .unwrap_or_else(|| xdg_directory.as_ref().unwrap().path().to_path_buf());
        assert!(xdg_home.is_absolute());
        std::fs::create_dir_all(&xdg_home).unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([TEST, "--exact", "--nocapture"])
            .env(CHILD_ENV, "1")
            .env(CREDENTIAL_ENV, "synthetic-history-image-token")
            .env("XDG_CONFIG_HOME", xdg_home)
            .output()
            .unwrap();
        print!("{}", String::from_utf8_lossy(&output.stdout));
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        assert!(
            output.status.success(),
            "history image fixture child: {}",
            output.status
        );
        return;
    }

    let artifact_root = std::env::var_os(ARTIFACT_ENV).map(PathBuf::from);
    let directory = artifact_root
        .is_none()
        .then(|| TestDirectory::new("history-image-owner"));
    let root = artifact_root
        .as_deref()
        .unwrap_or_else(|| directory.as_ref().unwrap().path());
    assert!(root.is_absolute());
    std::fs::create_dir_all(root).unwrap();
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let image_path = root.join("input.png");
    if !image_path.exists() {
        std::fs::write(&image_path, PNG).unwrap();
    }
    let image_bytes = std::fs::read(&image_path).unwrap();
    assert!(image_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    let image_digest = format!("{:x}", Sha256::digest(&image_bytes));
    let database = root.join("runtime.db");
    let config_path = root.join("config.json");
    let session_id = SessionId::new("history-image-owner-session").unwrap();
    let config_text = json!({
        "schema_version":2,"database_path":&database,"workspace_root":&workspace,
        "session_id":session_id.as_str(),"workspace_id":"history-image-owner-workspace",
        "provider":{"kind":"openai","api_surface":"responses","origin":"https://fixture.invalid","base_path":"/v1",
            "destination_fingerprint":"history-image-fixture","account_profile":"history-image-fixture",
            "api_revision":"2026-08-19","model":"gpt-4.1","transport_options_fingerprint":"history-image-fixture",
            "credential_env":CREDENTIAL_ENV},
        "builtin_policy":"read_only","approval_policy":"allow_once","instruction_policy":"disabled",
        "egress":{"expires_at_unix_ms":u64::MAX}
    }).to_string();
    std::fs::write(&config_path, &config_text).unwrap();
    let config = ProductConfig::from_json(&config_text).unwrap();
    let target = config.provider_target().clone();
    let mut product =
        Product::open_or_create(config, ProcessCancellation::default(), |_| {}).unwrap();
    let mut provider = HistoryImageNativeProvider::new(target);
    let mut console = String::new();
    history_image_cli(
        product.parts_mut().0,
        &mut provider,
        "directory setup",
        None,
        vec![],
        b"/plan on\n/plan off\n/exit\n",
        &mut console,
    );
    assert!(provider.requests.is_empty());

    history_image_cli(
        product.parts_mut().0,
        &mut provider,
        "original image",
        Some(HISTORY_IMAGE_FIRST_PROMPT),
        vec![codepursuit_core::InputAttachmentPath::new(image_path.to_str().unwrap()).unwrap()],
        b"",
        &mut console,
    );
    assert_eq!(provider.requests.len(), 1);
    assert_eq!(
        product
            .parts_mut()
            .0
            .projection()
            .current_turn()
            .unwrap()
            .terminal(),
        Some(TurnTerminalState::Committed)
    );
    std::fs::remove_file(&image_path).unwrap();
    history_image_cli(
        product.parts_mut().0,
        &mut provider,
        "later turn",
        Some(HISTORY_IMAGE_SECOND_PROMPT),
        vec![],
        b"",
        &mut console,
    );
    assert_eq!(provider.requests.len(), 2);
    assert_eq!(
        product
            .parts_mut()
            .0
            .projection()
            .current_turn()
            .unwrap()
            .terminal(),
        Some(TurnTerminalState::Committed)
    );
    history_image_cli(
        product.parts_mut().0,
        &mut provider,
        "compact",
        None,
        vec![],
        b"/compact\n",
        &mut console,
    );
    assert_eq!(provider.requests.len(), 3);
    assert!(provider.requests[2]["body"].get("tools").is_none());
    let input = provider.requests[2]["body"]["input"].as_array().unwrap();
    let prompt = input.last().unwrap();
    assert_eq!(prompt["role"], "user");
    assert!(
        prompt["content"]
            .as_str()
            .unwrap()
            .contains("Attribute suggestions to their sources")
    );
    assert!(
        history_image_wire_images(&provider.requests[2]["body"])
            .iter()
            .any(|(owner, _, bytes)| owner == "user" && bytes == &image_bytes)
    );
    let projection_before = product.parts_mut().0.projection().clone();
    let records_before = product.parts_mut().0.records().to_vec();
    let record_count_before = records_before.len();
    let request_count_before = provider.requests.len();
    drop(product);

    let journal = SqliteRuntimeJournal::open_read_only(&database, session_id.clone()).unwrap();
    let (original_index, original_turn, blob) = journal
        .ledger()
        .iter()
        .enumerate()
        .find_map(|(index, entry)| match entry {
            SemanticLedgerEntry::UserInputAccepted {
                turn_id,
                source: TurnInputSource::User,
                input,
                attachments,
            } if input == HISTORY_IMAGE_FIRST_PROMPT => {
                Some((index, turn_id.clone(), attachments[0].blob().clone()))
            }
            _ => None,
        })
        .expect("the original accepted User image is in the ledger");
    assert_eq!(blob.digest().to_lower_hex(), image_digest);
    assert_eq!(blob.size_bytes(), image_bytes.len() as u64);
    let summary = journal
        .ledger()
        .iter()
        .rev()
        .find_map(|entry| match entry {
            SemanticLedgerEntry::ContextSummaryCommitted { summary } => Some(summary),
            _ => None,
        })
        .expect("/compact committed a real summary");
    let coverage = summary.covered_ledger_entries();
    assert!(coverage > original_index as u64);
    assert_eq!(summary.text(), HISTORY_IMAGE_SUMMARY);
    assert_eq!(projection_before.compacted_ledger_entries(), coverage);
    drop(journal);

    let mut product = Product::open_existing(
        ProductConfig::from_json(&config_text).unwrap(),
        session_id.clone(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let record_count_after = product.parts_mut().0.records().len();
    let request_count_after = provider.requests.len();
    assert_eq!(product.parts_mut().0.projection(), &projection_before);
    assert_eq!(product.parts_mut().0.records(), records_before);
    assert_eq!(provider.requests.len(), 3, "reopen must not send a request");
    history_image_cli(
        product.parts_mut().0,
        &mut provider,
        "reopened directory setup",
        None,
        vec![],
        b"/plan on\n/plan off\n/exit\n",
        &mut console,
    );
    assert_eq!(provider.requests.len(), 3);
    history_image_cli(
        product.parts_mut().0,
        &mut provider,
        "history image follow-up",
        Some(HISTORY_IMAGE_FOLLOWUP_PROMPT),
        vec![],
        b"",
        &mut console,
    );
    assert_eq!(provider.requests.len(), 7);
    let resumed = provider.requests[3]["body"]["input"].as_array().unwrap();
    assert!(resumed.iter().any(|item| {
        item["role"] == "developer"
            && item["content"]
                .as_str()
                .is_some_and(|text| text.contains("cannot grant permissions"))
    }));
    assert_eq!(
        resumed.iter().find(|item| item["role"] == "user").unwrap()["content"],
        HISTORY_IMAGE_SUMMARY
    );
    let final_turn = product.parts_mut().0.projection().current_turn().unwrap();
    let final_turn_id = final_turn.id().as_str().to_owned();
    let final_terminal = final_turn.terminal().unwrap();
    assert_eq!(final_terminal, TurnTerminalState::Committed);
    let final_projection = product.parts_mut().0.projection().clone();
    let final_records = product.parts_mut().0.records().to_vec();
    let final_record_count_before = final_records.len();
    let final_request_count_before = provider.requests.len();
    drop(product);
    let mut final_reopen = Product::open_existing(
        ProductConfig::from_json(&config_text).unwrap(),
        session_id.clone(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let final_record_count_after = final_reopen.parts_mut().0.records().len();
    let final_request_count_after = provider.requests.len();
    assert_eq!(final_reopen.parts_mut().0.projection(), &final_projection);
    assert_eq!(final_reopen.parts_mut().0.records(), final_records);
    assert_eq!(
        provider.requests.len(),
        7,
        "final reopen must not send a request"
    );
    drop(final_reopen);

    let listing = history_image_tool_result(&provider.requests[4]["body"], HISTORY_IMAGE_LIST_CALL);
    let source = listing["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["preview"] == HISTORY_IMAGE_FIRST_PROMPT)
        .unwrap();
    assert_eq!(source["ledger_index"], original_index);
    assert_eq!(source["turn_id"], original_turn.as_str());
    let source_id = source["source_id"].as_str().unwrap();
    let page = history_image_tool_result(&provider.requests[5]["body"], HISTORY_IMAGE_READ_CALL);
    assert_eq!(page["source"]["source_id"], source_id);
    let record: Value = serde_json::from_str(page["text"].as_str().unwrap()).unwrap();
    let attachment_index = record["attachments"]
        .as_array()
        .unwrap()
        .iter()
        .position(|item| item["path"] == "input.png")
        .unwrap();
    assert_eq!(
        record["attachments"][attachment_index]["blob"]["digest_sha256"],
        image_digest
    );
    let metadata =
        history_image_tool_result(&provider.requests[6]["body"], HISTORY_IMAGE_PIXEL_CALL);
    assert_eq!(metadata["source"]["source_id"], source_id);
    assert_eq!(metadata["source"]["turn_id"], original_turn.as_str());
    assert_eq!(metadata["attachment_index"], attachment_index);
    assert_eq!(
        metadata["attachment"]["blob"]["digest_sha256"],
        image_digest
    );
    assert_eq!(
        metadata["attachment"]["blob"]["size_bytes"],
        image_bytes.len()
    );
    let first_images = history_image_wire_images(&provider.requests[0]["body"]);
    assert!(
        first_images
            .iter()
            .any(|(owner, _, bytes)| owner == "user" && bytes == &image_bytes)
    );
    for request in &provider.requests[3..] {
        assert!(
            history_image_wire_images(&request["body"])
                .iter()
                .all(|(owner, _, _)| owner != "user")
        );
    }
    let final_images = history_image_wire_images(&provider.requests[6]["body"]);
    assert_eq!(final_images.len(), 1);
    assert_eq!(final_images[0].0, "function_call_output");
    assert_eq!(final_images[0].1.as_deref(), Some(HISTORY_IMAGE_PIXEL_CALL));
    assert_eq!(final_images[0].2, image_bytes);

    let journal = SqliteRuntimeJournal::open_read_only(&database, session_id.clone()).unwrap();
    let mut history_calls = Vec::new();
    for (operation, expected_call) in [
        ("history.list", HISTORY_IMAGE_LIST_CALL),
        ("history.read", HISTORY_IMAGE_READ_CALL),
        ("history.image.read", HISTORY_IMAGE_PIXEL_CALL),
    ] {
        let (turn_id, attempt_id, call_id, intent) = journal
            .ledger()
            .iter()
            .find_map(|entry| match entry {
                SemanticLedgerEntry::CanonicalToolIntentRecorded {
                    turn_id,
                    attempt_id,
                    tool_call_id,
                    intent,
                    ..
                } if intent.normalized_operation() == operation
                    && tool_call_id.as_str() == expected_call =>
                {
                    Some((turn_id, attempt_id, tool_call_id, intent))
                }
                _ => None,
            })
            .unwrap();
        let outcome = journal
            .ledger()
            .iter()
            .find_map(|entry| match entry {
                SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                    attempt_id: actual_attempt,
                    tool_call_id: actual_call,
                    outcome: CanonicalToolOutcome::Effect(effect),
                    ..
                } if actual_attempt == attempt_id && actual_call == call_id => Some(effect),
                _ => None,
            })
            .unwrap();
        assert_eq!(outcome.outcome, EffectOutcome::Applied);
        assert_eq!(&outcome.effect_id, intent.effect().effect_id());
        let result = outcome.result.as_ref().unwrap();
        if operation == "history.image.read" {
            assert_eq!(
                result.sensitivity(),
                codepursuit_protocol::ToolResultSensitivity::Workspace
            );
            assert_eq!(
                result.injection_boundary(),
                codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal
            );
            assert_eq!(result.image_references().len(), 1);
            assert_eq!(result.image_references()[0].digest, image_digest);
            assert_eq!(
                result.image_references()[0].size_bytes,
                image_bytes.len() as u64
            );
            assert_eq!(result.image_references()[0].media_type, "image/png");
        } else {
            assert!(result.image_references().is_empty());
        }
        assert!(journal.records().iter().flat_map(|record| record.events()).any(|record| matches!(record.event(),
            ReducerEvent::ToolEffectExecutionStarted { attempt_id: actual_attempt, tool_call_id: actual_call, effect_id: actual_effect, .. }
                if actual_attempt == attempt_id && actual_call == call_id && actual_effect == &outcome.effect_id
        )));
        history_calls.push(json!({"operation":operation,"turn_id":turn_id.as_str(),"attempt_id":attempt_id.as_str(),"tool_call_id":call_id.as_str(),"intent_digest":intent.digest().as_str(),"effect_id":outcome.effect_id.as_str(),"outcome":"Applied"}));
    }
    let execution_count = journal
        .records()
        .iter()
        .flat_map(|record| record.events())
        .filter(|record| {
            matches!(
                record.event(),
                ReducerEvent::ToolEffectExecutionStarted { .. }
            )
        })
        .count();
    assert_eq!(execution_count, 3);
    drop(journal);

    let request_facts = provider.requests.iter().map(|request| {
        let body = &request["body"];
        let images = history_image_wire_images(body).into_iter().map(|(owner, call_id, bytes)| json!({
            "owner":owner,"tool_call_id":call_id,"digest_sha256":format!("{:x}", Sha256::digest(&bytes)),"size_bytes":bytes.len()
        })).collect::<Vec<_>>();
        let tools = body["tools"].as_array().into_iter().flatten().filter(|tool| tool["name"].as_str().is_some_and(|name| name.starts_with("history.")))
            .map(|tool| json!({"name":tool["name"],"schema":tool["parameters"]})).collect::<Vec<_>>();
        json!({"ordinal":request["ordinal"],"attempt_id":request["attempt_id"],"images":images,"advertised_history_tools":tools})
    }).collect::<Vec<_>>();
    let image_tool =
        history_image_advertised_tool(&provider.requests[3]["body"], "history.image.read");
    assert_eq!(
        image_tool["parameters"]["required"],
        json!(["ledger_index", "source_id", "attachment_index"])
    );
    assert_eq!(image_tool["parameters"]["additionalProperties"], false);
    let facts = json!({
        "schema":"codepursuit.test.history_image.v1","transport":"scripted_responses_sse_no_http",
        "session_id":session_id.as_str(),"config_path":config_path,"database_path":database,"workspace_root":workspace,
        "original_image":{"digest_sha256":image_digest,"size_bytes":image_bytes.len(),"turn_id":original_turn.as_str(),
            "ledger_index":original_index,"source_id":source_id,"attachment_index":attachment_index},
        "compaction":{"covered_ledger_entries":coverage,"original_user_covered":coverage > original_index as u64},
        "history_calls":history_calls,"tool_effect_execution_count":execution_count,
        "encoded_request_count":provider.requests.len(),"requests":request_facts,
        "final_turn":{"turn_id":final_turn_id,"terminal":format!("{final_terminal:?}")},
        "reopen":{"requests_before":request_count_before,"requests_after":request_count_after,"records_before":record_count_before,"records_after":record_count_after,
            "final_requests_before":final_request_count_before,"final_requests_after":final_request_count_after,"final_records_before":final_record_count_before,"final_records_after":final_record_count_after}
    });
    std::fs::write(
        root.join("facts.json"),
        serde_json::to_vec_pretty(&facts).unwrap(),
    )
    .unwrap();
    std::fs::write(
        root.join("requests.json"),
        serde_json::to_vec_pretty(&provider.requests).unwrap(),
    )
    .unwrap();
    std::fs::write(root.join("console.txt"), console).unwrap();
    println!(
        "history_image_facts {}",
        json!({"requests":provider.requests.len(),"history_effects":execution_count,"covered_ledger_entries":coverage,"image_sha256":image_digest,"image_bytes":image_bytes.len(),"final_turn":"Committed"})
    );
}

#[derive(Debug, Clone)]
struct NativeExchange {
    chunks: Vec<Vec<u8>>,
    transport_end: NativeTransportEnd,
}

struct ScriptedNativeProvider {
    adapter: Box<dyn NativeProviderAdapter>,
    exchanges: Vec<NativeExchange>,
    cursor: usize,
    transcript: Vec<ProviderRequest>,
    fail_on_send: Option<usize>,
    panic_on_send: Option<usize>,
}

#[derive(Default)]
struct FailSecondPlanner {
    calls: Vec<FinalizedToolCall>,
}

#[derive(Default)]
struct TwoCallPlanner {
    calls: Vec<FinalizedToolCall>,
}

#[test]
fn unsent_provider_request_fails_without_inventing_terminal_proof() {
    for interrupt in [false, true] {
        let directory = TestDirectory::new("unsent-provider");
        let database = directory.path().join("runtime.db");
        let session_id = SessionId::new("unsent-provider-session").unwrap();
        let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
        let mut ids = DeterministicIds::new("unsent-provider").unwrap();
        let mut driver = RuntimeDriver::default();
        let codepursuit_core::RuntimeStep::ProviderDispatch { attempt_id, .. } = driver
            .start_turn_step(
                &mut journal,
                &mut ids,
                TurnId::new("first").unwrap(),
                "hello",
            )
            .unwrap()
        else {
            panic!("a new Turn dispatches a Provider request")
        };
        if interrupt {
            driver
                .request_turn_interrupt(&mut journal, &mut ids)
                .unwrap();
        }
        let mut planner = FakeToolPlanner::ordered("unused", "{}", vec![], vec![], vec![]);
        let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Denied);
        let mut approval = ScriptedApproval::new(ApprovalDecision::Deny);
        let error = driver
            .complete_provider_dispatch(
                &mut journal,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut ids,
                attempt_id.clone(),
                Err(RuntimePortError::with_kind(
                    codepursuit_core::RuntimePortErrorKind::ProviderDispatchNotStarted,
                    "the test credential is absent",
                )),
            )
            .unwrap_err();
        assert!(
            matches!(error, codepursuit_core::RuntimeDriverError::Port { source, .. }
            if source.kind() == &codepursuit_core::RuntimePortErrorKind::ProviderDispatchNotStarted)
        );
        let attempt = journal.projection().current_attempt().unwrap();
        assert!(!attempt.transport_ended());
        assert!(attempt.terminal_detail().is_none());
        assert!(attempt.outcome().is_none());
        assert!(attempt.usage().is_empty());
        let not_started = attempt.dispatch_not_started().unwrap();
        assert_eq!(not_started.reason(), "the test credential is absent");
        assert!(!not_started.truncated());
        assert_eq!(
            journal.projection().current_turn().unwrap().terminal(),
            Some(TurnTerminalState::Failed)
        );
        let events = journal.records().last().unwrap().events();
        assert_eq!(events.len(), 2);
        assert!(matches!(
            events[0].event(),
            ReducerEvent::ProviderDispatchNotStartedRecorded {
                attempt_id: actual,
                dispatch_not_started,
            } if actual == &attempt_id && dispatch_not_started == not_started
        ));
        assert!(events[0].event().durable_event().is_none());
        assert!(matches!(
            events[1].event(),
            ReducerEvent::TurnFailed { reason: None }
        ));
        let saved_projection = journal.projection().clone();
        let saved_records = journal.records().to_vec();
        let saved_ledger = journal.ledger().to_vec();
        drop(journal);
        let mut journal = SqliteRuntimeJournal::open(&database, session_id).unwrap();
        assert_eq!(journal.projection(), &saved_projection);
        assert_eq!(journal.records(), saved_records);
        assert_eq!(journal.ledger(), saved_ledger);
        assert!(matches!(
            driver
                .recover_turn_step(
                    &mut journal,
                    &mut planner,
                    &mut authorizer,
                    &mut approval,
                    &mut ids,
                )
                .unwrap(),
            codepursuit_core::RuntimeStep::Blocked(codepursuit_core::RuntimeProgress::Terminal(
                TurnTerminalState::Failed
            ))
        ));
        assert_eq!(journal.records(), saved_records);
        let RuntimeStep::ProviderDispatch {
            attempt_id: next_attempt_id,
            request,
        } = driver
            .start_turn_step(
                &mut journal,
                &mut ids,
                TurnId::new("second").unwrap(),
                "try again",
            )
            .unwrap()
        else {
            panic!("an explicit follow-up starts a new attempt");
        };
        assert_ne!(next_attempt_id, attempt_id);
        let response = chat_sse(vec![
            json!({"id":"resp-unsent-follow-up","model":"deepseek-fixture-model-v1","choices":[{"index":0,"delta":{"role":"assistant","content":"done"},"finish_reason":"stop"}]}),
        ]);
        let mut provider = ScriptedNativeProvider::new(
            Box::new(
                ChatCompletionsAdapter::new(
                    target("deepseek", "chat_completions"),
                    ChatCompletionsDialect::DeepSeek,
                )
                .unwrap(),
            ),
            vec![NativeExchange {
                chunks: vec![response.into_bytes()],
                transport_end: NativeTransportEnd::CleanEof,
            }],
        );
        let completion = provider.send(request);
        assert!(matches!(
            driver
                .complete_provider_dispatch(
                    &mut journal,
                    &mut planner,
                    &mut authorizer,
                    &mut approval,
                    &mut ids,
                    next_attempt_id,
                    completion,
                )
                .unwrap(),
            RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Committed))
        ));
        assert_eq!(provider.transcript.len(), 1);
        assert_eq!(planner.call_count(), 0);
    }
}

#[test]
fn other_provider_error_never_becomes_not_sent_after_reopen() {
    let directory = TestDirectory::new("other-provider-error");
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new("other-provider-error-session").unwrap();
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    let mut driver = RuntimeDriver::default();
    let mut ids = DeterministicIds::new("other-provider-error").unwrap();
    let mut planner = FakeToolPlanner::ordered("unused", "{}", vec![], vec![], vec![]);
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Denied);
    let mut approval = ScriptedApproval::new(ApprovalDecision::Deny);
    let RuntimeStep::ProviderDispatch {
        attempt_id,
        request,
    } = driver
        .start_turn_step(
            &mut journal,
            &mut ids,
            TurnId::new("first").unwrap(),
            "test an unclassified Provider error",
        )
        .unwrap()
    else {
        panic!("the Turn must create a Provider request");
    };
    let mut provider = ScriptedNativeProvider::new(
        Box::new(OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap()),
        Vec::new(),
    );
    let before = journal.records().to_vec();
    let completion = provider.send(request);
    assert_eq!(provider.transcript.len(), 1);
    let error = driver
        .complete_provider_dispatch(
            &mut journal,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut ids,
            attempt_id,
            completion,
        )
        .unwrap_err();
    assert!(matches!(
        error,
        codepursuit_core::RuntimeDriverError::Port { source, .. }
            if source.kind() == &codepursuit_core::RuntimePortErrorKind::Other
    ));
    assert_eq!(journal.records(), before);
    let attempt = journal.projection().current_attempt().unwrap();
    assert!(attempt.dispatch_not_started().is_none());
    assert!(attempt.usage().is_empty());
    assert!(attempt.outcome().is_none());
    drop(journal);

    let mut reopened = SqliteRuntimeJournal::open(&database, session_id).unwrap();
    assert!(matches!(
        driver
            .recover_turn_step(
                &mut reopened,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut ids,
            )
            .unwrap(),
        RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Failed))
    ));
    let attempt = reopened.projection().current_attempt().unwrap();
    assert!(attempt.dispatch_not_started().is_none());
    assert!(attempt.usage().is_empty());
    assert_eq!(
        attempt.outcome(),
        Some(codepursuit_core::ModelAttemptOutcome::OutcomeUnknown)
    );
    assert_eq!(provider.transcript.len(), 1);
    assert!(
        reopened
            .records()
            .iter()
            .flat_map(|tx| tx.events())
            .all(|record| {
                !matches!(
                    record.event(),
                    ReducerEvent::ProviderDispatchNotStartedRecorded { .. }
                )
            })
    );
}

#[test]
fn unknown_provider_reply_keeps_a_reason_and_allows_follow_up_after_reopen() {
    let directory = TestDirectory::new("provider-failure-continuation");
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new("provider-failure-continuation").unwrap();
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    let mut driver = RuntimeDriver::default();
    let mut ids = DeterministicIds::new("provider-failure-continuation").unwrap();
    let mut planner = FakeToolPlanner::ordered("unused", "{}", vec![], vec![], vec![]);
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Denied);
    let mut approval = ScriptedApproval::new(ApprovalDecision::Deny);
    let codepursuit_core::RuntimeStep::ProviderDispatch { attempt_id, .. } = driver
        .start_turn_step(
            &mut journal,
            &mut ids,
            TurnId::new("first").unwrap(),
            "build it",
        )
        .unwrap()
    else {
        panic!("a new Turn dispatches a Provider request")
    };
    assert!(matches!(
        driver
            .complete_provider_dispatch(
                &mut journal,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut ids,
                attempt_id,
                Err(RuntimePortError::with_kind(
                    codepursuit_core::RuntimePortErrorKind::ProviderDispatchOutcomeUnknown,
                    "private upstream error must not be persisted",
                )),
            )
            .unwrap(),
        codepursuit_core::RuntimeStep::Blocked(codepursuit_core::RuntimeProgress::Terminal(
            TurnTerminalState::Failed
        ))
    ));
    let attempt = journal.projection().current_attempt().unwrap();
    assert!(attempt.transport_ended());
    assert!(attempt.dispatch_not_started().is_none());
    assert!(attempt.usage().is_empty());
    assert_eq!(
        attempt.outcome(),
        Some(codepursuit_core::ModelAttemptOutcome::OutcomeUnknown)
    );
    assert!(matches!(attempt.terminal_detail().unwrap().cause(),
        Some(codepursuit_core::ProviderTerminalCause::UnknownLifecycle(reason))
        if reason.as_str() == "Provider request ended without a confirmed response"
    ));
    let before = journal.records().to_vec();
    drop(journal);
    let mut journal = SqliteRuntimeJournal::open(&database, session_id).unwrap();
    assert!(matches!(
        driver
            .recover_turn_step(
                &mut journal,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut ids,
            )
            .unwrap(),
        codepursuit_core::RuntimeStep::Blocked(codepursuit_core::RuntimeProgress::Terminal(
            TurnTerminalState::Failed
        ))
    ));
    assert_eq!(journal.records(), before);
    assert!(
        journal
            .projection()
            .current_attempt()
            .unwrap()
            .dispatch_not_started()
            .is_none()
    );
    let response = chat_sse(vec![
        json!({"id":"resp-done","model":"deepseek-fixture-model-v1","choices":[{"index":0,"delta":{"role":"assistant","content":"done"},"finish_reason":"stop"}]}),
    ]);
    let mut provider = ScriptedNativeProvider::new(
        Box::new(
            ChatCompletionsAdapter::new(
                target("deepseek", "chat_completions"),
                ChatCompletionsDialect::DeepSeek,
            )
            .unwrap(),
        ),
        vec![NativeExchange {
            chunks: vec![response.into_bytes()],
            transport_end: NativeTransportEnd::CleanEof,
        }],
    );
    let mut executor = FakeEffectExecutor::scripted(Vec::new());
    assert_eq!(
        driver
            .run_turn(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut ids,
                TurnId::new("follow-up").unwrap(),
                "continue",
            )
            .unwrap(),
        TurnTerminalState::Committed
    );
    assert_eq!(provider.transcript.len(), 1);
    assert_eq!(executor.call_count(), 0);
    assert_eq!(planner.call_count(), 0);
}

impl ToolPlanner for FailSecondPlanner {
    fn plan(&mut self, call: &FinalizedToolCall) -> Result<ToolIntent, RuntimePortError> {
        self.calls.push(call.clone());
        if self.calls.len() == 2 {
            return Err(RuntimePortError::new("injected second planner failure"));
        }
        ToolIntent::new(
            call.tool_call_id().clone(),
            ToolPrincipal::new(
                ToolPrincipalKind::Builtin,
                "fail-second-planner",
                WorkspaceId::new("provider-runtime-workspace").unwrap(),
            )
            .unwrap(),
            call.name(),
            call.arguments(),
            Vec::new(),
            Vec::new(),
            vec![PlannedEffect::new(
                EffectId::new(format!("effect-{}", call.tool_call_id().as_str())).unwrap(),
                EffectRecovery::ManualRecovery,
            )],
        )
        .map_err(|error| RuntimePortError::new(error.to_string()))
    }
}

impl ToolPlanner for TwoCallPlanner {
    fn plan(&mut self, call: &FinalizedToolCall) -> Result<ToolIntent, RuntimePortError> {
        let (resource, effect_id) = match call.tool_call_id().as_str() {
            "kimi-call-a" => ("workspace:A.txt", "kimi-effect-a"),
            "kimi-call-b" => ("workspace:B.txt", "kimi-effect-b"),
            "anthropic-call-a" => ("workspace:A.txt", "anthropic-effect-a"),
            "anthropic-call-b" => ("workspace:B.txt", "anthropic-effect-b"),
            _ => {
                return Err(RuntimePortError::new(
                    "two-call planner received an unexpected Tool call",
                ));
            }
        };
        if call.name() != "read_file" {
            return Err(RuntimePortError::new(
                "two-call planner received an unexpected Tool name",
            ));
        }
        let principal = ToolPrincipal::new(
            ToolPrincipalKind::Builtin,
            "two-call-planner",
            WorkspaceId::new("provider-runtime-workspace").unwrap(),
        )
        .unwrap();
        let intent = ToolIntent::new(
            call.tool_call_id().clone(),
            principal,
            call.name(),
            call.arguments(),
            vec![resource.to_owned()],
            Vec::new(),
            vec![PlannedEffect::new(
                EffectId::new(effect_id).unwrap(),
                EffectRecovery::ManualRecovery,
            )],
        )
        .map_err(|error| RuntimePortError::new(error.to_string()))?;
        self.calls.push(call.clone());
        Ok(intent)
    }
}

impl ScriptedNativeProvider {
    fn new(adapter: Box<dyn NativeProviderAdapter>, exchanges: Vec<NativeExchange>) -> Self {
        Self {
            adapter,
            exchanges,
            cursor: 0,
            transcript: Vec::new(),
            fail_on_send: None,
            panic_on_send: None,
        }
    }

    fn fail_on_send(mut self, send_index: usize) -> Self {
        self.fail_on_send = Some(send_index);
        self
    }

    fn panic_on_send(mut self, send_index: usize) -> Self {
        self.panic_on_send = Some(send_index);
        self
    }
}

impl ProviderPort for ScriptedNativeProvider {
    fn send(
        &mut self,
        request: ProviderRequest,
    ) -> Result<Vec<codepursuit_core::ProviderEvent>, RuntimePortError> {
        let attempt_id = request.attempt_id().clone();
        self.transcript.push(request.clone());
        if matches!(request, ProviderRequest::NativeContinuation { .. }) {
            return Err(RuntimePortError::with_kind(
                codepursuit_core::RuntimePortErrorKind::ProviderDispatchNotStarted,
                "this scripted Provider has no encoded native continuation hook",
            ));
        }
        if self.panic_on_send == Some(self.cursor) {
            panic!("injected process-loss boundary after native Provider dispatch");
        }
        if self.fail_on_send == Some(self.cursor) {
            self.cursor += 1;
            return Err(RuntimePortError::with_kind(
                codepursuit_core::RuntimePortErrorKind::ProviderDispatchOutcomeUnknown,
                "injected ambiguous native Provider dispatch failure",
            ));
        }
        let exchange = self
            .exchanges
            .get(self.cursor)
            .ok_or_else(|| RuntimePortError::new("native Provider fixture is exhausted"))?;
        let events = self
            .adapter
            .normalize(&attempt_id, &exchange.chunks, exchange.transport_end);
        self.cursor += 1;
        Ok(events)
    }

    fn cancel(
        &mut self,
        _attempt_id: &ModelAttemptId,
    ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
        Ok(ProviderCancellationOutcome::OutcomeUnknown)
    }
}

impl CancellableProviderPort for ScriptedNativeProvider {
    type Cancellation = ProcessCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        ProcessCancellation::default()
    }

    fn set_service_tier(
        &mut self,
        tier: Option<codepursuit_core::ProviderServiceTier>,
    ) -> Result<(), RuntimePortError> {
        self.adapter
            .set_service_tier(tier)
            .map_err(|error| RuntimePortError::new(error.to_string()))
    }

    fn set_anthropic_speed(
        &mut self,
        speed: Option<codepursuit_core::ProviderSpeed>,
    ) -> Result<(), RuntimePortError> {
        self.adapter
            .set_anthropic_speed(speed)
            .map_err(|error| RuntimePortError::new(error.to_string()))
    }

    fn set_tool_directory(
        &mut self,
        tools: Vec<codepursuit_providers::ProviderToolDefinition>,
    ) -> Result<(), RuntimePortError> {
        self.adapter
            .set_tool_directory(tools)
            .map_err(|error| RuntimePortError::new(error.to_string()))
    }
}

fn target(kind: &str, surface: &str) -> ProviderTargetV1 {
    ProviderTargetV1::new(
        ProviderKind::new(kind).unwrap(),
        ProviderEndpointV1::new(
            format!("https://{kind}.fixture.invalid"),
            "/v1",
            format!("{kind}-destination-v1"),
        )
        .unwrap(),
        AccountProfileIdentity::profile(format!("{kind}-fixture-profile")).unwrap(),
        ProviderApiSurfaceV1::new(surface, "2026-08-19").unwrap(),
        ProviderModelIdentity::new(format!("{kind}-fixture-model-v1")).unwrap(),
        ProviderTransportOptionsFingerprint::new(format!("{kind}-transport-v1")).unwrap(),
    )
}

fn split_unicode(value: &str) -> Vec<Vec<u8>> {
    let start = value.find('🧶').unwrap();
    vec![
        value.as_bytes()[..start + 1].to_vec(),
        value.as_bytes()[start + 1..].to_vec(),
    ]
}

fn openai_sse(mut values: Vec<Value>) -> String {
    let mut stream = String::new();
    for (sequence, value) in values.iter_mut().enumerate() {
        value.as_object_mut().unwrap().insert(
            "sequence_number".to_owned(),
            Value::from(u64::try_from(sequence).unwrap()),
        );
        let event_type = value.get("type").unwrap().as_str().unwrap();
        stream.push_str(&format!("event: {event_type}\ndata: {value}\n\n"));
    }
    stream
}

fn anthropic_sse(values: Vec<Value>) -> String {
    values
        .into_iter()
        .map(|value| {
            let event_type = value.get("type").unwrap().as_str().unwrap();
            format!("event: {event_type}\ndata: {value}\n\n")
        })
        .collect()
}

fn gemini_sse(value: Value) -> String {
    format!("data: {value}\n\n")
}

fn chat_sse(values: Vec<Value>) -> String {
    let mut stream = values
        .into_iter()
        .map(|value| format!("data: {value}\n\n"))
        .collect::<String>();
    stream.push_str("data: [DONE]\n\n");
    stream
}

fn assert_native_runtime_roundtrip(
    case: &str,
    adapter: Box<dyn NativeProviderAdapter>,
    tool_response: &str,
    assistant_response: &str,
) {
    let directory = TestDirectory::new(case);
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new(format!("{case}-session")).unwrap();
    let initial = SessionState::new(session_id.clone());
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    let mut provider = ScriptedNativeProvider::new(
        adapter,
        vec![
            NativeExchange {
                chunks: vec![tool_response.as_bytes().to_vec()],
                transport_end: NativeTransportEnd::CleanEof,
            },
            NativeExchange {
                chunks: split_unicode(assistant_response),
                transport_end: NativeTransportEnd::CleanEof,
            },
        ],
    );
    let mut planner = FakeToolPlanner::single(
        "read_file",
        "{\"path\":\"README.md\"}",
        vec!["workspace:README.md".to_owned()],
        Vec::new(),
        EffectId::new(format!("{case}-effect")).unwrap(),
        EffectRecovery::ManualRecovery,
    );
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut executor = FakeEffectExecutor::single(EffectOutcome::Applied, "README contents");
    let mut ids = DeterministicIds::new(format!("{case}-runtime")).unwrap();

    assert_eq!(
        RuntimeDriver::default()
            .run_turn(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut ids,
                TurnId::new(format!("{case}-turn")).unwrap(),
                "exercise native Provider fixture",
            )
            .unwrap(),
        TurnTerminalState::Committed
    );
    assert_eq!(provider.cursor, 2);
    assert_eq!(provider.transcript.len(), 2);
    assert_eq!(planner.call_count(), 1);
    assert_eq!(authorizer.observed().len(), 1);
    assert_eq!(approval.observed().len(), 1);
    assert_eq!(executor.call_count(), 1);
    let attempts = journal.projection().current_turn().unwrap().attempts();
    assert_eq!(attempts.len(), 2);
    assert!(attempts.iter().all(|attempt| {
        attempt.terminal_detail().is_some_and(|terminal| {
            terminal.outcome() == codepursuit_core::ModelAttemptOutcome::Completed
        }) && attempt
            .usage()
            .last()
            .is_some_and(|usage| usage.finality() == codepursuit_core::UsageFinality::Final)
    }));

    let ProviderRequest::Continue { context, .. } = &provider.transcript[1] else {
        panic!("second native request must continue with a canonical ToolOutcome");
    };
    let continued_outcome = context
        .fragments()
        .iter()
        .find_map(|fragment| match fragment.content() {
            ContextFragmentContent::ToolOutcome {
                attempt_id,
                tool_call_id,
                outcome,
                ..
            } => Some((attempt_id, tool_call_id, outcome)),
            _ => None,
        })
        .expect("continuation context must contain the committed Tool outcome");
    assert!(matches!(
        continued_outcome.2,
        codepursuit_protocol::CanonicalToolOutcome::Effect(outcome)
            if outcome.outcome == EffectOutcome::Applied
                && matches!(
                    outcome.result.as_ref().map(|result| result.content()),
                    Some(ToolResultContent::Text(text)) if text == "README contents"
                )
    ));

    let recorded = journal
        .records()
        .iter()
        .flat_map(|transaction| transaction.events())
        .map(|record| record.event())
        .collect::<Vec<_>>();
    assert_eq!(
        recorded
            .iter()
            .filter(|event| matches!(event, ReducerEvent::ToolProposalRecorded { .. }))
            .count(),
        1
    );
    assert_eq!(
        recorded
            .iter()
            .filter(|event| matches!(event, ReducerEvent::ProviderTransportEnded { .. }))
            .count(),
        2
    );
    assert_eq!(
        recorded
            .iter()
            .filter(|event| matches!(
                event,
                ReducerEvent::ModelAttemptTerminalRecorded {
                    outcome: codepursuit_core::ModelAttemptOutcome::Completed,
                    ..
                }
            ))
            .count(),
        2
    );
    let ledger_outcomes = journal
        .ledger()
        .iter()
        .filter_map(|entry| match entry {
            SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                attempt_id,
                tool_call_id,
                outcome,
                ..
            } => Some((attempt_id, tool_call_id, outcome)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(ledger_outcomes.len(), 1);
    assert_eq!(ledger_outcomes[0].0, continued_outcome.0);
    assert_eq!(ledger_outcomes[0].1, continued_outcome.1);
    assert_eq!(ledger_outcomes[0].2, continued_outcome.2);
    assert!(journal.ledger().iter().any(|entry| matches!(
        entry,
        SemanticLedgerEntry::FinalAssistantItemCommitted { text, .. } if text == "done 🧶"
    )));
    let assistant_item_count = journal
        .ledger()
        .iter()
        .filter(|entry| {
            matches!(
                entry,
                SemanticLedgerEntry::FinalAssistantItemCommitted { .. }
            )
        })
        .count();
    let expected_assistant_item_count = match case {
        "openai" => 3,
        "gemini" => 2,
        "anthropic" => 2,
        _ => 1,
    };
    assert_eq!(assistant_item_count, expected_assistant_item_count);

    let live_projection = journal.projection().clone();
    let live_records = journal.records().to_vec();
    let live_ledger = journal.ledger().to_vec();
    drop(journal);
    let reopened = SqliteRuntimeJournal::open(&database, session_id).unwrap();
    assert_eq!(reopened.projection(), &live_projection);
    assert_eq!(reopened.records(), live_records);
    assert_eq!(reopened.ledger(), live_ledger);
    let resumed_context = ContextCompiler::default()
        .compile(reopened.projection().context_epoch(), reopened.ledger())
        .unwrap();
    assert!(resumed_context.fragments().iter().any(|fragment| matches!(
        fragment.content(),
        ContextFragmentContent::Text(text)
        | ContextFragmentContent::AssistantMessage { text, .. } if text == "done 🧶"
    )));
    assert!(resumed_context.fragments().iter().any(|fragment| matches!(
        fragment.content(),
        ContextFragmentContent::ToolOutcome {
            outcome: codepursuit_protocol::CanonicalToolOutcome::Effect(effect),
            ..
        } if matches!(
            effect.result.as_ref().map(|result| result.content()),
            Some(ToolResultContent::Text(text)) if text == "README contents"
        )
    )));
    let replay_request = ProviderRequest::Continue {
        attempt_id: ModelAttemptId::new(format!("{case}-reopened-next")).unwrap(),
        context: resumed_context.clone(),
    };
    provider
        .adapter
        .encode_request(&replay_request, None)
        .expect("reopened canonical context must encode for the native Provider");
    let replayed = reopened.replay().unwrap();
    assert_eq!(replayed.projection, live_projection);
    assert_eq!(replayed.ledger, live_ledger);
    assert_ne!(reopened.projection(), &initial);
}

fn assert_abnormal_proof_is_inert(
    case: &str,
    adapter: Box<dyn NativeProviderAdapter>,
    response: &str,
    transport_end: NativeTransportEnd,
) {
    let directory = TestDirectory::new(case);
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new(format!("{case}-session")).unwrap();
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    let mut provider = ScriptedNativeProvider::new(
        adapter,
        vec![NativeExchange {
            chunks: vec![response.as_bytes().to_vec()],
            transport_end,
        }],
    );
    let mut planner = FakeToolPlanner::single(
        "read_file",
        "{\"path\":\"README.md\"}",
        Vec::new(),
        Vec::new(),
        EffectId::new(format!("{case}-effect")).unwrap(),
        EffectRecovery::ManualRecovery,
    );
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Denied);
    let mut approval = ScriptedApproval::new(ApprovalDecision::Deny);
    let mut executor = FakeEffectExecutor::scripted(Vec::new());
    let mut ids = DeterministicIds::new(format!("{case}-runtime")).unwrap();

    assert_eq!(
        RuntimeDriver::default()
            .run_turn(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut ids,
                TurnId::new(format!("{case}-turn")).unwrap(),
                "do not execute an unproven proposal",
            )
            .unwrap(),
        TurnTerminalState::Failed
    );
    assert_eq!(planner.call_count(), 0);
    assert_eq!(executor.call_count(), 0);
    assert!(
        journal
            .records()
            .iter()
            .flat_map(|transaction| transaction.events())
            .all(|record| !matches!(record.event(), ReducerEvent::ToolProposalRecorded { .. }))
    );
    assert!(!journal.ledger().iter().any(|entry| matches!(
        entry,
        SemanticLedgerEntry::CanonicalToolIntentRecorded { .. }
            | SemanticLedgerEntry::CanonicalToolOutcomeCommitted { .. }
    )));
    assert!(!journal.ledger().iter().any(|entry| matches!(
        entry,
        SemanticLedgerEntry::FinalAssistantItemCommitted {
            continuation: Some(_),
            ..
        }
    )));
    let attempt = journal.projection().current_attempt().unwrap();
    assert!(attempt.terminal_detail().is_some());
    assert!(
        !attempt.diagnostics().is_empty()
            || attempt.outcome() == Some(codepursuit_core::ModelAttemptOutcome::OutcomeUnknown)
    );
    let live_projection = journal.projection().clone();
    let live_records = journal.records().to_vec();
    let live_ledger = journal.ledger().to_vec();
    drop(journal);
    let reopened = SqliteRuntimeJournal::open(&database, session_id).unwrap();
    assert_eq!(reopened.projection(), &live_projection);
    assert_eq!(reopened.records(), live_records);
    assert_eq!(reopened.ledger(), live_ledger);
}

#[test]
fn openai_responses_native_fixture_round_trips_through_runtime_and_sqlite() {
    let tool = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"resp-tool","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"call-item","type":"function_call","call_id":"call-1","name":"read_file","arguments":"","status":"in_progress"}}),
        json!({"type":"response.function_call_arguments.delta","item_id":"call-item","output_index":0,"delta":"{\"path\":\"README.md\"}"}),
        json!({"type":"response.function_call_arguments.done","item_id":"call-item","output_index":0,"name":"read_file","arguments":"{\"path\":\"README.md\"}"}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"call-item","type":"function_call","call_id":"call-1","name":"read_file","arguments":"{\"path\":\"README.md\"}","status":"completed"}}),
        json!({"type":"response.completed","response":{"id":"resp-tool","object":"response","status":"completed","output":[{"id":"call-item","type":"function_call","call_id":"call-1","name":"read_file","arguments":"{\"path\":\"README.md\"}","status":"completed"}],"usage":{"input_tokens":10,"output_tokens":4,"total_tokens":14}}}),
    ]);
    let assistant = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"resp-final","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"assistant-1","type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.content_part.added","item_id":"assistant-1","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        json!({"type":"response.output_text.delta","item_id":"assistant-1","output_index":0,"content_index":0,"delta":"done 🧶"}),
        json!({"type":"response.output_text.done","item_id":"assistant-1","output_index":0,"content_index":0,"text":"done 🧶"}),
        json!({"type":"response.content_part.done","item_id":"assistant-1","output_index":0,"content_index":0,"part":{"type":"output_text","text":"done 🧶","annotations":[]}}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"assistant-1","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"done 🧶"}]}}),
        json!({"type":"response.output_item.added","output_index":1,"item":{"id":"assistant-2","type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.content_part.added","item_id":"assistant-2","output_index":1,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        json!({"type":"response.output_text.delta","item_id":"assistant-2","output_index":1,"content_index":0,"delta":"done 🧶"}),
        json!({"type":"response.output_text.done","item_id":"assistant-2","output_index":1,"content_index":0,"text":"done 🧶"}),
        json!({"type":"response.content_part.done","item_id":"assistant-2","output_index":1,"content_index":0,"part":{"type":"output_text","text":"done 🧶","annotations":[]}}),
        json!({"type":"response.output_item.done","output_index":1,"item":{"id":"assistant-2","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"done 🧶"}]}}),
        json!({"type":"response.completed","response":{"id":"resp-final","object":"response","status":"completed","output":[{"id":"assistant-1","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"done 🧶"}]},{"id":"assistant-2","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"done 🧶"}]}],"usage":{"input_tokens":20,"output_tokens":3,"total_tokens":23}}}),
    ]);
    assert_native_runtime_roundtrip(
        "openai",
        Box::new(OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap()),
        &tool,
        &assistant,
    );
}

#[test]
fn openai_response_capacity_rejection_retains_final_usage_after_reopen() {
    use codepursuit_core::{
        CompiledContext, ContextFragmentKind, ContextFragmentSource, ModelAttemptOutcome,
        ProviderDiagnosticDisposition, ProviderEvent, ProviderUsage, ResponseRejection,
        TurnInputSource, UsageFinality, UsageSource,
    };

    const ARGUMENTS: &str = r#"{"path":"README.md"}"#;

    fn rejection_fact(
        context: &CompiledContext,
        ledger_index: u64,
        rejection: ResponseRejection,
    ) -> String {
        let fact = context
            .fragments()
            .iter()
            .find(|fragment| fragment.source() == &ContextFragmentSource::LedgerEntry(ledger_index))
            .expect("the previous local rejection must be in the follow-up context");
        assert_eq!(fact.kind(), ContextFragmentKind::AgentInstruction);
        let ContextFragmentContent::Text(text) = fact.content() else {
            panic!("the local rejection is a textual runtime fact");
        };
        assert!(text.contains("previous Provider response completed"));
        assert!(text.contains("did not accept"));
        let ResponseRejection::ReplayCapacityExceeded {
            actual_bytes,
            limit_bytes,
        } = rejection
        else {
            panic!("the fixture exceeded the aggregate replay capacity");
        };
        assert!(text.contains(&format!("{actual_bytes} bytes")));
        assert!(text.contains(&format!("{limit_bytes} bytes")));
        text.clone()
    }

    fn response(text_bytes: usize, diagnostic_count: usize) -> Vec<u8> {
        let mut frames = vec![
            json!({"type":"response.created","response":{"id":"resp-capacity","object":"response","status":"in_progress"}}),
        ];
        let mut output = Vec::new();
        for index in 0..2 {
            let item_id = format!("capacity-message-{index}");
            let text = "x".repeat(text_bytes);
            let annotations = (0..if index == 0 { diagnostic_count } else { 0 })
                .map(|annotation_index| {
                    json!({
                        "type":"url_citation",
                        "start_index":annotation_index,
                        "end_index":annotation_index + 1,
                        "title":format!("source-{annotation_index}"),
                        "url":format!("https://example.com/source/{annotation_index}"),
                    })
                })
                .collect::<Vec<_>>();
            let mut completed = json!({"id":&item_id,"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":&text}]});
            if !annotations.is_empty() {
                completed["content"][0]["annotations"] = json!(&annotations);
            }
            frames.extend([
                json!({"type":"response.output_item.added","output_index":index,"item":{"id":&item_id,"type":"message","role":"assistant","status":"in_progress","content":[]}}),
                json!({"type":"response.content_part.added","item_id":&item_id,"output_index":index,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
                json!({"type":"response.output_text.delta","item_id":&item_id,"output_index":index,"content_index":0,"delta":&text}),
            ]);
            frames.extend(annotations.iter().enumerate().map(|(annotation_index, annotation)| {
                json!({"type":"response.output_text.annotation.added","item_id":&item_id,"output_index":index,"content_index":0,"annotation_index":annotation_index,"annotation":annotation})
            }));
            frames.extend([
                json!({"type":"response.output_text.done","item_id":&item_id,"output_index":index,"content_index":0,"text":&text}),
                json!({"type":"response.content_part.done","item_id":&item_id,"output_index":index,"content_index":0,"part":{"type":"output_text","text":&text,"annotations":&annotations}}),
                json!({"type":"response.output_item.done","output_index":index,"item":&completed}),
            ]);
            output.push(completed);
        }
        let completed_call = json!({"id":"capacity-call-item","type":"function_call","call_id":"capacity-call","name":"read_file","arguments":ARGUMENTS,"status":"completed"});
        frames.extend([
            json!({"type":"response.output_item.added","output_index":2,"item":{"id":"capacity-call-item","type":"function_call","call_id":"capacity-call","name":"read_file","arguments":"","status":"in_progress"}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"capacity-call-item","output_index":2,"delta":ARGUMENTS}),
            json!({"type":"response.function_call_arguments.done","item_id":"capacity-call-item","output_index":2,"name":"read_file","arguments":ARGUMENTS}),
            json!({"type":"response.output_item.done","output_index":2,"item":&completed_call}),
        ]);
        output.push(completed_call);
        frames.push(json!({"type":"response.completed","response":{"id":"resp-capacity","object":"response","status":"completed","output":output,"usage":{"input_tokens":20,"output_tokens":30000,"total_tokens":30020}}}));
        openai_sse(frames).into_bytes()
    }

    fn check_normalized(
        events: &[ProviderEvent],
        attempt_id: &ModelAttemptId,
        label: &str,
        text_bytes: usize,
        limit: usize,
        over_limit: bool,
        expected_diagnostics: usize,
    ) -> (ProviderUsage, usize) {
        assert!(events.iter().all(|event| event.attempt_id() == attempt_id));
        let text_sizes = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::AssistantTextDelta { fragment, .. } => Some(fragment.len()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(text_sizes, [text_bytes, text_bytes]);
        let continuations = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::AssistantContinuation {
                    assistant_item_id,
                    continuation,
                    ..
                } => Some((assistant_item_id.as_str(), continuation.as_str().len())),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(continuations.len(), 1);
        assert_eq!(continuations[0].0, "capacity-message-0");
        let continuation_bytes = continuations[0].1;
        let footprint = text_sizes.iter().sum::<usize>() + continuation_bytes;
        assert!(text_bytes <= codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES);
        assert!(text_bytes + continuation_bytes <= limit);
        assert_eq!(
            footprint > limit,
            over_limit,
            "{label}: footprint={footprint} limit={limit}"
        );

        assert!(events.iter().any(|event| matches!(event,
            ProviderEvent::ToolCallStarted { tool_call_id, name, .. }
                if tool_call_id.as_str() == "capacity-call" && name == "read_file")));
        assert!(events.iter().any(|event| matches!(event,
            ProviderEvent::ToolCallFinalized { tool_call_id, arguments, .. }
                if tool_call_id.as_str() == "capacity-call" && arguments == ARGUMENTS)));
        let accepted = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::AssistantProposalAccepted {
                    assistant_item_ids,
                    tool_call_ids,
                    ..
                } => Some((assistant_item_ids, tool_call_ids)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].0.len(), 2);
        assert_eq!(accepted[0].0[0].as_str(), "capacity-message-0");
        assert_eq!(accepted[0].0[1].as_str(), "capacity-message-1");
        assert_eq!(accepted[0].1.len(), 1);
        assert_eq!(accepted[0].1[0].as_str(), "capacity-call");
        let diagnostics = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::DiagnosticObserved { diagnostic, .. } => Some(diagnostic),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(diagnostics.len(), expected_diagnostics);
        assert!(diagnostics.iter().all(|diagnostic| {
            diagnostic.event_type() == "response.output_text.annotation.added"
                && diagnostic.disposition() == ProviderDiagnosticDisposition::IgnoredOptional
        }));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, ProviderEvent::TransportEnded { .. }))
                .count(),
            1
        );
        let terminals = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::Terminal { terminal, .. } => Some(terminal),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(terminals.len(), 1);
        assert_eq!(terminals[0].outcome(), ModelAttemptOutcome::Completed);
        let observations = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::UsageObserved { usage, .. } => Some(usage),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(observations.len(), 1);
        let usage = observations[0];
        assert_eq!(usage.source(), UsageSource::ProviderReported);
        assert_eq!(usage.finality(), UsageFinality::Final);
        assert_eq!(usage.input_tokens(), Some(20));
        assert_eq!(usage.output_tokens(), Some(30_000));
        assert_eq!(usage.total_tokens(), Some(30_020));
        eprintln!(
            "{label}: item_bytes={text_bytes} continuation_bytes={continuation_bytes} footprint={footprint} limit={limit} diagnostics={} adapter_terminal=completed usage=input:20,output:30000,total:30020",
            diagnostics.len()
        );
        (usage.clone(), footprint)
    }

    struct CheckedProvider {
        inner: ScriptedNativeProvider,
        label: &'static str,
        text_bytes: usize,
        limit: usize,
        over_limit: bool,
        diagnostic_count: usize,
        usage: Option<ProviderUsage>,
        footprint: Option<usize>,
    }

    impl ProviderPort for CheckedProvider {
        fn send(
            &mut self,
            request: ProviderRequest,
        ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
            let attempt_id = request.attempt_id().clone();
            let events = self.inner.send(request)?;
            let (usage, footprint) = check_normalized(
                &events,
                &attempt_id,
                self.label,
                self.text_bytes,
                self.limit,
                self.over_limit,
                self.diagnostic_count,
            );
            self.usage = Some(usage);
            self.footprint = Some(footprint);
            Ok(events)
        }

        fn cancel(
            &mut self,
            attempt_id: &ModelAttemptId,
        ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
            self.inner.cancel(attempt_id)
        }
    }

    for (label, text_bytes, over_limit, diagnostic_count) in [
        ("control", 65_000, false, 0),
        ("over_limit", 65_536, true, 33),
    ] {
        let directory = TestDirectory::new(label);
        let database = directory.path().join("runtime.db");
        let session_id = SessionId::new(format!("capacity-{label}")).unwrap();
        let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
        let mut driver = RuntimeDriver::default();
        let limit = codepursuit_core::MAX_RESPONSE_REPLAY_BYTES;
        let wire = response(text_bytes, diagnostic_count);
        assert!(wire.len() < 16 * 1024 * 1024);
        let mut provider = CheckedProvider {
            inner: ScriptedNativeProvider::new(
                Box::new(OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap()),
                vec![NativeExchange {
                    chunks: vec![wire],
                    transport_end: NativeTransportEnd::CleanEof,
                }],
            ),
            label,
            text_bytes,
            limit,
            over_limit,
            diagnostic_count,
            usage: None,
            footprint: None,
        };
        let mut ids = DeterministicIds::new(format!("capacity-{label}")).unwrap();
        let mut planner = FakeToolPlanner::single(
            "read_file",
            ARGUMENTS,
            vec!["workspace:README.md".to_owned()],
            Vec::new(),
            EffectId::new(format!("capacity-{label}-effect")).unwrap(),
            EffectRecovery::ManualRecovery,
        );
        let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
        let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
        let turn_id = TurnId::new(format!("capacity-{label}-turn")).unwrap();

        if !over_limit {
            let RuntimeStep::ProviderDispatch {
                attempt_id,
                request,
            } = driver
                .start_turn_step(&mut journal, &mut ids, turn_id, "read the file")
                .unwrap()
            else {
                panic!("control must dispatch a Provider request");
            };
            let completion = provider.send(request);
            let _step = driver
                .complete_provider_dispatch(
                    &mut journal,
                    &mut planner,
                    &mut authorizer,
                    &mut approval,
                    &mut ids,
                    attempt_id,
                    completion,
                )
                .unwrap();
            let usage = provider.usage.as_ref().expect("normalizer reported usage");
            let attempt = journal.projection().current_attempt().unwrap();
            assert_eq!(attempt.outcome(), Some(ModelAttemptOutcome::Completed));
            assert_eq!(attempt.response_rejection(), None);
            assert_eq!(attempt.usage(), std::slice::from_ref(usage));
            assert_eq!(attempt.tool_calls().len(), 1);
            assert_eq!(
                attempt.tool_calls()[0].tool_call_id().as_str(),
                "capacity-call"
            );
            assert_eq!(
                journal
                    .records()
                    .iter()
                    .flat_map(|transaction| transaction.events())
                    .filter(|record| matches!(
                        record.event(),
                        ReducerEvent::ToolProposalRecorded { .. }
                    ))
                    .count(),
                1
            );
            continue;
        }

        let rejected_turn_id = turn_id.clone();
        let mut executor = FakeEffectExecutor::scripted(Vec::new());
        assert_eq!(
            driver
                .run_turn(
                    &mut journal,
                    &mut provider,
                    &mut planner,
                    &mut authorizer,
                    &mut approval,
                    &mut executor,
                    &mut ids,
                    turn_id,
                    "read the file",
                )
                .unwrap(),
            TurnTerminalState::Failed
        );
        let expected_usage = provider.usage.clone().expect("normalizer reported usage");
        let rejection = ResponseRejection::ReplayCapacityExceeded {
            actual_bytes: provider.footprint.expect("normalizer measured footprint"),
            limit_bytes: limit,
        };
        assert_eq!(provider.inner.cursor, 1);
        assert_eq!(planner.call_count(), 0);
        assert_eq!(executor.call_count(), 0);
        let attempt = journal.projection().current_attempt().unwrap();
        assert_eq!(attempt.outcome(), Some(ModelAttemptOutcome::Completed));
        assert_eq!(
            attempt.terminal_detail().unwrap().outcome(),
            ModelAttemptOutcome::Completed
        );
        assert_eq!(attempt.response_rejection(), Some(rejection));
        assert!(attempt.tool_calls().is_empty());
        assert!(attempt.assistant_items().is_empty());
        let rejected_attempt_id = attempt.id().clone();
        assert!(
            !journal
                .records()
                .iter()
                .flat_map(|transaction| transaction.events())
                .any(|record| matches!(
                    record.event(),
                    ReducerEvent::ToolProposalRecorded { .. }
                        | ReducerEvent::AssistantItemCommitted { .. }
                ))
        );
        assert!(!journal.ledger().iter().any(|entry| matches!(
            entry,
            SemanticLedgerEntry::FinalAssistantItemCommitted { .. }
        )));
        let transaction =
            journal
                .records()
                .iter()
                .find(|transaction| {
                    transaction.events().iter().any(|record| matches!(
                record.event(),
                ReducerEvent::ProviderResponseRejectionRecorded { rejection: observed, .. }
                    if *observed == rejection
            ))
                })
                .expect("rejection must be durably recorded");
        let rejection_entry = SemanticLedgerEntry::ProviderResponseRejectionRecorded {
            turn_id: rejected_turn_id,
            attempt_id: rejected_attempt_id,
            rejection,
        };
        assert_eq!(transaction.ledger(), std::slice::from_ref(&rejection_entry));
        for matches_event in [
            transaction.events().iter().any(|record| {
                matches!(record.event(),
                ReducerEvent::ProviderUsageRecorded { usage, .. } if usage == &expected_usage)
            }),
            transaction.events().iter().any(|record| {
                matches!(record.event(),
                ReducerEvent::ProviderTerminalDetailRecorded { terminal, .. }
                    if terminal.outcome() == ModelAttemptOutcome::Completed)
            }),
            transaction.events().iter().any(|record| {
                matches!(record.event(), ReducerEvent::ProviderTransportEnded { .. })
            }),
            transaction.events().iter().any(|record| {
                matches!(
                    record.event(),
                    ReducerEvent::ModelAttemptTerminalRecorded {
                        outcome: ModelAttemptOutcome::Completed,
                        ..
                    }
                )
            }),
            transaction
                .events()
                .iter()
                .any(|record| matches!(record.event(), ReducerEvent::TurnFailed { .. })),
        ] {
            assert!(
                matches_event,
                "all rejection facts and Turn failure belong to one transaction"
            );
        }
        let rejection_index = journal
            .ledger()
            .iter()
            .position(|entry| entry == &rejection_entry)
            .unwrap() as u64;
        let follow_up_turn = TurnId::new(format!("capacity-{label}-follow-up")).unwrap();
        let mut direct_ledger = journal.ledger().to_vec();
        direct_ledger.push(SemanticLedgerEntry::UserInputAccepted {
            turn_id: follow_up_turn.clone(),
            source: TurnInputSource::User,
            input: "continue after rejection".to_owned(),
            attachments: Vec::new(),
        });
        let direct_context = ContextCompiler::default()
            .compile(journal.projection().context_epoch(), &direct_ledger)
            .unwrap();
        let direct_fact = rejection_fact(&direct_context, rejection_index, rejection);
        let saved_usage = attempt.usage().to_vec();
        let saved_record_count = journal.records().len();
        drop(journal);

        let mut reopened = SqliteRuntimeJournal::open(&database, session_id).unwrap();
        let attempt = reopened.projection().current_attempt().unwrap();
        assert_eq!(attempt.outcome(), Some(ModelAttemptOutcome::Completed));
        assert_eq!(
            attempt.terminal_detail().unwrap().outcome(),
            ModelAttemptOutcome::Completed
        );
        assert_eq!(attempt.response_rejection(), Some(rejection));
        assert_eq!(attempt.usage(), saved_usage.as_slice());
        assert!(attempt.tool_calls().is_empty());
        assert!(attempt.assistant_items().is_empty());
        assert_eq!(reopened.records().len(), saved_record_count);
        assert!(
            !reopened
                .records()
                .iter()
                .flat_map(|transaction| transaction.events())
                .any(|record| matches!(
                    record.event(),
                    ReducerEvent::ToolProposalRecorded { .. }
                        | ReducerEvent::AssistantItemCommitted { .. }
                ))
        );
        assert!(!reopened.ledger().iter().any(|entry| matches!(
            entry,
            SemanticLedgerEntry::FinalAssistantItemCommitted { .. }
        )));
        assert!(matches!(
            driver
                .recover_turn_step(
                    &mut reopened,
                    &mut planner,
                    &mut authorizer,
                    &mut approval,
                    &mut ids
                )
                .unwrap(),
            RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Failed))
        ));
        assert_eq!(provider.inner.cursor, 1);
        assert_eq!(planner.call_count(), 0);
        assert_eq!(executor.call_count(), 0);
        let reopened_usage = reopened.projection().current_attempt().unwrap().usage();
        eprintln!(
            "{label}: local_reason=replay_capacity_exceeded attempt_outcome=completed saved_usage_count={} reopened_usage_count={} tool_proposals=0 planner=0 executor=0",
            saved_usage.len(),
            reopened_usage.len()
        );

        // A complete Provider response reported final usage even though its output was rejected locally.
        assert_eq!(reopened_usage, std::slice::from_ref(&expected_usage));

        let RuntimeStep::ProviderDispatch { request, .. } = driver
            .start_turn_step(
                &mut reopened,
                &mut ids,
                follow_up_turn,
                "continue after rejection",
            )
            .unwrap()
        else {
            panic!("the follow-up must dispatch a Provider request");
        };
        let ProviderRequest::Start { context, .. } = &request else {
            panic!("the follow-up must start a new Provider attempt");
        };
        assert_eq!(
            rejection_fact(context, rejection_index, rejection),
            direct_fact
        );
        assert_eq!(context, &direct_context);
        provider
            .inner
            .adapter
            .encode_request(&request, None)
            .expect("the reopened follow-up must encode for the native Provider");
        let user_messages = context
            .fragments()
            .iter()
            .filter(|fragment| fragment.kind() == ContextFragmentKind::UserInput)
            .map(|fragment| match fragment.content() {
                ContextFragmentContent::Text(text) => text.as_str(),
                _ => panic!("the fixture uses text-only user messages"),
            })
            .collect::<Vec<_>>();
        assert_eq!(user_messages, ["read the file", "continue after rejection"]);
        assert!(!context.fragments().iter().any(|fragment| matches!(
            fragment.kind(),
            ContextFragmentKind::AssistantText | ContextFragmentKind::ToolCall
        )));
    }
}

#[test]
fn openai_multi_message_compaction_uses_accepted_message_order() {
    let directory = TestDirectory::new("openai-multi-message-compaction");
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new("openai-multi-message-compaction-session").unwrap();
    let mut journal = SqliteRuntimeJournal::create(&database, session_id).unwrap();
    let mut ids = DeterministicIds::new("openai-multi-message-compaction").unwrap();
    let mut driver = RuntimeDriver::default();
    let mut planner = FakeToolPlanner::ordered("unused", "{}", Vec::new(), Vec::new(), Vec::new());
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Denied);
    let mut approval = ScriptedApproval::new(ApprovalDecision::Deny);
    let adapter = OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap();
    let response = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"resp-compaction-messages","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"compaction-message-one","type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.content_part.added","item_id":"compaction-message-one","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        json!({"type":"response.output_text.delta","item_id":"compaction-message-one","output_index":0,"content_index":0,"delta":"commentary"}),
        json!({"type":"response.output_text.done","item_id":"compaction-message-one","output_index":0,"content_index":0,"text":"commentary"}),
        json!({"type":"response.content_part.done","item_id":"compaction-message-one","output_index":0,"content_index":0,"part":{"type":"output_text","text":"commentary","annotations":[]}}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"compaction-message-one","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"commentary"}]}}),
        json!({"type":"response.output_item.added","output_index":1,"item":{"id":"compaction-message-two","type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.content_part.added","item_id":"compaction-message-two","output_index":1,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        json!({"type":"response.output_text.delta","item_id":"compaction-message-two","output_index":1,"content_index":0,"delta":"final"}),
        json!({"type":"response.output_text.done","item_id":"compaction-message-two","output_index":1,"content_index":0,"text":"final"}),
        json!({"type":"response.content_part.done","item_id":"compaction-message-two","output_index":1,"content_index":0,"part":{"type":"output_text","text":"final","annotations":[]}}),
        json!({"type":"response.output_item.done","output_index":1,"item":{"id":"compaction-message-two","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"final"}]}}),
        json!({"type":"response.completed","response":{"id":"resp-compaction-messages","object":"response","status":"completed","output":[
            {"id":"compaction-message-one","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"commentary"}]},
            {"id":"compaction-message-two","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"final"}]}
        ]}}),
    ]);
    let RuntimeStep::ProviderDispatch {
        attempt_id,
        request: _,
    } = driver
        .start_turn_step(
            &mut journal,
            &mut ids,
            TurnId::new("openai-compaction-turn").unwrap(),
            "summarize the conversation",
        )
        .unwrap()
    else {
        panic!("a new turn must dispatch its first Provider request")
    };
    let first_events = adapter.normalize(
        &attempt_id,
        &[response.as_bytes().to_vec()],
        NativeTransportEnd::CleanEof,
    );
    assert!(matches!(
        driver
            .complete_provider_dispatch(
                &mut journal,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut ids,
                attempt_id,
                Ok(first_events),
            )
            .unwrap(),
        RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Committed))
    ));

    // Seed an earlier compaction so the second completed turn has a distinct
    // user tail that can request a real context-compaction exchange.
    driver
        .compact_context(&mut journal, &mut ids, 1, "seed summary")
        .unwrap();
    let RuntimeStep::ProviderDispatch {
        attempt_id,
        request: _,
    } = driver
        .start_turn_step(
            &mut journal,
            &mut ids,
            TurnId::new("openai-compaction-follow-up").unwrap(),
            "summarize the second exchange",
        )
        .unwrap()
    else {
        panic!("the follow-up turn must dispatch its Provider request")
    };
    let second_events = adapter.normalize(
        &attempt_id,
        &[response.as_bytes().to_vec()],
        NativeTransportEnd::CleanEof,
    );
    assert!(matches!(
        driver
            .complete_provider_dispatch(
                &mut journal,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut ids,
                attempt_id,
                Ok(second_events),
            )
            .unwrap(),
        RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Committed))
    ));

    let (prepared, _) = driver
        .prepare_context_compaction(&journal, &mut ids, None)
        .unwrap();
    let compaction_events = adapter.normalize(
        prepared.attempt_id(),
        &[response.into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    driver
        .complete_context_compaction(
            &mut journal,
            &mut ids,
            prepared,
            Ok(compaction_events),
            None,
            None,
        )
        .unwrap();
    let summary = journal
        .ledger()
        .iter()
        .rev()
        .find_map(|entry| match entry {
            SemanticLedgerEntry::ContextSummaryCommitted { summary } => Some(summary.text()),
            _ => None,
        })
        .expect("multi-message compaction must commit a summary");
    assert_eq!(summary, "commentary\n\nfinal");
}

#[test]
fn anthropic_messages_native_fixture_round_trips_through_runtime_and_sqlite() {
    let tool = anthropic_sse(vec![
        json!({"type":"message_start","message":{"id":"msg-tool","type":"message","role":"assistant","content":[],"model":"anthropic-fixture-model-v1","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":10,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call-1","name":"read_file","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"README.md\"}"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":4}}),
        json!({"type":"message_stop"}),
    ]);
    let assistant = anthropic_sse(vec![
        json!({"type":"message_start","message":{"id":"msg-final","type":"message","role":"assistant","content":[],"model":"anthropic-fixture-model-v1","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":20,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"done 🧶"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}),
        json!({"type":"message_stop"}),
    ]);
    assert_native_runtime_roundtrip(
        "anthropic",
        Box::new(AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap()),
        &tool,
        &assistant,
    );
}

const A121_NATIVE_SIGNATURE: &str = "A121-ANTHROPIC-SIGNATURE";
const A121_NATIVE_SKILL: &str =
    "---\nname: review\ndescription: Review project files.\n---\nA121 NATIVE PROJECT SKILL BODY\n";

struct A121NativeSkillProvider {
    inner: ScriptedNativeProvider,
    corrupt_skill: Option<PathBuf>,
}

impl ProviderPort for A121NativeSkillProvider {
    fn send(
        &mut self,
        request: ProviderRequest,
    ) -> Result<Vec<codepursuit_core::ProviderEvent>, RuntimePortError> {
        self.inner
            .adapter
            .encode_request(&request, None)
            .expect("the real Anthropic encoder must accept every dispatched request");
        if let Some(path) = self.corrupt_skill.take() {
            std::fs::write(path, "not YAML frontmatter\n").unwrap();
        }
        self.inner.send(request)
    }

    fn cancel(
        &mut self,
        _: &ModelAttemptId,
    ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
        Ok(ProviderCancellationOutcome::LocalTransportAborted)
    }
}

impl CancellableProviderPort for A121NativeSkillProvider {
    type Cancellation = ProcessCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        ProcessCancellation::default()
    }

    fn set_tool_directory(
        &mut self,
        tools: Vec<codepursuit_providers::ProviderToolDefinition>,
    ) -> Result<(), RuntimePortError> {
        self.inner
            .adapter
            .set_tool_directory(tools)
            .map_err(|error| RuntimePortError::new(error.to_string()))
    }
}

fn a121_native_skill_provider(
    target: ProviderTargetV1,
    call_id: &str,
    corrupt_skill: Option<PathBuf>,
) -> A121NativeSkillProvider {
    // No visible assistant text: the normalizer must still create the signed native carrier.
    let tool = anthropic_sse(vec![
        json!({"type":"message_start","message":{"id":format!("{call_id}-message"),"type":"message","role":"assistant","content":[],"model":target.model().as_str(),"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":10,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":A121_NATIVE_SIGNATURE}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":call_id,"name":"skill_read","input":{}}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"name\":\"review\"}"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":4}}),
        json!({"type":"message_stop"}),
    ]);
    let final_response = anthropic_sse(vec![
        json!({"type":"message_start","message":{"id":format!("{call_id}-final"),"type":"message","role":"assistant","content":[],"model":target.model().as_str(),"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":20,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"A121 native round complete"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}),
        json!({"type":"message_stop"}),
    ]);
    let skill_tool = codepursuit_providers::ProviderToolDefinition::new(
        "skill.read",
        "Read the named Skill document.",
        json!({
            "type":"object",
            "properties":{"name":{"type":"string"}},
            "required":["name"],
            "additionalProperties":false
        }),
    )
    .unwrap();
    let adapter = AnthropicMessagesAdapter::new(target)
        .unwrap()
        .tools(vec![skill_tool]);
    A121NativeSkillProvider {
        inner: ScriptedNativeProvider::new(
            Box::new(adapter),
            [tool, final_response]
                .into_iter()
                .map(|response| NativeExchange {
                    chunks: vec![response.into_bytes()],
                    transport_end: NativeTransportEnd::CleanEof,
                })
                .collect(),
        ),
        corrupt_skill,
    }
}

fn a121_native_cli(
    runtime: &mut SessionRuntime,
    provider: &mut A121NativeSkillProvider,
    prompt: &str,
) -> (RunExit, String) {
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        runtime,
        provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        CliOptions {
            prompt: Some(prompt.to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    (
        exit,
        format!(
            "{}\n{}",
            String::from_utf8(output).unwrap(),
            String::from_utf8(diagnostics).unwrap()
        ),
    )
}

#[test]
fn a121_anthropic_skill_load_failure_reopens_and_encodes_repaired_start() {
    const TEST: &str = "a121_anthropic_skill_load_failure_reopens_and_encodes_repaired_start";
    const FAILED_CALL: &str = "a121-native-failed-skill";
    const REPAIRED_CALL: &str = "a121-native-repaired-skill";
    const LOAD_ERROR: &str = "YAML frontmatter must start with ---";
    if std::env::var_os("CODEPURSUIT_A121_NATIVE_CHILD").is_none() {
        let directory = TestDirectory::new("a121-native-xdg");
        let xdg = directory.path().join("xdg");
        std::fs::create_dir(&xdg).unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([TEST, "--exact", "--nocapture"])
            .env("XDG_CONFIG_HOME", &xdg)
            .env("CODEPURSUIT_A121_NATIVE_CHILD", "1")
            .env(
                "CODEPURSUIT_A121_NATIVE_CREDENTIAL",
                "synthetic-a121-test-token",
            )
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let directory = TestDirectory::new("a121-native-skill");
    let workspace = directory.path().join("workspace");
    let skill_dir = workspace.join(".agents/skills/review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    let skill_path = skill_dir.join("SKILL.md");
    std::fs::write(&skill_path, A121_NATIVE_SKILL).unwrap();
    let database = directory.path().join("runtime.db");
    let session = SessionId::new("a121-native-skill-session").unwrap();
    let config = json!({
        "schema_version":2,
        "database_path":&database,
        "workspace_root":&workspace,
        "workspace_id":"a121-native-skill-workspace",
        "session_id":session.as_str(),
        "provider":{
            "kind":"anthropic", "origin":"https://anthropic.fixture.invalid", "base_path":"/v1",
            "destination_fingerprint":"anthropic-destination-v1", "account_profile":"anthropic-fixture-profile",
            "api_revision":"2026-08-19", "model":"anthropic-fixture-model-v1",
            "transport_options_fingerprint":"anthropic-transport-v1", "api_surface":"messages",
            "credential_env":"CODEPURSUIT_A121_NATIVE_CREDENTIAL"
        },
        "builtin_policy":"read_only", "approval_policy":"allow_once", "instruction_policy":"agents",
        "egress":{"expires_at_unix_ms":u64::MAX}
    }).to_string();
    let parsed = ProductConfig::from_json(&config).unwrap();
    let target = parsed.provider_target().clone();
    let mut product =
        Product::open_or_create(parsed, ProcessCancellation::default(), |_| {}).unwrap();
    let mut first =
        a121_native_skill_provider(target.clone(), FAILED_CALL, Some(skill_path.clone()));
    let (first_exit, first_visible) =
        a121_native_cli(product.parts_mut().0, &mut first, "Read the review Skill");
    let first_turn = product
        .parts_mut()
        .0
        .projection()
        .current_turn()
        .unwrap()
        .clone();
    drop(product);
    let first_ledger = {
        let journal = SqliteRuntimeJournal::open_read_only(&database, session.clone()).unwrap();
        journal.ledger().to_vec()
    };
    let (carrier_attempt, carrier_item, continuation) = first_ledger
        .iter()
        .find_map(|entry| match entry {
            SemanticLedgerEntry::FinalAssistantItemCommitted {
                turn_id,
                attempt_id,
                assistant_item_id,
                text,
                continuation: Some(continuation),
            } if turn_id == first_turn.id() && text.is_empty() => Some((
                attempt_id.clone(),
                assistant_item_id.clone(),
                continuation.clone(),
            )),
            _ => None,
        })
        .expect("the actual Anthropic normalizer must commit its textless carrier");
    let carrier: Value = serde_json::from_str(continuation.as_str()).unwrap();
    assert_eq!(carrier["schema"], "skein.anthropic.messages.content.v1");
    assert_eq!(carrier["attemptId"], carrier_attempt.as_str());
    assert_eq!(carrier["assistantItemId"], carrier_item.as_str());
    assert_eq!(carrier["content"][0]["signature"], A121_NATIVE_SIGNATURE);
    assert_eq!(carrier["content"][1]["id"], FAILED_CALL);
    assert_eq!(carrier["content"][1]["input"], json!({"name":"review"}));
    assert_eq!(carrier["toolUses"][0]["canonicalId"], FAILED_CALL);
    assert_eq!(carrier["toolUses"][0]["canonicalName"], "skill.read");
    assert_eq!(carrier["toolUses"][0]["blockIndex"], 1);

    std::fs::write(&skill_path, A121_NATIVE_SKILL).unwrap();
    let mut reopened = Product::open_existing(
        ProductConfig::from_json(&config).unwrap(),
        session.clone(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    assert_eq!(
        reopened.parts_mut().0.projection().current_turn(),
        Some(&first_turn)
    );
    let mut repaired = a121_native_skill_provider(target, REPAIRED_CALL, None);
    let (repaired_exit, repaired_visible) = a121_native_cli(
        reopened.parts_mut().0,
        &mut repaired,
        "Read the repaired review Skill",
    );
    let repaired_turn = reopened
        .parts_mut()
        .0
        .projection()
        .current_turn()
        .unwrap()
        .clone();
    drop(reopened);

    assert_eq!(first_exit, RunExit::Success, "{first_visible}");
    assert_eq!(first_turn.terminal(), Some(TurnTerminalState::Committed));
    assert!(first_visible.contains(LOAD_ERROR), "{first_visible}");
    assert!(
        first_visible.contains(".agents/skills/review/SKILL.md"),
        "{first_visible}"
    );
    assert_eq!(first.inner.transcript.len(), 2);
    assert!(matches!(
        first.inner.transcript[0],
        ProviderRequest::Start { .. }
    ));
    assert!(matches!(
        first.inner.transcript[1],
        ProviderRequest::Continue { .. }
    ));
    assert_eq!(repaired_exit, RunExit::Success, "{repaired_visible}");
    assert_eq!(repaired_turn.terminal(), Some(TurnTerminalState::Committed));
    assert_ne!(repaired_turn.id(), first_turn.id());
    assert_eq!(repaired.inner.transcript.len(), 2);
    assert!(matches!(
        repaired.inner.transcript[0],
        ProviderRequest::Start { .. }
    ));

    let journal = SqliteRuntimeJournal::open_read_only(&database, session).unwrap();
    assert!(journal.ledger().starts_with(&first_ledger));
    for (turn, call_id, outcome, expected) in [
        (&first_turn, FAILED_CALL, EffectOutcome::Failed, LOAD_ERROR),
        (
            &repaired_turn,
            REPAIRED_CALL,
            EffectOutcome::Applied,
            "A121 NATIVE PROJECT SKILL BODY",
        ),
    ] {
        assert_eq!(turn.attempts().len(), 2);
        assert!(
            turn.attempts().iter().all(|attempt| attempt.outcome()
                == Some(codepursuit_core::ModelAttemptOutcome::Completed))
        );
        let call = &turn.attempts()[0].tool_calls()[0];
        assert_eq!(call.tool_call_id().as_str(), call_id);
        assert_eq!(call.authorization(), Some(AuthorizationDecision::Allowed));
        assert_eq!(call.effects().len(), 1);
        assert_eq!(
            call.effects()[0].phase(),
            codepursuit_core::ToolEffectPhase::OutcomeRecorded(outcome)
        );
        let Some(CanonicalToolOutcome::Effect(effect)) = call.committed_outcome() else {
            panic!("a real Skill read must commit its effect result")
        };
        assert_eq!(effect.outcome, outcome);
        assert_eq!(&effect.effect_id, call.effects()[0].effect_id());
        assert!(
            effect
                .result
                .as_ref()
                .unwrap()
                .content()
                .as_str()
                .contains(expected)
        );
        let starts = journal
            .records()
            .iter()
            .flat_map(|record| record.events())
            .filter(|record| {
                matches!(
                    record.event(),
                    ReducerEvent::ToolEffectExecutionStarted { tool_call_id, effect_id, .. }
                        if tool_call_id.as_str() == call_id && effect_id == &effect.effect_id
                )
            })
            .count();
        assert_eq!(starts, 1);
    }

    let failed_outcome = first_turn.attempts()[0].tool_calls()[0]
        .committed_outcome()
        .unwrap();
    for request in [&first.inner.transcript[1], &repaired.inner.transcript[0]] {
        let context = match request {
            ProviderRequest::Start { context, .. } | ProviderRequest::Continue { context, .. } => {
                context
            }
            ProviderRequest::NativeContinuation { .. } => {
                panic!("the Anthropic request must have canonical context")
            }
        };
        assert!(context.fragments().iter().any(|fragment| {
            matches!(
                fragment.content(),
                ContextFragmentContent::AssistantMessage {
                    attempt_id, assistant_item_id, continuation: Some(replayed), ..
                } if attempt_id == &carrier_attempt
                    && assistant_item_id == &carrier_item
                    && replayed == &continuation
            )
        }));
        assert!(context.fragments().iter().any(|fragment| {
            matches!(
                fragment.content(),
                ContextFragmentContent::ToolCall { attempt_id, tool_call_id, operation, .. }
                    if attempt_id == &carrier_attempt
                        && tool_call_id.as_str() == FAILED_CALL
                        && operation == "skill.read"
            )
        }));
        assert!(context.fragments().iter().any(|fragment| {
            matches!(
                fragment.content(),
                ContextFragmentContent::ToolOutcome { attempt_id, tool_call_id, outcome, .. }
                    if attempt_id == &carrier_attempt
                        && tool_call_id.as_str() == FAILED_CALL
                        && outcome == failed_outcome
            )
        }));
    }
    assert!(!first_visible.contains(A121_NATIVE_SIGNATURE));
    assert!(!repaired_visible.contains(A121_NATIVE_SIGNATURE));
}

#[test]
fn anthropic_native_thinking_multi_call_runtime_reopens_and_replays_effects_once() {
    const THINKING_SIGNATURE: &str = "ANTHROPIC-SIGNATURE-CANARY";
    const REDACTED_THINKING: &str = "ANTHROPIC-REDACTED-CANARY";
    const TOOL_PREFACE: &str = "I will inspect both files.";
    const FINAL_TEXT: &str = "Both Anthropic files were inspected.";
    const OUTPUT_A: &str = "PUBLIC-ANTHROPIC-A";
    const OUTPUT_B: &str = "PUBLIC-ANTHROPIC-B";
    const GUIDANCE: &str = "Compare the two files before answering.";

    let directory = TestDirectory::new("anthropic-native-thinking-multi-call");
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new("anthropic-native-thinking-multi-call-session").unwrap();
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    let tool_response = anthropic_sse(vec![
        json!({
            "type":"message_start",
            "message":{
                "id":"anthropic-thinking-tool",
                "type":"message",
                "role":"assistant",
                "content":[],
                "model":"anthropic-fixture-model-v1",
                "stop_reason":null,
                "stop_sequence":null,
                "usage":{"input_tokens":42,"output_tokens":1}
            }
        }),
        json!({
            "type":"content_block_start",
            "index":0,
            "content_block":{
                "type":"thinking",
                "thinking":"",
                "signature":""
            }
        }),
        json!({
            "type":"content_block_delta",
            "index":0,
            "delta":{"type":"thinking_delta","thinking":""}
        }),
        json!({
            "type":"content_block_delta",
            "index":0,
            "delta":{"type":"signature_delta","signature":THINKING_SIGNATURE}
        }),
        json!({"type":"content_block_stop","index":0}),
        json!({
            "type":"content_block_start",
            "index":1,
            "content_block":{"type":"redacted_thinking","data":REDACTED_THINKING}
        }),
        json!({"type":"content_block_stop","index":1}),
        json!({
            "type":"content_block_start",
            "index":2,
            "content_block":{"type":"text","text":""}
        }),
        json!({
            "type":"content_block_delta",
            "index":2,
            "delta":{"type":"text_delta","text":"I will inspect "}
        }),
        json!({
            "type":"content_block_delta",
            "index":2,
            "delta":{"type":"text_delta","text":"both files."}
        }),
        json!({"type":"content_block_stop","index":2}),
        json!({
            "type":"content_block_start",
            "index":3,
            "content_block":{"type":"tool_use","id":"anthropic-call-a","name":"read_file","input":{}}
        }),
        json!({
            "type":"content_block_delta",
            "index":3,
            "delta":{"type":"input_json_delta","partial_json":"{\"path\":\"A"}
        }),
        json!({
            "type":"content_block_delta",
            "index":3,
            "delta":{"type":"input_json_delta","partial_json":".txt\"}"}
        }),
        json!({"type":"content_block_stop","index":3}),
        json!({
            "type":"content_block_start",
            "index":4,
            "content_block":{"type":"tool_use","id":"anthropic-call-b","name":"read_file","input":{}}
        }),
        json!({
            "type":"content_block_delta",
            "index":4,
            "delta":{"type":"input_json_delta","partial_json":"{\"path\":\"B"}
        }),
        json!({
            "type":"content_block_delta",
            "index":4,
            "delta":{"type":"input_json_delta","partial_json":".txt\"}"}
        }),
        json!({"type":"content_block_stop","index":4}),
        json!({
            "type":"message_delta",
            "delta":{"stop_reason":"tool_use"},
            "usage":{"output_tokens":12}
        }),
        json!({"type":"message_stop"}),
    ]);
    let final_response = anthropic_sse(vec![
        json!({
            "type":"message_start",
            "message":{
                "id":"anthropic-thinking-final",
                "type":"message",
                "role":"assistant",
                "content":[],
                "model":"anthropic-fixture-model-v1",
                "stop_reason":null,
                "stop_sequence":null,
                "usage":{"input_tokens":64,"output_tokens":1}
            }
        }),
        json!({
            "type":"content_block_start",
            "index":0,
            "content_block":{"type":"text","text":""}
        }),
        json!({
            "type":"content_block_delta",
            "index":0,
            "delta":{"type":"text_delta","text":FINAL_TEXT}
        }),
        json!({"type":"content_block_stop","index":0}),
        json!({
            "type":"message_delta",
            "delta":{"stop_reason":"end_turn"},
            "usage":{"output_tokens":8}
        }),
        json!({"type":"message_stop"}),
    ]);

    let mut tool_bytes = tool_response.into_bytes();
    let signature_start = tool_bytes
        .windows(THINKING_SIGNATURE.len())
        .position(|window| window == THINKING_SIGNATURE.as_bytes())
        .expect("the signature fixture must contain its complete opaque value");
    let split_at = signature_start + "ANTHROPIC-SI".len();
    let split_tail = tool_bytes.split_off(split_at);
    let mut provider = ScriptedNativeProvider::new(
        Box::new(AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap()),
        vec![NativeExchange {
            chunks: vec![tool_bytes, split_tail],
            transport_end: NativeTransportEnd::CleanEof,
        }],
    );
    let mut planner = TwoCallPlanner::default();
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut executor = FakeEffectExecutor::scripted(vec![
        FakeEffectStep::returned(EffectOutcome::Applied, OUTPUT_A),
        FakeEffectStep::returned(EffectOutcome::Applied, OUTPUT_B),
    ]);
    let mut ids = DeterministicIds::new("anthropic-native-thinking-multi-call-runtime").unwrap();
    let mut driver = RuntimeDriver::default();
    let turn_id = TurnId::new("anthropic-native-thinking-multi-call-turn").unwrap();

    let RuntimeStep::ProviderDispatch {
        attempt_id,
        request,
    } = driver
        .start_turn_step(
            &mut journal,
            &mut ids,
            turn_id.clone(),
            "inspect A.txt and B.txt, then report",
        )
        .unwrap()
    else {
        panic!("a new Turn dispatches the first Provider request")
    };
    provider
        .adapter
        .encode_request(&request, None)
        .expect("the initial Anthropic request must encode");
    let tool_attempt_id = attempt_id.clone();
    let first_events = provider.send(request).unwrap();
    let RuntimeStep::EffectDispatch(first_dispatch) = driver
        .complete_provider_dispatch(
            &mut journal,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut ids,
            attempt_id,
            Ok(first_events),
        )
        .unwrap()
    else {
        panic!("the first Anthropic Tool call must reach its effect")
    };
    let first_request = first_dispatch.request();
    let first_tool_call_id = first_request.intent().tool_call_id().clone();
    let first_intent_digest = first_request.intent().digest().clone();
    let first_effect_id = first_request.effect().effect_id().clone();
    let first_completion = executor.execute(*first_dispatch).unwrap();
    let RuntimeStep::EffectDispatch(second_dispatch) = driver
        .complete_effect_dispatch(
            &mut journal,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut ids,
            tool_attempt_id.clone(),
            first_tool_call_id,
            first_intent_digest,
            first_effect_id,
            Ok(first_completion),
            Ok(None),
        )
        .unwrap()
    else {
        panic!("the second Anthropic Tool call must follow the first effect")
    };
    let second_request = second_dispatch.request();
    let second_tool_call_id = second_request.intent().tool_call_id().clone();
    let second_intent_digest = second_request.intent().digest().clone();
    let second_effect_id = second_request.effect().effect_id().clone();
    let second_completion = executor.execute(*second_dispatch).unwrap();
    driver
        .admit_turn_guidance(
            &journal,
            CommandId::new("anthropic-guidance-command").unwrap(),
            turn_id.clone(),
            GUIDANCE.to_owned(),
        )
        .expect("guidance is accepted while the final Tool effect is running");
    let RuntimeStep::ProviderDispatch {
        attempt_id: next_attempt_id,
        request: next_request @ ProviderRequest::Continue { .. },
    } = driver
        .complete_effect_dispatch(
            &mut journal,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut ids,
            tool_attempt_id.clone(),
            second_tool_call_id,
            second_intent_digest,
            second_effect_id,
            Ok(second_completion),
            Ok(None),
        )
        .unwrap()
    else {
        panic!("both settled Anthropic effects must schedule a continuation")
    };
    let next_context_before_reopen = match &next_request {
        ProviderRequest::Continue { context, .. } => context.clone(),
        ProviderRequest::Start { .. } | ProviderRequest::NativeContinuation { .. } => {
            unreachable!("a settled Tool cycle must continue")
        }
    };
    assert_eq!(provider.transcript.len(), 1);
    assert_eq!(planner.calls.len(), 2);
    assert_eq!(authorizer.observed().len(), 2);
    assert_eq!(approval.observed().len(), 2);
    assert_eq!(executor.call_count(), 2);

    let context_call_ids = next_context_before_reopen
        .fragments()
        .iter()
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::ToolCall {
                turn_id,
                attempt_id,
                tool_call_id,
                ..
            } if attempt_id == &tool_attempt_id
                && turn_id.as_str() == "anthropic-native-thinking-multi-call-turn" =>
            {
                Some(tool_call_id.as_str().to_owned())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(context_call_ids, ["anthropic-call-a", "anthropic-call-b"]);
    let context_outcome_ids = next_context_before_reopen
        .fragments()
        .iter()
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::ToolOutcome {
                turn_id,
                attempt_id,
                tool_call_id,
                outcome,
                ..
            } if attempt_id == &tool_attempt_id
                && turn_id.as_str() == "anthropic-native-thinking-multi-call-turn" =>
            {
                assert!(matches!(
                    outcome,
                    CanonicalToolOutcome::Effect(effect)
                        if effect.outcome == EffectOutcome::Applied
                ));
                Some(tool_call_id.as_str().to_owned())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        context_outcome_ids,
        ["anthropic-call-a", "anthropic-call-b"]
    );
    let context_outcomes = next_context_before_reopen
        .fragments()
        .iter()
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::ToolOutcome {
                turn_id: observed_turn_id,
                attempt_id: observed_attempt_id,
                tool_call_id,
                outcome,
                ..
            } if observed_turn_id == &turn_id && observed_attempt_id == &tool_attempt_id => {
                let CanonicalToolOutcome::Effect(effect) = outcome else {
                    panic!("the fixture must retain each tool result as one effect outcome")
                };
                let Some(ToolResultContent::Text(text)) =
                    effect.result.as_ref().map(|result| result.content())
                else {
                    panic!("the fixture must retain each public tool result")
                };
                Some((tool_call_id.as_str().to_owned(), text.to_owned()))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        context_outcomes,
        vec![
            ("anthropic-call-a".to_owned(), OUTPUT_A.to_owned()),
            ("anthropic-call-b".to_owned(), OUTPUT_B.to_owned()),
        ]
    );
    assert_eq!(
        journal
            .ledger()
            .iter()
            .filter(|entry| matches!(
                entry,
                SemanticLedgerEntry::CanonicalToolOutcomeCommitted { .. }
            ))
            .count(),
        2
    );

    let carrier_fragment = next_context_before_reopen
        .fragments()
        .iter()
        .find(|fragment| {
            matches!(
                fragment.content(),
                ContextFragmentContent::AssistantMessage {
                    text,
                    continuation: Some(_),
                    ..
                } if text == TOOL_PREFACE
            )
        })
        .expect("the accepted Anthropic response must retain one private carrier");
    let ContextFragmentContent::AssistantMessage {
        turn_id,
        attempt_id,
        assistant_item_id,
        continuation: Some(continuation),
        ..
    } = carrier_fragment.content()
    else {
        unreachable!("the carrier fragment was matched above")
    };
    assert_eq!(
        turn_id.as_str(),
        "anthropic-native-thinking-multi-call-turn"
    );
    assert_eq!(attempt_id, &tool_attempt_id);
    let carrier: Value = serde_json::from_str(continuation.as_str()).unwrap();
    assert_eq!(carrier["attemptId"], tool_attempt_id.as_str());
    assert_eq!(carrier["assistantItemId"], assistant_item_id.as_str());
    assert_eq!(carrier["schema"], "skein.anthropic.messages.content.v1");
    let content = carrier["content"].as_array().unwrap();
    assert_eq!(content.len(), 5);
    assert_eq!(content[0]["type"], "thinking");
    assert_eq!(content[0]["thinking"], "");
    assert_eq!(content[0]["signature"], THINKING_SIGNATURE);
    assert_eq!(content[1]["type"], "redacted_thinking");
    assert_eq!(content[1]["data"], REDACTED_THINKING);
    assert_eq!(content[2]["type"], "text");
    assert_eq!(content[2]["text"], TOOL_PREFACE);
    assert_eq!(content[3]["type"], "tool_use");
    assert_eq!(content[3]["id"], "anthropic-call-a");
    assert_eq!(content[3]["input"], json!({"path":"A.txt"}));
    assert_eq!(content[4]["type"], "tool_use");
    assert_eq!(content[4]["id"], "anthropic-call-b");
    assert_eq!(content[4]["input"], json!({"path":"B.txt"}));
    let tool_uses = carrier["toolUses"].as_array().unwrap();
    assert_eq!(tool_uses.len(), 2);
    assert_eq!(tool_uses[0]["blockIndex"], 3);
    assert_eq!(tool_uses[0]["canonicalId"], "anthropic-call-a");
    assert_eq!(tool_uses[0]["canonicalName"], "read_file");
    assert_eq!(tool_uses[1]["blockIndex"], 4);
    assert_eq!(tool_uses[1]["canonicalId"], "anthropic-call-b");
    assert_eq!(tool_uses[1]["canonicalName"], "read_file");
    assert_eq!(
        next_context_before_reopen
            .fragments()
            .iter()
            .filter(|fragment| {
                matches!(
                    fragment.content(),
                    ContextFragmentContent::AssistantMessage {
                        continuation: Some(_),
                        ..
                    }
                )
            })
            .count(),
        1
    );
    let guidance_index = next_context_before_reopen
        .fragments()
        .iter()
        .position(|fragment| {
            matches!(
                fragment.content(),
                ContextFragmentContent::Text(text) if text == GUIDANCE
            )
        })
        .expect("the same-Turn guidance must be present in the promoted request context");
    let carrier_index = next_context_before_reopen
        .fragments()
        .iter()
        .position(|fragment| {
            matches!(
                fragment.content(),
                ContextFragmentContent::AssistantMessage {
                    continuation: Some(_),
                    ..
                }
            )
        })
        .expect("the promoted request must retain the native assistant prefix");
    let outcome_indices = next_context_before_reopen
        .fragments()
        .iter()
        .enumerate()
        .filter_map(|(index, fragment)| {
            matches!(
                fragment.content(),
                ContextFragmentContent::ToolOutcome { .. }
            )
            .then_some(index)
        })
        .collect::<Vec<_>>();
    assert_eq!(outcome_indices.len(), 2);
    assert!(carrier_index < outcome_indices[0]);
    assert!(outcome_indices.iter().all(|index| *index < guidance_index));

    let mut final_provider = ScriptedNativeProvider::new(
        Box::new(AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap()),
        vec![NativeExchange {
            chunks: vec![final_response.into_bytes()],
            transport_end: NativeTransportEnd::CleanEof,
        }],
    );
    final_provider
        .adapter
        .encode_request(&next_request, None)
        .expect("the Anthropic continuation with tool results must encode");
    let final_events = final_provider.send(next_request).unwrap();
    assert_eq!(
        driver
            .complete_provider_dispatch(
                &mut journal,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut ids,
                next_attempt_id,
                Ok(final_events),
            )
            .unwrap(),
        RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Committed))
    );
    assert_eq!(final_provider.transcript.len(), 1);
    assert_eq!(planner.calls.len(), 2);
    assert_eq!(executor.call_count(), 2);
    assert_eq!(
        journal
            .ledger()
            .iter()
            .filter(|entry| matches!(
                entry,
                SemanticLedgerEntry::CanonicalToolOutcomeCommitted { .. }
            ))
            .count(),
        2
    );

    let live_projection = journal.projection().clone();
    let live_records = journal.records().to_vec();
    let live_ledger = journal.ledger().to_vec();
    drop(driver);
    drop(provider);
    drop(final_provider);
    drop(journal);
    let mut journal = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
    assert_eq!(journal.projection(), &live_projection);
    assert_eq!(journal.records(), live_records);
    assert_eq!(journal.ledger(), live_ledger);
    assert_eq!(executor.call_count(), 2);
    let mut follow_up_driver = RuntimeDriver::default();
    let RuntimeStep::ProviderDispatch {
        request: follow_up_request,
        ..
    } = follow_up_driver
        .start_turn_step(
            &mut journal,
            &mut ids,
            TurnId::new("anthropic-native-thinking-follow-up-turn").unwrap(),
            "continue after the completed native tool round",
        )
        .unwrap()
    else {
        panic!("a committed Anthropic turn must dispatch a natural follow-up")
    };
    let follow_up_context = match &follow_up_request {
        ProviderRequest::Start { context, .. } => context,
        ProviderRequest::Continue { .. } | ProviderRequest::NativeContinuation { .. } => {
            panic!("a natural follow-up after reopen must start a new request")
        }
    };
    assert_eq!(
        follow_up_context
            .fragments()
            .iter()
            .filter(|fragment| {
                matches!(
                    fragment.content(),
                    ContextFragmentContent::AssistantMessage {
                        turn_id,
                        attempt_id,
                        continuation: Some(_),
                        ..
                    } if turn_id.as_str() == "anthropic-native-thinking-multi-call-turn"
                        && attempt_id == &tool_attempt_id
                )
            })
            .count(),
        1
    );
    let reopened_carrier = follow_up_context
        .fragments()
        .iter()
        .find_map(|fragment| match fragment.content() {
            ContextFragmentContent::AssistantMessage {
                turn_id,
                attempt_id,
                continuation: Some(continuation),
                ..
            } if turn_id.as_str() == "anthropic-native-thinking-multi-call-turn"
                && attempt_id == &tool_attempt_id =>
            {
                Some(serde_json::from_str::<Value>(continuation.as_str()).unwrap())
            }
            _ => None,
        })
        .expect("the reopened follow-up must retain the native Anthropic carrier");
    assert_eq!(reopened_carrier, carrier);
    let follow_up_call_ids = follow_up_context
        .fragments()
        .iter()
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::ToolCall {
                turn_id,
                attempt_id,
                tool_call_id,
                ..
            } if turn_id.as_str() == "anthropic-native-thinking-multi-call-turn"
                && attempt_id == &tool_attempt_id =>
            {
                Some(tool_call_id.as_str().to_owned())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(follow_up_call_ids, ["anthropic-call-a", "anthropic-call-b"]);
    let follow_up_outcome_ids = follow_up_context
        .fragments()
        .iter()
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::ToolOutcome {
                turn_id,
                attempt_id,
                tool_call_id,
                outcome,
                ..
            } if turn_id.as_str() == "anthropic-native-thinking-multi-call-turn"
                && attempt_id == &tool_attempt_id =>
            {
                assert!(matches!(
                    outcome,
                    CanonicalToolOutcome::Effect(effect)
                        if effect.outcome == EffectOutcome::Applied
                ));
                Some(tool_call_id.as_str().to_owned())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        follow_up_outcome_ids,
        ["anthropic-call-a", "anthropic-call-b"]
    );
    let model_a = target("anthropic", "messages");
    let model_b = ProviderModelIdentity::new("anthropic-fixture-model-v2").unwrap();
    let mut follow_up_adapter: Box<dyn NativeProviderAdapter> =
        Box::new(AnthropicMessagesAdapter::new(model_a.clone()).unwrap());
    let original = follow_up_adapter
        .encode_request(&follow_up_request, None)
        .expect("the reopened natural Anthropic follow-up must encode");
    let mut expected: Value = serde_json::from_slice(original.test_body()).unwrap();
    assert_eq!(expected["model"], model_a.model().as_str());
    assert!(expected["messages"][1]["content"] == carrier["content"]);

    follow_up_adapter
        .select_model(model_b.clone(), None, None, None)
        .unwrap();
    let encoded = follow_up_adapter
        .encode_request(&follow_up_request, None)
        .unwrap();
    let body: Value = serde_json::from_slice(encoded.test_body()).unwrap();
    assert_eq!(body["model"], model_b.as_str());
    let wire = body.to_string();
    assert!(
        !wire.contains(THINKING_SIGNATURE),
        "model B received model A's signature"
    );
    assert!(
        !wire.contains(REDACTED_THINKING),
        "model B received model A's redacted thinking"
    );
    // Only the first two blocks are private. Keep both calls and their paired results.
    expected["messages"][1]["content"] = json!(&content[2..]);
    assert!(
        body["messages"] == expected["messages"],
        "model B changed public tool history"
    );

    follow_up_adapter
        .select_model(model_a.model().clone(), None, None, None)
        .unwrap();
    let restored = follow_up_adapter
        .encode_request(&follow_up_request, None)
        .unwrap();
    assert!(restored.test_body() == original.test_body());
    for (path, account) in [
        ("/other", model_a.account_profile().clone()),
        ("/v1", AccountProfileIdentity::Anonymous),
    ] {
        let other = ProviderTargetV1::new(
            model_a.provider_kind().clone(),
            ProviderEndpointV1::new(
                model_a.endpoint().origin(),
                path,
                model_a.endpoint().destination_fingerprint(),
            )
            .unwrap(),
            account,
            model_a.api_surface().clone(),
            model_a.model().clone(),
            model_a.transport_options_fingerprint().clone(),
        );
        let adapter: Box<dyn NativeProviderAdapter> =
            Box::new(AnthropicMessagesAdapter::new(other).unwrap());
        let error = adapter
            .encode_request(&follow_up_request, None)
            .unwrap_err();
        assert!(error.detail().contains("another Provider connection"));
        assert!(!error.detail().contains(THINKING_SIGNATURE));
        assert!(
            adapter
                .context_budget_consumer(None, None)
                .unwrap()
                .assess(follow_up_context)
                .is_err()
        );
    }
    assert_eq!(executor.call_count(), 2);
    assert_eq!(
        journal
            .ledger()
            .iter()
            .filter(|entry| matches!(
                entry,
                SemanticLedgerEntry::CanonicalToolOutcomeCommitted { .. }
            ))
            .count(),
        2
    );

    let view = ProductView::from_journal(&journal);
    let exported = serde_json::to_string(&codepursuit::export_session(&journal)).unwrap();
    let view_json = serde_json::to_string(&view).unwrap();
    let view_debug = format!("{view:?}");
    let public_events = journal
        .records()
        .iter()
        .flat_map(|transaction| transaction.events())
        .filter_map(|record| record.durable_event_envelope())
        .collect::<Vec<_>>();
    let public_events_json = serde_json::to_string(&public_events).unwrap();
    let public_events_debug = format!("{public_events:?}");
    for public in [
        exported,
        view_json,
        view_debug,
        public_events_json,
        public_events_debug,
    ] {
        assert!(!public.contains(THINKING_SIGNATURE));
        assert!(!public.contains(REDACTED_THINKING));
    }
    assert!(serde_json::to_string(&view).unwrap().contains(FINAL_TEXT));
    assert!(serde_json::to_string(&view).unwrap().contains(TOOL_PREFACE));
}

#[test]
fn gemini_generate_content_native_fixture_round_trips_through_runtime_and_sqlite() {
    let tool = gemini_sse(json!({
        "responseId":"gemini-runtime-tool",
        "candidates":[{"index":0,"content":{"role":"model","parts":[
            {"functionCall":{"id":"call-1","name":"read_file","args":{"path":"README.md"}}}
        ]},"finishReason":"STOP"}],
        "usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":4,"totalTokenCount":14}
    }));
    let assistant = gemini_sse(json!({
        "responseId":"gemini-runtime-assistant",
        "candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"done 🧶"}]},"finishReason":"STOP"}],
        "usageMetadata":{"promptTokenCount":20,"candidatesTokenCount":3,"totalTokenCount":23}
    }));
    assert_native_runtime_roundtrip(
        "gemini",
        Box::new(GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap()),
        &tool,
        &assistant,
    );
}

struct GeminiLongDecodeProvider {
    inner: ScriptedNativeProvider,
    target: ProviderTargetV1,
    encode_results: Vec<Result<(), String>>,
    encoded_bodies: Vec<Vec<u8>>,
    normalized: Vec<Vec<codepursuit_core::ProviderEvent>>,
    previews: Vec<Option<Vec<codepursuit_core::ProviderEvent>>>,
    tool_names: Vec<String>,
    tool_names_at_send: Vec<Vec<String>>,
    successor_checks: usize,
}

impl GeminiLongDecodeProvider {
    fn new(target: ProviderTargetV1, responses: impl IntoIterator<Item = Value>) -> Self {
        Self {
            inner: ScriptedNativeProvider::new(
                Box::new(GeminiGenerateContentAdapter::new(target.clone()).unwrap()),
                responses
                    .into_iter()
                    .map(|response| NativeExchange {
                        chunks: vec![gemini_sse(response).into_bytes()],
                        transport_end: NativeTransportEnd::CleanEof,
                    })
                    .collect(),
            ),
            target,
            encode_results: Vec::new(),
            encoded_bodies: Vec::new(),
            normalized: Vec::new(),
            previews: Vec::new(),
            tool_names: Vec::new(),
            tool_names_at_send: Vec::new(),
            successor_checks: 0,
        }
    }
}

impl ProviderPort for GeminiLongDecodeProvider {
    fn send(
        &mut self,
        request: ProviderRequest,
    ) -> Result<Vec<codepursuit_core::ProviderEvent>, RuntimePortError> {
        let attempt_id = request.attempt_id().clone();
        self.inner.transcript.push(request.clone());
        self.tool_names_at_send.push(self.tool_names.clone());
        let encoded = match self
            .inner
            .adapter
            .encode_request(&request, std::num::NonZeroU32::new(262_144))
        {
            Ok(encoded) => {
                self.encode_results.push(Ok(()));
                encoded
            }
            Err(error) => {
                let detail = error.to_string();
                self.encode_results.push(Err(detail.clone()));
                return Err(RuntimePortError::with_kind(
                    codepursuit_core::RuntimePortErrorKind::ProviderDispatchNotStarted,
                    detail,
                ));
            }
        };
        self.encoded_bodies.push(encoded.test_body().to_vec());
        let exchange = self
            .inner
            .exchanges
            .get(self.inner.cursor)
            .ok_or_else(|| RuntimePortError::new("native Provider fixture is exhausted"))?;
        let preview = self
            .inner
            .adapter
            .live_preview_for_request(&request, &attempt_id)
            .and_then(|mut preview| preview.push(&exchange.chunks));
        self.previews.push(preview);
        let events = self.inner.adapter.normalize_for_encoded_request(
            &request,
            &encoded,
            &self.target,
            &attempt_id,
            &exchange.chunks,
            exchange.transport_end,
        );
        self.inner.cursor += 1;
        self.normalized.push(events.clone());
        Ok(events)
    }

    fn cancel(
        &mut self,
        attempt_id: &ModelAttemptId,
    ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
        self.inner.cancel(attempt_id)
    }
}

impl CancellableProviderPort for GeminiLongDecodeProvider {
    type Cancellation = ProcessCancellation;

    fn prepare_dispatch(&mut self) -> Self::Cancellation {
        ProcessCancellation::default()
    }

    fn check_successor_request_ready(
        &mut self,
        _not_before: std::time::Instant,
    ) -> Result<Option<String>, RuntimePortError> {
        self.successor_checks += 1;
        Ok(None)
    }

    fn set_tool_directory(
        &mut self,
        tools: Vec<codepursuit_providers::ProviderToolDefinition>,
    ) -> Result<(), RuntimePortError> {
        let names = tools.iter().map(|tool| tool.name().to_owned()).collect();
        self.inner.set_tool_directory(tools)?;
        self.tool_names = names;
        Ok(())
    }
}

const GEMINI_LONG_DECODE_FIRST_TEXT: &str = "First segment. ";
const GEMINI_LONG_DECODE_CALL_ID: &str = "long-decode-read";
const GEMINI_LONG_DECODE_SIGNATURE: &str = "bG9uZy1kZWNvZGUtc2lnbmF0dXJl";

fn gemini_long_decode_first_hop(arguments: Value) -> Value {
    json!({
        "responseId":"long-decode-first",
        "candidates":[{"index":0,"content":{"role":"model","parts":[
            {"text":GEMINI_LONG_DECODE_FIRST_TEXT},
            {"functionCall":{"id":GEMINI_LONG_DECODE_CALL_ID,"name":"workspace_read","args":arguments},
             "thoughtSignature":GEMINI_LONG_DECODE_SIGNATURE}
        ]},"finishReason":"CONTINUATION","continuationToken":"synthetic-long-decode-token"}],
        "usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":2,
                         "thoughtsTokenCount":65534,"totalTokenCount":65539}
    })
}

fn prepare_gemini_long_decode_directory(
    runtime: &mut SessionRuntime,
    provider: &mut GeminiLongDecodeProvider,
) -> (RunExit, Vec<u8>) {
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        runtime,
        provider,
        Cursor::new(b"/plan on\n/plan off\n/exit\n".to_vec()),
        &mut Vec::new(),
        &mut diagnostics,
        CliOptions {
            prompt: None,
            attachments: Vec::new(),
            interactive: true,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: false,
            local_config_display: None,
        },
    )
    .expect("the tool-directory setup CLI must complete");
    (exit, diagnostics)
}

#[test]
fn gemini_long_decode_owner_merges_hops_before_executing_tool() {
    use codepursuit_core::{ModelAttemptOutcome, ProviderEvent};

    const TEST: &str = "gemini_long_decode_owner_merges_hops_before_executing_tool";
    const CHILD_ENV: &str = "CODEPURSUIT_GEMINI_LONG_DECODE_CHILD";
    const CREDENTIAL_ENV: &str = "CODEPURSUIT_GEMINI_LONG_DECODE_CREDENTIAL";
    const CREDENTIAL: &str = "synthetic-gemini-long-decode-credential";
    const FIRST_TEXT: &str = GEMINI_LONG_DECODE_FIRST_TEXT;
    const SECOND_TEXT: &str = "Second segment.";
    const FINAL_TEXT: &str = "Read complete.";
    const FILE_BODY: &str = "synthetic workspace read result";
    const CALL_ID: &str = GEMINI_LONG_DECODE_CALL_ID;
    const SIGNATURE: &str = GEMINI_LONG_DECODE_SIGNATURE;

    if std::env::var_os(CHILD_ENV).is_none() {
        let artifact_root = std::env::var_os("CODEPURSUIT_NATIVE_ARTIFACT_DIR");
        let xdg_directory = artifact_root
            .is_none()
            .then(|| TestDirectory::new("gemini-long-decode-xdg"));
        let xdg_home = artifact_root
            .map(|root| PathBuf::from(root).join("xdg"))
            .unwrap_or_else(|| xdg_directory.as_ref().unwrap().path().to_path_buf());
        assert!(xdg_home.is_absolute());
        std::fs::create_dir_all(&xdg_home).unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([TEST, "--exact", "--nocapture"])
            .env(CHILD_ENV, "1")
            .env(CREDENTIAL_ENV, CREDENTIAL)
            .env("XDG_CONFIG_HOME", xdg_home)
            .output()
            .unwrap();
        print!("{}", String::from_utf8_lossy(&output.stdout));
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        assert!(
            output.status.success(),
            "native fixture child: {}",
            output.status
        );
        return;
    }

    let artifact_root = std::env::var_os("CODEPURSUIT_NATIVE_ARTIFACT_DIR").map(PathBuf::from);
    let directory = artifact_root
        .is_none()
        .then(|| TestDirectory::new("gemini-long-decode-owner"));
    let root = artifact_root
        .as_deref()
        .unwrap_or_else(|| directory.as_ref().unwrap().path());
    assert!(
        root.is_absolute(),
        "the native fixture root must be absolute"
    );
    std::fs::create_dir_all(root).unwrap();
    let workspace = root.join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("note.txt"), FILE_BODY).unwrap();
    let database = root.join("runtime.db");
    let config_path = root.join("config.json");
    let session_id = SessionId::new("gemini-long-decode-owner-session").unwrap();
    let workspace_id = WorkspaceId::new("gemini-long-decode-owner-workspace").unwrap();
    let provider_origin = match std::env::var("CODEPURSUIT_NATIVE_TEST_ORIGIN") {
        Ok(origin) => origin,
        Err(std::env::VarError::NotPresent) => "https://127.0.0.1:1".to_owned(),
        Err(error) => panic!("CODEPURSUIT_NATIVE_TEST_ORIGIN: {error}"),
    };
    let config_text = json!({
        "schema_version":2,
        "database_path":&database,
        "workspace_root":&workspace,
        "session_id":session_id.as_str(),
        "workspace_id":workspace_id.as_str(),
        "provider":{
            "kind":"gemini", "api_surface":"generate_content",
            "origin":&provider_origin, "base_path":"/v1beta",
            "destination_fingerprint":"gemini-long-decode-fixture",
            "account_profile":"gemini-long-decode-fixture",
            "api_revision":"2026-08-19", "model":"gemini-4-carbon",
            "transport_options_fingerprint":"gemini-long-decode-fixture",
            "credential_env":CREDENTIAL_ENV, "max_output_tokens":262144
        },
        "builtin_policy":"read_only", "approval_policy":"allow_once",
        "instruction_policy":"disabled", "egress":{"expires_at_unix_ms":u64::MAX}
    })
    .to_string();
    std::fs::write(&config_path, &config_text).unwrap();
    let config = ProductConfig::from_json(&config_text).unwrap();
    let provider_target = config.provider_target().clone();
    let mut product =
        Product::open_or_create(config, ProcessCancellation::default(), |_| {}).unwrap();
    let original_mode =
        SqliteRuntimeJournal::read_session_descriptor(&database, session_id.clone())
            .unwrap()
            .collaboration_mode();

    // The counts are synthetic per-exchange observations, not model telemetry.
    let responses = [
        gemini_long_decode_first_hop(json!({"path":"note.txt"})),
        json!({
            "responseId":"long-decode-second",
            "candidates":[{"index":0,"content":{"role":"model","parts":[
                {"text":SECOND_TEXT}
            ]},"finishReason":"STOP"}],
            "usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":4,
                             "thoughtsTokenCount":1,"totalTokenCount":8}
        }),
        json!({
            "responseId":"long-decode-after-tool",
            "candidates":[{"index":0,"content":{"role":"model","parts":[
                {"text":FINAL_TEXT}
            ]},"finishReason":"STOP"}],
            "usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":3,
                             "thoughtsTokenCount":1,"totalTokenCount":14}
        }),
    ];
    let mut provider = GeminiLongDecodeProvider::new(provider_target, responses);
    // Mode transitions use the Owner's actual read-only tool directory and
    // return to the original Build mode without starting a Turn.
    let (setup_exit, setup_diagnostics) =
        prepare_gemini_long_decode_directory(product.parts_mut().0, &mut provider);
    assert_eq!(
        setup_exit,
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(&setup_diagnostics)
    );
    let setup_send_count = provider.inner.transcript.len();
    assert_eq!(setup_send_count, 0);
    assert!(product.parts_mut().0.projection().current_turn().is_none());
    let setup_has_read_tool = provider
        .tool_names
        .iter()
        .any(|name| name == codepursuit::WORKSPACE_READ_OPERATION);
    assert!(
        setup_has_read_tool,
        "the Owner must install its read-only directory: {}",
        String::from_utf8_lossy(&setup_diagnostics)
    );
    let setup_mode = SqliteRuntimeJournal::read_session_descriptor(&database, session_id.clone())
        .unwrap()
        .collaboration_mode();
    assert_eq!(setup_mode, original_mode);
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        product.parts_mut().0,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        CliOptions {
            prompt: Some("Read note.txt and report its contents.".to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: false,
            local_config_display: None,
        },
    );
    let runtime = product.parts_mut().0;
    let turn = runtime.projection().current_turn().cloned();
    let live_projection = runtime.projection().clone();
    let records = runtime.records().to_vec();
    drop(product);
    let resume_config =
        ProductConfig::from_json(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    let resume_preflight = resume_config.resume_preflight(&session_id);
    let reopened_projection =
        if turn.as_ref().and_then(|turn| turn.terminal()) == Some(TurnTerminalState::Committed) {
            Some(
                Product::open_existing(
                    resume_config,
                    session_id.clone(),
                    ProcessCancellation::default(),
                    |_| {},
                )
                .map(|mut product| product.parts_mut().0.projection().clone())
                .map_err(|error| error.to_string()),
            )
        } else {
            None
        };
    let journal = SqliteRuntimeJournal::open_read_only(&database, session_id.clone()).unwrap();
    let first_normalized = provider.normalized.first();
    let first_preview = provider.previews.first().and_then(Option::as_ref);
    let first_terminal = first_normalized.and_then(|events| {
        events.iter().find_map(|event| match event {
            ProviderEvent::Terminal { terminal, .. } => Some(terminal),
            _ => None,
        })
    });
    let first_usage = first_normalized
        .into_iter()
        .flat_map(|events| events.iter())
        .filter_map(|event| match event {
            ProviderEvent::UsageObserved { usage, .. } => Some(usage),
            _ => None,
        })
        .collect::<Vec<_>>();
    let events = records
        .iter()
        .flat_map(|record| record.events())
        .map(|record| record.event())
        .collect::<Vec<_>>();
    let execution_count = events
        .iter()
        .filter(|event| matches!(event, ReducerEvent::ToolEffectExecutionStarted { .. }))
        .count();
    let attempt_facts = turn
        .as_ref()
        .map(|turn| {
            turn.attempts()
                .iter()
                .map(|attempt| {
                    json!({
                        "attempt_id":attempt.id().as_str(),
                        "outcome":attempt.outcome().map(|outcome| format!("{outcome:?}")),
                        "terminal_cause":attempt.terminal_detail()
                            .and_then(|terminal| terminal.cause())
                            .map(|cause| format!("{cause:?}")),
                        "transport_ended":attempt.transport_ended(),
                        "selected_checkpoint_attempt_id":attempt.selected_checkpoint_attempt_id()
                            .map(ModelAttemptId::as_str),
                        "usage":attempt.usage().iter().map(|usage| json!({
                            "source":format!("{:?}", usage.source()),
                            "finality":format!("{:?}", usage.finality()),
                            "input_tokens":usage.input_tokens(),
                            "output_tokens":usage.output_tokens(),
                            "cached_input_tokens":usage.cached_input_tokens(),
                            "reasoning_tokens":usage.reasoning_tokens(),
                            "total_tokens":usage.total_tokens()
                        })).collect::<Vec<_>>(),
                        "tool_calls":attempt.tool_calls().iter().map(|call| json!({
                            "tool_call_id":call.tool_call_id().as_str(),
                            "name":call.proposal().name(),
                            "arguments":call.proposal().finalized_arguments(),
                            "authorization":call.authorization().map(|decision| format!("{decision:?}")),
                            "committed_outcome":call.committed_outcome()
                        })).collect::<Vec<_>>()
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let request_facts = provider
        .inner
        .transcript
        .iter()
        .map(|request| {
            let kind = match request {
                ProviderRequest::Start { .. } => "start",
                ProviderRequest::Continue { .. } => "continue",
                ProviderRequest::NativeContinuation { .. } => "native_continuation",
            };
            json!({"attempt_id":request.attempt_id().as_str(), "kind":kind})
        })
        .collect::<Vec<_>>();
    let effect_starts = events
        .iter()
        .enumerate()
        .filter_map(|(index, event)| match event {
            ReducerEvent::ToolEffectExecutionStarted {
                attempt_id,
                tool_call_id,
                effect_id,
                ..
            } => Some(json!({
                "event_index":index, "attempt_id":attempt_id.as_str(),
                "tool_call_id":tool_call_id.as_str(), "effect_id":effect_id.as_str()
            })),
            _ => None,
        })
        .collect::<Vec<_>>();
    let preflight_fact = match &resume_preflight {
        Ok(preflight) => json!({
            "compatible":preflight.is_compatible(),
            "credential_ready":preflight.credential_ready(),
            "provider_target":format!("{:?}", preflight.provider_target()),
            "configuration":format!("{:?}", preflight.configuration()),
            "workspace_root":format!("{:?}", preflight.workspace_root())
        }),
        Err(error) => json!({"error":error.to_string()}),
    };
    let reopen_fact = match &reopened_projection {
        Some(Ok(reopened)) => {
            json!({"opened":true, "same_projection":reopened == &live_projection})
        }
        Some(Err(error)) => json!({"opened":false, "error":error}),
        None => json!({"opened":null, "reason":"turn_not_committed"}),
    };
    let facts = json!({
        "schema":"codepursuit.test.gemini_long_decode.v1",
        "transport":"scripted_native_adapter",
        "session_id":session_id.as_str(),
        "workspace_id":workspace_id.as_str(),
        "provider_origin":&provider_origin,
        "config_path":&config_path,
        "database_path":&database,
        "workspace_root":&workspace,
        "xdg_config_home":std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
        "setup":{
            "cli_exit":format!("{setup_exit:?}"),
            "provider_send_count":setup_send_count,
            "collaboration_mode":format!("{setup_mode:?}"),
            "directory_has_workspace_read":setup_has_read_tool
        },
        "cli_exit":match &exit {
            Ok(exit) => json!({"status":format!("{exit:?}")}),
            Err(error) => json!({"error":error.to_string()}),
        },
        "turn_id":turn.as_ref().map(|turn| turn.id().as_str()),
        "turn_terminal":turn.as_ref().and_then(|turn| turn.terminal())
            .map(|terminal| format!("{terminal:?}")),
        "attempts":attempt_facts,
        "requests":request_facts,
        "provider_send_count":provider.inner.transcript.len(),
        "successor_checks":provider.successor_checks,
        "tool_execution_count":execution_count,
        "tool_execution_starts":effect_starts,
        "resume_preflight":preflight_fact,
        "reopen":reopen_fact
    });
    std::fs::write(
        root.join("facts.json"),
        serde_json::to_vec_pretty(&facts).unwrap(),
    )
    .unwrap();
    println!("gemini_long_decode_facts {facts}");
    println!(
        "gemini_long_decode_cli_output_begin\n{}\ngemini_long_decode_cli_output_end",
        String::from_utf8_lossy(&output)
    );
    println!(
        "gemini_long_decode_cli_diagnostics_begin\n{}\ngemini_long_decode_cli_diagnostics_end",
        String::from_utf8_lossy(&diagnostics)
    );
    // Validate the actual first request and native tool binding before the RED.
    assert!(
        matches!(provider.encode_results.first(), Some(Ok(()))),
        "first request encoder result: {:?}",
        provider.encode_results.first()
    );
    assert!(
        provider
            .tool_names_at_send
            .first()
            .is_some_and(|names| names
                .iter()
                .any(|name| name == codepursuit::WORKSPACE_READ_OPERATION)),
        "the first request must use the actual read-only directory"
    );
    assert!(
        first_preview.is_some_and(|events| events.iter().any(|event| matches!(
            event,
            ProviderEvent::ToolCallStarted { tool_call_id, name, .. }
                if tool_call_id.as_str() == CALL_ID
                    && name == codepursuit::WORKSPACE_READ_OPERATION
        ))),
        "the first native preview must resolve workspace.read: {first_preview:?}"
    );

    // The first target assertion is intentionally after the observation and input checks.
    assert_eq!(
        provider.inner.transcript.len(),
        3,
        "one send per attempt; first terminal={first_terminal:?}, usage={first_usage:?}, ledger={:?}",
        journal.ledger()
    );
    assert!(
        provider.successor_checks > 0,
        "Owner must preflight the next hop"
    );
    assert_eq!(exit.unwrap(), RunExit::Success);
    let turn = turn.expect("the request must start a Turn");
    assert_eq!(turn.terminal(), Some(TurnTerminalState::Committed));
    let resume_preflight =
        resume_preflight.expect("the saved config must support resume preflight");
    assert!(resume_preflight.is_compatible(), "{resume_preflight:?}");
    assert!(resume_preflight.credential_ready(), "{resume_preflight:?}");
    assert_eq!(
        reopened_projection
            .expect("the committed Session must be checked for reopen")
            .expect("the saved config must reopen the original Session"),
        live_projection
    );
    let attempts = turn.attempts();
    assert_eq!(attempts.len(), 3);
    assert_ne!(attempts[0].id(), attempts[1].id());
    assert_ne!(attempts[1].id(), attempts[2].id());
    assert_ne!(attempts[0].id(), attempts[2].id());
    for (request, attempt) in provider.inner.transcript.iter().zip(attempts) {
        assert_eq!(request.attempt_id(), attempt.id());
    }
    let ProviderRequest::NativeContinuation {
        original_input,
        checkpoints,
        ..
    } = &provider.inner.transcript[1]
    else {
        panic!("the second request must use the confirmed native continuation");
    };
    let first_offer = first_normalized
        .and_then(|events| {
            events.iter().find_map(|event| match event {
                ProviderEvent::ContinuationOffered { offer, .. } => Some(offer),
                _ => None,
            })
        })
        .expect("the first hop must offer a checkpoint");
    assert_eq!(first_offer.original_input.as_ref(), Some(original_input));
    assert_eq!(
        checkpoints.as_slice(),
        std::slice::from_ref(&first_offer.checkpoint)
    );
    assert_eq!(attempts[0].outcome(), Some(ModelAttemptOutcome::Incomplete));
    assert_eq!(attempts[1].outcome(), Some(ModelAttemptOutcome::Completed));
    assert_eq!(attempts[2].outcome(), Some(ModelAttemptOutcome::Completed));
    for (attempt, expected) in attempts.iter().zip([
        gemini_final_usage(Some(3), Some(65536), None, Some(65534), Some(65539)),
        gemini_final_usage(Some(3), Some(5), None, Some(1), Some(8)),
        gemini_final_usage(Some(10), Some(4), None, Some(1), Some(14)),
    ]) {
        assert_eq!(attempt.usage(), &[expected]);
    }
    assert!(attempts[0].tool_calls().is_empty());
    assert!(attempts[2].tool_calls().is_empty());
    assert_eq!(attempts[1].tool_calls().len(), 1);
    let call = &attempts[1].tool_calls()[0];
    assert_eq!(
        call.proposal().name(),
        codepursuit::WORKSPACE_READ_OPERATION
    );
    assert_eq!(
        serde_json::from_str::<Value>(call.proposal().finalized_arguments()).unwrap(),
        json!({"path":"note.txt"})
    );
    let Some(CanonicalToolOutcome::Effect(effect)) = call.committed_outcome() else {
        panic!("workspace.read must commit its actual result");
    };
    assert_eq!(effect.outcome, EffectOutcome::Applied);
    assert!(
        effect
            .result
            .as_ref()
            .unwrap()
            .content()
            .as_str()
            .contains(FILE_BODY)
    );
    let second_terminal = events
        .iter()
        .position(|event| matches!(event,
            ReducerEvent::ModelAttemptTerminalRecorded { attempt_id, outcome: ModelAttemptOutcome::Completed }
                if attempt_id == attempts[1].id()))
        .expect("the second hop must be durably settled");
    let tool_intents = events
        .iter()
        .enumerate()
        .filter(|(_, event)| matches!(event, ReducerEvent::ToolIntentRecorded { .. }))
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let executions = events
        .iter()
        .enumerate()
        .filter(|(_, event)| matches!(event, ReducerEvent::ToolEffectExecutionStarted { .. }))
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    assert_eq!(tool_intents.len(), 1);
    assert_eq!(executions.len(), 1);
    assert!(second_terminal < tool_intents[0]);
    assert!(tool_intents[0] < executions[0]);

    let merged = journal
        .ledger()
        .iter()
        .find_map(|entry| match entry {
            SemanticLedgerEntry::FinalAssistantItemCommitted {
                attempt_id,
                text,
                continuation: Some(continuation),
                ..
            } if attempt_id == attempts[1].id() => Some((text, continuation)),
            _ => None,
        })
        .expect("the accepted hop must retain the merged Gemini parts");
    assert_eq!(merged.0, &format!("{FIRST_TEXT}{SECOND_TEXT}"));
    let carrier: Value = serde_json::from_str(merged.1.as_str()).unwrap();
    assert_eq!(carrier["attemptId"], attempts[1].id().as_str());
    assert_eq!(carrier["parts"][0], json!({"text":FIRST_TEXT}));
    assert_eq!(
        carrier["parts"][1],
        json!({
            "functionCall":{"id":CALL_ID,"name":"workspace_read","args":{"path":"note.txt"}},
            "thoughtSignature":SIGNATURE
        })
    );
    assert_eq!(carrier["parts"][2], json!({"text":SECOND_TEXT}));
    assert_eq!(
        carrier["toolCalls"][0]["canonicalId"],
        call.tool_call_id().as_str()
    );
    assert_eq!(
        carrier["toolCalls"][0]["canonicalName"],
        codepursuit::WORKSPACE_READ_OPERATION
    );
    assert_eq!(carrier["toolCalls"][0]["partIndex"], 1);

    let ProviderRequest::Continue { context, .. } = &provider.inner.transcript[2] else {
        panic!("the third request must be the ordinary post-tool continuation");
    };
    let outcomes = context
        .fragments()
        .iter()
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::ToolOutcome {
                attempt_id,
                tool_call_id,
                outcome,
                ..
            } if attempt_id == attempts[1].id() && tool_call_id == call.tool_call_id() => {
                Some(outcome)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(outcomes, vec![call.committed_outcome().unwrap()]);
    assert!(journal.ledger().iter().any(|entry| matches!(entry,
        SemanticLedgerEntry::FinalAssistantItemCommitted { attempt_id, text, .. }
            if attempt_id == attempts[2].id() && text == FINAL_TEXT)));
}

#[test]
fn gemini_long_decode_owner_replay_capacity_rejection_survives_cli_and_follow_up() {
    use codepursuit_core::{
        ContextFragmentKind, ContextFragmentSource, MAX_RESPONSE_REPLAY_BYTES, ModelAttemptOutcome,
        ProviderEvent, ResponseRejection,
    };
    use std::io::Write;
    use std::process::Stdio;

    const TEST: &str =
        "gemini_long_decode_owner_replay_capacity_rejection_survives_cli_and_follow_up";
    const CHILD_ENV: &str = "CODEPURSUIT_GEMINI_CAPACITY_CHILD";
    const CREDENTIAL_ENV: &str = "CODEPURSUIT_GEMINI_CAPACITY_CREDENTIAL";
    const CREDENTIAL: &str = "synthetic-gemini-capacity-credential";
    const TOKEN: &str = "synthetic-capacity-continuation-token";
    const CALL_ID: &str = "capacity-rejected-workspace-read";
    const PUBLIC_TEXT: &str = "Proposed read.";
    const FOLLOW_UP: &str = "Please respond briefly without reading a file.";
    const FOLLOW_UP_TEXT: &str = "Understood.";
    const THOUGHT_BYTES: usize = 131_072;

    if std::env::var_os(CHILD_ENV).is_none() {
        let root = tempfile::tempdir().unwrap();
        for directory in ["config", "data", "state", "cache"] {
            std::fs::create_dir(root.path().join(directory)).unwrap();
        }
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([TEST, "--exact", "--nocapture"])
            .env_clear()
            .env("HOME", root.path())
            .env("TMPDIR", root.path())
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_STATE_HOME", root.path().join("state"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .env(CHILD_ENV, "1")
            .env(CREDENTIAL_ENV, CREDENTIAL);
        if let Some(path) = std::env::var_os("PATH") {
            command.env("PATH", path);
        }
        let output = command.output().unwrap();
        print!("{}", String::from_utf8_lossy(&output.stdout));
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        assert!(output.status.success(), "capacity child: {}", output.status);
        return;
    }

    fn normal_cli(config: &Path, session: &SessionId, resume: bool) -> std::process::Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_codepursuit"));
        if resume {
            use rustix::pty::{OpenptFlags, grantpt, ioctl_tiocgptpeer, openpt, unlockpt};

            let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
            let master = openpt(flags).unwrap();
            grantpt(&master).unwrap();
            unlockpt(&master).unwrap();
            let slave = ioctl_tiocgptpeer(&master, flags).unwrap();
            let mut master = std::fs::File::from(master);
            master.write_all(b"/status\n/exit\n").unwrap();
            command
                .arg("resume")
                .arg("--config")
                .arg(config)
                .arg(session.as_str())
                .stdin(Stdio::from(std::fs::File::from(slave)));
            let output = command.output().unwrap();
            drop(master);
            output
        } else {
            command
                .args(["inspect", "--config"])
                .arg(config)
                .arg("--json")
                .arg(session.as_str())
                .stdin(Stdio::null())
                .output()
                .unwrap()
        }
    }

    fn no_connections(listener: &std::net::TcpListener) {
        match listener.accept() {
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => panic!("connection witness: {error}"),
            Ok(_) => panic!("normal CLI made an unexpected Provider connection"),
        }
    }

    fn show_cli(label: &str, output: &std::process::Output, first: &str, second: &str) {
        let sanitize = |bytes: &[u8]| {
            String::from_utf8_lossy(bytes)
                .replace(first, "[first thought redacted]")
                .replace(second, "[second thought redacted]")
                .replace(TOKEN, "[continuation token redacted]")
                .replace(CREDENTIAL, "[credential redacted]")
        };
        println!("{label} stdout:\n{}", sanitize(&output.stdout));
        println!("{label} diagnostics:\n{}", sanitize(&output.stderr));
    }

    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("note.txt"), "private workspace read witness").unwrap();
    let database = root.path().join("runtime.db");
    let config_path = root.path().join("config.json");
    let session_id = SessionId::new("gemini-capacity-owner-session").unwrap();
    let workspace_id = WorkspaceId::new("gemini-capacity-owner-workspace").unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let config_text = json!({
        "schema_version":2,
        "database_path":&database,
        "workspace_root":&workspace,
        "session_id":session_id.as_str(),
        "workspace_id":workspace_id.as_str(),
        "provider":{
            "kind":"gemini", "api_surface":"generate_content",
            "origin":format!("https://{}", listener.local_addr().unwrap()),
            "base_path":"/v1beta", "destination_fingerprint":"gemini-capacity-fixture",
            "account_profile":"gemini-capacity-fixture", "api_revision":"2026-08-19",
            "model":"gemini-4-carbon", "transport_options_fingerprint":"gemini-capacity-fixture",
            "credential_env":CREDENTIAL_ENV, "max_output_tokens":262144
        },
        "builtin_policy":"read_only", "approval_policy":"allow_once",
        "instruction_policy":"disabled", "egress":{"expires_at_unix_ms":u64::MAX}
    })
    .to_string();
    std::fs::write(&config_path, &config_text).unwrap();
    let config = ProductConfig::from_json(&config_text).unwrap();
    let target = config.provider_target().clone();
    let mut product =
        Product::open_or_create(config, ProcessCancellation::default(), |_| {}).unwrap();
    let original_mode =
        SqliteRuntimeJournal::read_session_descriptor(&database, session_id.clone())
            .unwrap()
            .collaboration_mode();

    let first_thought = format!(
        "first-opaque-{}",
        "a".repeat(THOUGHT_BYTES - "first-opaque-".len())
    );
    let second_thought = format!(
        "second-opaque-{}",
        "b".repeat(THOUGHT_BYTES - "second-opaque-".len())
    );
    assert_eq!(first_thought.len(), THOUGHT_BYTES);
    assert_eq!(second_thought.len(), THOUGHT_BYTES);
    let first_response = json!({
        "responseId":"capacity-first",
        "candidates":[{"index":0,"content":{"role":"model","parts":[
            {"text":&first_thought,"thought":true}
        ]},"finishReason":"CONTINUATION","continuationToken":TOKEN}],
        "usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":2,
                         "thoughtsTokenCount":4,"totalTokenCount":9}
    });
    let second_response = json!({
        "responseId":"capacity-second",
        "candidates":[{"index":0,"content":{"role":"model","parts":[
            {"text":&second_thought,"thought":true},
            {"text":PUBLIC_TEXT},
            {"functionCall":{"id":CALL_ID,"name":"workspace_read","args":{"path":"note.txt"}},
             "thoughtSignature":GEMINI_LONG_DECODE_SIGNATURE}
        ]},"finishReason":"STOP"}],
        "usageMetadata":{"promptTokenCount":4,"candidatesTokenCount":3,
                         "thoughtsTokenCount":5,"totalTokenCount":12}
    });
    let hop_wire_bytes = [
        serde_json::to_vec(&first_response).unwrap().len(),
        serde_json::to_vec(&second_response).unwrap().len(),
    ];
    assert!(
        hop_wire_bytes
            .iter()
            .all(|bytes| *bytes < MAX_RESPONSE_REPLAY_BYTES)
    );
    let third_response = json!({
        "responseId":"capacity-follow-up",
        "candidates":[{"index":0,"content":{"role":"model","parts":[
            {"text":FOLLOW_UP_TEXT}
        ]},"finishReason":"STOP"}],
        "usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":2,
                         "thoughtsTokenCount":1,"totalTokenCount":8}
    });
    let mut provider =
        GeminiLongDecodeProvider::new(target, [first_response, second_response, third_response]);
    let (setup_exit, setup_diagnostics) =
        prepare_gemini_long_decode_directory(product.parts_mut().0, &mut provider);
    let setup_mode = SqliteRuntimeJournal::read_session_descriptor(&database, session_id.clone())
        .unwrap()
        .collaboration_mode();
    println!(
        "gemini_capacity_setup {}",
        json!({
            "exit":format!("{setup_exit:?}"), "sends":provider.inner.transcript.len(),
            "turn_started":product.parts_mut().0.projection().current_turn().is_some(),
            "mode_restored":setup_mode == original_mode,
            "has_workspace_read":provider.tool_names.iter().any(|name| name == codepursuit::WORKSPACE_READ_OPERATION)
        })
    );
    assert_eq!(
        setup_exit,
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(&setup_diagnostics)
    );
    assert!(provider.inner.transcript.is_empty());
    assert!(product.parts_mut().0.projection().current_turn().is_none());
    assert_eq!(setup_mode, original_mode);
    assert!(
        provider
            .tool_names
            .iter()
            .any(|name| name == codepursuit::WORKSPACE_READ_OPERATION)
    );

    let options = |prompt: &str| CliOptions {
        prompt: Some(prompt.to_owned()),
        attachments: Vec::new(),
        interactive: false,
        input_echoes_to_diagnostics: false,
        json: false,
        interactive_approval: false,
        local_config_display: None,
    };
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        product.parts_mut().0,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        options("Read note.txt and report its contents."),
    );
    let failed_projection = product.parts_mut().0.projection().clone();
    let failed_records = product.parts_mut().0.records().to_vec();
    let failed_turn = failed_projection.current_turn().cloned();
    println!(
        "gemini_capacity_first_run {}",
        json!({
            "exit":format!("{exit:?}"), "sends":provider.inner.transcript.len(),
            "requests":provider.inner.transcript.iter().map(|request| json!({
                "attempt_id":request.attempt_id().as_str(),
                "kind":match request { ProviderRequest::Start { .. } => "start",
                    ProviderRequest::NativeContinuation { .. } => "native_continuation",
                    ProviderRequest::Continue { .. } => "continue" }
            })).collect::<Vec<_>>(),
            "turn":failed_turn.as_ref().and_then(|turn| turn.terminal()).map(|value| format!("{value:?}")),
            "attempts":failed_turn.as_ref().map(|turn| turn.attempts().iter().map(|attempt| json!({
                "id":attempt.id().as_str(), "outcome":format!("{:?}", attempt.outcome()),
                "rejection":format!("{:?}", attempt.response_rejection()),
                "usage":attempt.usage().iter().map(|usage| json!({
                    "finality":format!("{:?}", usage.finality()), "input":usage.input_tokens(),
                    "output":usage.output_tokens(), "total":usage.total_tokens()
                })).collect::<Vec<_>>()
            })).collect::<Vec<_>>()), "hop_wire_bytes":hop_wire_bytes
        })
    );
    assert_eq!(exit.unwrap(), RunExit::Failed);
    assert_eq!(provider.inner.transcript.len(), 2);
    assert!(provider.encode_results.iter().all(Result::is_ok));
    assert!(matches!(
        provider.inner.transcript[0],
        ProviderRequest::Start { .. }
    ));
    let ProviderRequest::NativeContinuation {
        original_input,
        checkpoints,
        ..
    } = &provider.inner.transcript[1]
    else {
        panic!("second send must be a native continuation");
    };
    let turn = failed_turn.unwrap();
    assert_eq!(turn.terminal(), Some(TurnTerminalState::Failed));
    assert_eq!(turn.attempts().len(), 2);
    let attempts = turn.attempts();
    assert_ne!(attempts[0].id(), attempts[1].id());
    assert_eq!(provider.inner.transcript[0].attempt_id(), attempts[0].id());
    assert_eq!(provider.inner.transcript[1].attempt_id(), attempts[1].id());
    assert_eq!(attempts[0].outcome(), Some(ModelAttemptOutcome::Incomplete));
    assert_eq!(attempts[1].outcome(), Some(ModelAttemptOutcome::Completed));
    assert!(attempts.iter().all(|attempt| attempt.transport_ended()));
    assert_eq!(
        attempts[0].usage(),
        &[gemini_final_usage(Some(3), Some(6), None, Some(4), Some(9))]
    );
    assert_eq!(
        attempts[1].usage(),
        &[gemini_final_usage(
            Some(4),
            Some(8),
            None,
            Some(5),
            Some(12)
        )]
    );
    assert_eq!(
        attempts[1].selected_checkpoint_attempt_id(),
        Some(attempts[0].id())
    );
    let offer = attempts[0]
        .continuation_offer()
        .expect("first hop checkpoint");
    assert_eq!(offer.original_input.as_ref(), Some(original_input));
    assert_eq!(
        checkpoints.as_slice(),
        std::slice::from_ref(&offer.checkpoint)
    );
    assert!(offer.checkpoint.as_str().len() < MAX_RESPONSE_REPLAY_BYTES);
    let saved_input: Value = serde_json::from_str(original_input.as_str()).unwrap();
    assert_eq!(
        saved_input["tool_names"][codepursuit::WORKSPACE_READ_OPERATION],
        "workspace_read"
    );
    let advertised: Value = serde_json::from_slice(&provider.encoded_bodies[0]).unwrap();
    assert!(
        advertised["tools"][0]["functionDeclarations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|definition| definition["name"] == "workspace_read")
    );
    assert!(provider.normalized[1].iter().any(|event| matches!(event,
        ProviderEvent::ToolCallStarted { name, .. } if name == codepursuit::WORKSPACE_READ_OPERATION)));
    assert!(provider.normalized[1].iter().any(|event| matches!(event,
        ProviderEvent::ToolCallFinalized { arguments, .. }
            if serde_json::from_str::<Value>(arguments).ok() == Some(json!({"path":"note.txt"})))));
    let carrier = provider.normalized[1]
        .iter()
        .find_map(|event| match event {
            ProviderEvent::AssistantContinuation { continuation, .. } => {
                Some(continuation.as_str())
            }
            _ => None,
        })
        .expect("merged native carrier");
    let public_bytes: usize = provider.normalized[1]
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::AssistantTextDelta { fragment, .. } => Some(fragment.len()),
            _ => None,
        })
        .sum();
    assert_eq!(public_bytes, PUBLIC_TEXT.len());
    let mut native: Value = serde_json::from_str(carrier).unwrap();
    assert!(native["parts"][0]["text"].as_str() == Some(first_thought.as_str()));
    assert!(native["parts"][1]["text"].as_str() == Some(second_thought.as_str()));
    native["parts"].as_array_mut().unwrap().remove(0);
    for binding in native["toolCalls"].as_array_mut().unwrap() {
        binding["partIndex"] = json!(binding["partIndex"].as_u64().unwrap() - 1);
    }
    let second_only_bytes = serde_json::to_vec(&native).unwrap().len() + public_bytes;
    assert!(second_only_bytes < MAX_RESPONSE_REPLAY_BYTES);
    let actual_bytes = carrier.len() + public_bytes;
    assert!(actual_bytes > 262_144);
    assert_eq!(MAX_RESPONSE_REPLAY_BYTES, 262_144);
    let rejection = ResponseRejection::ReplayCapacityExceeded {
        actual_bytes,
        limit_bytes: 262_144,
    };
    assert_eq!(attempts[1].response_rejection(), Some(rejection));
    assert!(
        attempts
            .iter()
            .all(|attempt| attempt.assistant_items().is_empty() && attempt.tool_calls().is_empty())
    );
    assert!(
        !failed_records
            .iter()
            .flat_map(|record| record.events())
            .any(|record| matches!(
                record.event(),
                ReducerEvent::AssistantItemCommitted { .. }
                    | ReducerEvent::ToolProposalRecorded { .. }
                    | ReducerEvent::ToolIntentRecorded { .. }
                    | ReducerEvent::ToolEffectExecutionStarted { .. }
            ))
    );
    println!(
        "gemini_capacity_footprint {}",
        json!({"actual_bytes":actual_bytes,
        "limit_bytes":262144, "second_only_bytes":second_only_bytes,
        "first_checkpoint_bytes":offer.checkpoint.as_str().len(), "tool_execution_count":0})
    );

    drop(product);
    let journal = SqliteRuntimeJournal::open_read_only(&database, session_id.clone()).unwrap();
    assert!(journal.projection() == &failed_projection);
    assert!(journal.records() == failed_records.as_slice());
    let failed_ledger = journal.ledger().to_vec();
    assert!(!failed_ledger.iter().any(|entry| matches!(
        entry,
        SemanticLedgerEntry::FinalAssistantItemCommitted { .. }
            | SemanticLedgerEntry::CanonicalToolIntentRecorded { .. }
            | SemanticLedgerEntry::CanonicalToolOutcomeCommitted { .. }
    )));
    let rejection_index = failed_ledger.iter().position(|entry| matches!(entry,
        SemanticLedgerEntry::ProviderResponseRejectionRecorded { turn_id, attempt_id, rejection: saved }
            if turn_id == turn.id() && attempt_id == attempts[1].id() && *saved == rejection)).unwrap() as u64;
    let reopened_attempts = journal.projection().current_turn().unwrap().attempts();
    assert_eq!(reopened_attempts[0].continuation_offer(), Some(offer));
    assert_eq!(
        reopened_attempts[1].selected_checkpoint_attempt_id(),
        Some(attempts[0].id())
    );
    drop(journal);

    let inspect = normal_cli(&config_path, &session_id, false);
    show_cli(
        "gemini_capacity_failed_inspect",
        &inspect,
        &first_thought,
        &second_thought,
    );
    assert!(inspect.status.success());
    let inspected: Value = serde_json::from_slice(&inspect.stdout).unwrap();
    assert_eq!(inspected["session_id"], session_id.as_str());
    assert_eq!(
        inspected["current_attempt"]["attempt_id"],
        attempts[1].id().as_str()
    );
    assert_eq!(
        inspected["current_attempt"]["response_rejection"],
        json!({
            "kind":"replay_capacity_exceeded", "actual_bytes":actual_bytes, "limit_bytes":262144
        })
    );
    let resume = normal_cli(&config_path, &session_id, true);
    show_cli(
        "gemini_capacity_failed_resume",
        &resume,
        &first_thought,
        &second_thought,
    );
    assert!(resume.status.success());
    let status = String::from_utf8_lossy(&resume.stderr);
    assert!(status.contains("turn=failed"));
    assert!(status.contains("Local response replay capacity exceeded"));
    no_connections(&listener);
    assert_eq!(provider.inner.transcript.len(), 2);
    let journal = SqliteRuntimeJournal::open_read_only(&database, session_id.clone()).unwrap();
    assert!(journal.projection() == &failed_projection);
    assert!(journal.records() == failed_records.as_slice());
    assert!(journal.ledger() == failed_ledger.as_slice());
    drop(journal);

    let config = ProductConfig::from_json(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    let mut product = Product::open_existing(
        config,
        session_id.clone(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    assert!(product.parts_mut().0.projection() == &failed_projection);
    output.clear();
    diagnostics.clear();
    let follow_exit = serve_cli(
        product.parts_mut().0,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        options(FOLLOW_UP),
    );
    let final_projection = product.parts_mut().0.projection().clone();
    let final_records = product.parts_mut().0.records().to_vec();
    println!(
        "gemini_capacity_follow_up {}",
        json!({
            "exit":format!("{follow_exit:?}"), "sends":provider.inner.transcript.len(),
            "turn":final_projection.current_turn().and_then(|turn| turn.terminal()).map(|value| format!("{value:?}")),
            "request_kind":provider.inner.transcript.last().map(|request| match request {
                ProviderRequest::Start { .. } => "start", ProviderRequest::NativeContinuation { .. } => "native_continuation",
                ProviderRequest::Continue { .. } => "continue" })
        })
    );
    assert_eq!(follow_exit.unwrap(), RunExit::Success);
    assert_eq!(provider.inner.transcript.len(), 3);
    let ProviderRequest::Start {
        attempt_id: follow_attempt,
        context,
    } = &provider.inner.transcript[2]
    else {
        panic!("explicit follow-up must start a new ordinary request");
    };
    assert_ne!(follow_attempt, attempts[0].id());
    assert_ne!(follow_attempt, attempts[1].id());
    assert!(context.fragments().iter().any(|fragment| {
        fragment.source() == &ContextFragmentSource::LedgerEntry(rejection_index)
            && fragment.kind() == ContextFragmentKind::AgentInstruction
            && matches!(fragment.content(), ContextFragmentContent::Text(text)
                if text.contains("previous Provider response completed") && text.contains("did not accept")
                    && text.contains(&format!("{actual_bytes} bytes")) && text.contains("262144 bytes"))
    }));
    assert!(!context.fragments().iter().any(|fragment| matches!(
        fragment.content(),
        ContextFragmentContent::AssistantMessage { .. }
            | ContextFragmentContent::ToolCall { .. }
            | ContextFragmentContent::ToolOutcome { .. }
    )));
    let follow_body = std::str::from_utf8(&provider.encoded_bodies[2]).unwrap();
    assert!(!follow_body.contains(TOKEN));
    assert!(!follow_body.contains(CALL_ID));
    assert!(!follow_body.contains(&first_thought));
    assert!(!follow_body.contains(&second_thought));
    let new_turn = final_projection.current_turn().unwrap();
    assert_ne!(new_turn.id(), turn.id());
    assert_eq!(new_turn.terminal(), Some(TurnTerminalState::Committed));
    assert_eq!(new_turn.attempts().len(), 1);
    assert_eq!(new_turn.attempts()[0].id(), follow_attempt);
    assert_eq!(
        new_turn.attempts()[0].outcome(),
        Some(ModelAttemptOutcome::Completed)
    );
    assert_eq!(
        new_turn.attempts()[0].usage(),
        &[gemini_final_usage(Some(5), Some(3), None, Some(1), Some(8))]
    );
    assert!(final_records.starts_with(&failed_records));
    assert!(
        !final_records
            .iter()
            .flat_map(|record| record.events())
            .any(|record| matches!(
                record.event(),
                ReducerEvent::ToolProposalRecorded { .. }
                    | ReducerEvent::ToolIntentRecorded { .. }
                    | ReducerEvent::ToolEffectExecutionStarted { .. }
            ))
    );
    drop(product);
    let journal = SqliteRuntimeJournal::open_read_only(&database, session_id.clone()).unwrap();
    assert!(journal.projection() == &final_projection);
    assert!(journal.records() == final_records.as_slice());
    assert!(journal.ledger().starts_with(&failed_ledger));
    assert!(journal.ledger().iter().any(|entry| matches!(entry,
        SemanticLedgerEntry::FinalAssistantItemCommitted { attempt_id, text, .. }
            if attempt_id == follow_attempt && text == FOLLOW_UP_TEXT)));
    let final_ledger = journal.ledger().to_vec();
    drop(journal);

    let inspect = normal_cli(&config_path, &session_id, false);
    show_cli(
        "gemini_capacity_final_inspect",
        &inspect,
        &first_thought,
        &second_thought,
    );
    assert!(inspect.status.success());
    let inspected: Value = serde_json::from_slice(&inspect.stdout).unwrap();
    assert_eq!(inspected["session_id"], session_id.as_str());
    assert_eq!(
        inspected["current_attempt"]["attempt_id"],
        follow_attempt.as_str()
    );
    assert_eq!(inspected["current_attempt"]["usage"][0]["total_tokens"], 8);
    let resume = normal_cli(&config_path, &session_id, true);
    show_cli(
        "gemini_capacity_final_resume",
        &resume,
        &first_thought,
        &second_thought,
    );
    assert!(resume.status.success());
    assert!(String::from_utf8_lossy(&resume.stderr).contains("turn=committed"));
    no_connections(&listener);
    assert_eq!(provider.inner.transcript.len(), 3);
    let journal = SqliteRuntimeJournal::open_read_only(&database, session_id).unwrap();
    assert!(journal.projection() == &final_projection);
    assert!(journal.records() == final_records.as_slice());
    assert!(journal.ledger() == final_ledger.as_slice());
}

#[test]
fn gemini_long_decode_owner_rejects_oversized_tool_arguments_before_continuation() {
    use codepursuit_core::{ModelAttemptOutcome, ProviderEvent, ProviderTerminalCause};

    const ARGUMENT_BYTES: usize = 64 * 1024 + 1;
    const ARGUMENT_MARKER: &str = "synthetic-private-oversized-tool-path-";

    let empty_argument_bytes = r#"{"path":""}"#.len();
    let path = format!(
        "{ARGUMENT_MARKER}{}",
        "x".repeat(ARGUMENT_BYTES - empty_argument_bytes - ARGUMENT_MARKER.len())
    );
    let arguments = json!({"path":path});
    assert_eq!(
        serde_json::to_string(&arguments).unwrap().len(),
        ARGUMENT_BYTES
    );

    let directory = TestDirectory::new("gemini-long-decode-oversized-tool");
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new("gemini-long-decode-oversized-tool-session").unwrap();
    let workspace_id = WorkspaceId::new("gemini-long-decode-oversized-tool-workspace").unwrap();
    let provider_target = target("gemini", "generate_content")
        .with_model(ProviderModelIdentity::new("gemini-4-carbon").unwrap());
    let descriptor = SessionDescriptor::new(provider_target.clone(), "{}").unwrap();
    let mut runtime = SessionRuntime::create(
        &database,
        directory.path(),
        session_id.clone(),
        workspace_id.clone(),
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let mut provider =
        GeminiLongDecodeProvider::new(provider_target, [gemini_long_decode_first_hop(arguments)]);
    let (setup_exit, setup_diagnostics) =
        prepare_gemini_long_decode_directory(&mut runtime, &mut provider);
    assert_eq!(
        setup_exit,
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(&setup_diagnostics)
    );
    assert!(provider.inner.transcript.is_empty());
    assert!(runtime.projection().current_turn().is_none());
    assert!(
        provider
            .tool_names
            .iter()
            .any(|name| name == codepursuit::WORKSPACE_READ_OPERATION)
    );

    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let exit = serve_cli(
        &mut runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut output,
        &mut diagnostics,
        CliOptions {
            prompt: Some("Read the requested file.".to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: false,
            local_config_display: None,
        },
    );
    let projection = runtime.projection().clone();
    let records = runtime.records().to_vec();
    let first_attempt = projection
        .current_turn()
        .and_then(|turn| turn.attempts().first());
    let offers = provider
        .normalized
        .iter()
        .flatten()
        .filter(|event| matches!(event, ProviderEvent::ContinuationOffered { .. }))
        .count();
    let effect_starts = records
        .iter()
        .flat_map(|record| record.events())
        .filter(|record| {
            matches!(
                record.event(),
                ReducerEvent::ToolEffectExecutionStarted { .. }
            )
        })
        .count();
    println!(
        "gemini_long_decode_oversized_tool_observed exit={exit:?} sends={} \
         turn_terminal={:?} first_terminal={:?} first_usage={:?} offers={offers} effect_starts={effect_starts}",
        provider.inner.transcript.len(),
        projection.current_turn().and_then(|turn| turn.terminal()),
        first_attempt.and_then(|attempt| attempt.terminal_detail()),
        first_attempt.map(|attempt| attempt.usage()),
    );

    assert_eq!(
        provider.inner.transcript.len(),
        1,
        "no continuation may be sent"
    );
    assert!(matches!(provider.encode_results.first(), Some(Ok(()))));
    assert!(provider.tool_names_at_send.first().is_some_and(|names| {
        names
            .iter()
            .any(|name| name == codepursuit::WORKSPACE_READ_OPERATION)
    }));
    assert_eq!(exit.unwrap(), RunExit::Failed);
    let turn = projection.current_turn().unwrap();
    assert_eq!(turn.terminal(), Some(TurnTerminalState::Failed));
    assert_eq!(turn.attempts().len(), 1);
    let attempt = &turn.attempts()[0];
    assert_eq!(attempt.outcome(), Some(ModelAttemptOutcome::Incomplete));
    assert!(attempt.transport_ended());
    assert_eq!(
        attempt.usage(),
        &[gemini_final_usage(
            Some(3),
            Some(65536),
            None,
            Some(65534),
            Some(65539)
        )]
    );
    let Some(ProviderTerminalCause::Incomplete(reason)) = attempt
        .terminal_detail()
        .and_then(|terminal| terminal.cause())
    else {
        panic!("the oversized proposal must retain an incomplete reason");
    };
    let reason = reason.as_str();
    let normalized_reason = reason.to_ascii_lowercase();
    assert!(
        normalized_reason.contains("argument")
            && (normalized_reason.contains("limit")
                || normalized_reason.contains("exceed")
                || normalized_reason.contains("large")),
        "the reason must identify the Tool argument limit: {reason}"
    );
    assert!(!reason.contains("synthetic-private"));
    assert!(!reason.contains("\"path\""));
    assert_eq!(offers, 0);
    assert!(attempt.continuation_offer().is_none());
    assert!(attempt.tool_calls().is_empty());
    assert!(
        records
            .iter()
            .flat_map(|record| record.events())
            .all(|record| !matches!(
                record.event(),
                ReducerEvent::ToolProposalRecorded { .. }
                    | ReducerEvent::ToolIntentRecorded { .. }
                    | ReducerEvent::ToolEffectExecutionStarted { .. }
            ))
    );

    drop(runtime);
    let reopened = SessionRuntime::open(
        &database,
        directory.path(),
        session_id,
        workspace_id,
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    assert_eq!(reopened.projection(), &projection);
    assert_eq!(reopened.records(), records);
    let reopened_attempt = reopened.projection().current_attempt().unwrap();
    assert_eq!(
        reopened_attempt.outcome(),
        Some(ModelAttemptOutcome::Incomplete)
    );
    assert_eq!(
        reopened_attempt.terminal_detail(),
        attempt.terminal_detail()
    );
    assert_eq!(reopened_attempt.usage(), attempt.usage());
    assert!(reopened_attempt.continuation_offer().is_none());
}

#[test]
fn gemini_single_oversized_item_retains_completed_terminal_and_final_usage() {
    use codepursuit_core::{
        ContextFragmentKind, ContextFragmentSource, ModelAttemptOutcome, ProviderEvent,
        ResponseRejection, UsageFinality, UsageSource,
    };

    const ITEM_LIMIT: usize = 64 * 1024;
    let long_path = "x".repeat(ITEM_LIMIT + 1 - r#"{"path":""}"#.len());
    for (label, text_bytes, path, expected_rejection) in [
        ("control", ITEM_LIMIT, "README.md", None),
        (
            "oversized",
            ITEM_LIMIT + 1,
            "README.md",
            Some((
                ResponseRejection::AssistantTextCapacityExceeded {
                    actual_bytes: ITEM_LIMIT + 1,
                    limit_bytes: ITEM_LIMIT,
                },
                "assistant text item",
            )),
        ),
        (
            "oversized-tool",
            10,
            long_path.as_str(),
            Some((
                ResponseRejection::ToolArgumentsCapacityExceeded {
                    actual_bytes: ITEM_LIMIT + 1,
                    limit_bytes: ITEM_LIMIT,
                },
                "tool arguments",
            )),
        ),
    ] {
        let args = json!({"path": path});
        let expected_arguments = args.to_string();
        let directory = TestDirectory::new(&format!("gemini-item-{label}"));
        let database = directory.path().join("runtime.db");
        let session_id = SessionId::new(format!("gemini-item-{label}-session")).unwrap();
        let turn_id = TurnId::new(format!("gemini-item-{label}-turn")).unwrap();
        let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
        let text = "x".repeat(text_bytes);
        let wire = gemini_sse(json!({
            "responseId":"gemini-item-capacity-response",
            "candidates":[{"index":0,"content":{"role":"model","parts":[
                {"text":text.as_str()},
                {"functionCall":{"id":"gemini-item-call","name":"read_file",
                    "args":args}}
            ]},"finishReason":"STOP"}],
            "usageMetadata":{"promptTokenCount":17,"candidatesTokenCount":32000,
                "totalTokenCount":32017}
        }));
        assert!(wire.len() < 16 * 1024 * 1024);
        let mut provider = ScriptedNativeProvider::new(
            Box::new(
                GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap(),
            ),
            vec![NativeExchange {
                chunks: vec![wire.into_bytes()],
                transport_end: NativeTransportEnd::CleanEof,
            }],
        );
        let mut driver = RuntimeDriver::default();
        let mut ids = DeterministicIds::new(format!("gemini-item-{label}")).unwrap();
        let mut planner = FakeToolPlanner::single(
            "read_file",
            &expected_arguments,
            vec!["workspace:README.md".to_owned()],
            Vec::new(),
            EffectId::new(format!("gemini-item-{label}-effect")).unwrap(),
            EffectRecovery::ManualRecovery,
        );
        let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
        let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
        let RuntimeStep::ProviderDispatch {
            attempt_id,
            request,
        } = driver
            .start_turn_step(&mut journal, &mut ids, turn_id, "read the file")
            .unwrap()
        else {
            panic!("{label}: the new Turn must dispatch a Provider request");
        };

        let events = provider.send(request).unwrap();
        assert!(events.iter().all(|event| event.attempt_id() == &attempt_id));
        let fragments: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::AssistantTextDelta { fragment, .. } => Some(fragment.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(fragments.len(), 1, "{label}");
        assert!(
            fragments[0] == text.as_str(),
            "{label}: normalized text differs"
        );
        let carrier_bytes = events
            .iter()
            .find_map(|event| match event {
                ProviderEvent::AssistantContinuation { continuation, .. } => {
                    Some(continuation.as_str().len())
                }
                _ => None,
            })
            .expect("a completed Gemini response retains native parts");
        assert!(text_bytes + carrier_bytes < codepursuit_core::MAX_RESPONSE_REPLAY_BYTES);
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderEvent::ToolCallFinalized { tool_call_id, arguments, .. }
                if tool_call_id.as_str() == "gemini-item-call" && arguments == &expected_arguments
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderEvent::AssistantProposalAccepted { assistant_item_ids, tool_call_ids, .. }
                if assistant_item_ids.len() == 1
                    && tool_call_ids.len() == 1
                    && tool_call_ids[0].as_str() == "gemini-item-call"
        )));
        let usages: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::UsageObserved { usage, .. } => Some(usage.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(usages.len(), 1, "{label}");
        assert_eq!(usages[0].source(), UsageSource::ProviderReported);
        assert_eq!(usages[0].finality(), UsageFinality::Final);
        assert_eq!(usages[0].input_tokens(), Some(17));
        assert_eq!(usages[0].output_tokens(), Some(32_000));
        assert_eq!(usages[0].total_tokens(), Some(32_017));
        assert!(matches!(
            events.as_slice(),
            [.., ProviderEvent::TransportEnded { .. }, ProviderEvent::Terminal { terminal, .. }]
                if terminal.outcome() == ModelAttemptOutcome::Completed
        ));

        let step = driver
            .complete_provider_dispatch(
                &mut journal,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut ids,
                attempt_id,
                Ok(events),
            )
            .unwrap();
        assert_eq!(provider.cursor, 1, "{label}");
        assert_eq!(provider.transcript.len(), 1, "{label}");

        let Some((rejection, reason)) = expected_rejection else {
            assert!(matches!(step, RuntimeStep::EffectDispatch(_)));
            let attempt = journal.projection().current_attempt().unwrap();
            assert_eq!(attempt.outcome(), Some(ModelAttemptOutcome::Completed));
            assert!(attempt.transport_ended());
            assert_eq!(attempt.usage(), usages.as_slice());
            assert_eq!(attempt.response_rejection(), None);
            assert_eq!(attempt.assistant_items().len(), 1);
            assert_eq!(attempt.tool_calls().len(), 1);
            assert_eq!(planner.call_count(), 1);
            eprintln!(
                "{label}: text_bytes={text_bytes} carrier_bytes={carrier_bytes} outcome=Completed final_usage_count={} tool_proposals=1",
                attempt.usage().len()
            );
            continue;
        };

        assert!(matches!(
            step,
            RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Failed))
        ));
        assert_eq!(planner.call_count(), 0);
        assert!(authorizer.observed().is_empty());
        assert!(approval.observed().is_empty());
        let attempt = journal.projection().current_attempt().unwrap();
        assert!(attempt.assistant_items().is_empty());
        assert!(attempt.tool_calls().is_empty());
        assert!(
            !journal
                .records()
                .iter()
                .flat_map(|transaction| transaction.events())
                .any(|record| matches!(
                    record.event(),
                    ReducerEvent::AssistantItemCommitted { .. }
                        | ReducerEvent::ToolProposalRecorded { .. }
                ))
        );
        assert!(!journal.ledger().iter().any(|entry| matches!(
            entry,
            SemanticLedgerEntry::FinalAssistantItemCommitted { .. }
                | SemanticLedgerEntry::CanonicalToolIntentRecorded { .. }
                | SemanticLedgerEntry::CanonicalToolOutcomeCommitted { .. }
        )));
        let saved_projection = journal.projection().clone();
        let saved_records = journal.records().to_vec();
        let saved_ledger = journal.ledger().to_vec();
        drop(journal);

        let mut reopened = SqliteRuntimeJournal::open(&database, session_id).unwrap();
        assert_eq!(reopened.projection(), &saved_projection);
        assert_eq!(reopened.records(), saved_records.as_slice());
        assert_eq!(reopened.ledger(), saved_ledger.as_slice());
        assert_eq!(provider.cursor, 1);
        let attempt = reopened.projection().current_attempt().unwrap();
        eprintln!(
            "{label}: text_bytes={text_bytes} carrier_bytes={carrier_bytes} outcome={:?} terminal={:?} usage={:?} rejection={:?}",
            attempt.outcome(),
            attempt.terminal_detail(),
            attempt.usage(),
            attempt.response_rejection(),
        );
        assert!(
            attempt.outcome() == Some(ModelAttemptOutcome::Completed)
                && attempt.transport_ended()
                && attempt.terminal_detail().is_some_and(|terminal| {
                    terminal.outcome() == ModelAttemptOutcome::Completed
                })
                && attempt.usage() == usages.as_slice(),
            "the complete remote STOP and final usage must survive local item-capacity rejection"
        );
        let report = codepursuit::UsageReport::read(&reopened, None)
            .unwrap()
            .to_json();
        let requests = report["requests"].as_array().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["status"], "completed");
        assert_eq!(requests[0]["response_rejected"], true);
        assert_eq!(requests[0]["provider_final"]["total_tokens"], 32_017);
        assert!(attempt.continuation_offer().is_none());
        assert_eq!(attempt.response_rejection(), Some(rejection));
        let transaction = reopened
            .records()
            .iter()
            .find(|transaction| {
                transaction.events().iter().any(|record| {
                    matches!(
                        record.event(),
                        ReducerEvent::ProviderResponseRejectionRecorded {
                            rejection: observed, ..
                        } if *observed == rejection
                    )
                })
            })
            .expect("the rejection and settlement must be recorded together");
        assert!(transaction.events().iter().any(|record| matches!(
            record.event(),
            ReducerEvent::ProviderUsageRecorded { usage, .. } if usage == &usages[0]
        )));
        assert!(transaction.events().iter().any(|record| matches!(
            record.event(),
            ReducerEvent::ProviderTerminalDetailRecorded { terminal, .. }
                if terminal.outcome() == ModelAttemptOutcome::Completed
        )));
        assert!(
            transaction.events().iter().any(|record| matches!(
                record.event(),
                ReducerEvent::ProviderTransportEnded { .. }
            ))
        );
        assert!(transaction.events().iter().any(|record| matches!(
            record.event(),
            ReducerEvent::ModelAttemptTerminalRecorded {
                outcome: ModelAttemptOutcome::Completed,
                ..
            }
        )));
        assert!(
            transaction
                .events()
                .iter()
                .any(|record| matches!(record.event(), ReducerEvent::TurnFailed { .. }))
        );
        let rejection_index = reopened
            .ledger()
            .iter()
            .position(|entry| {
                matches!(
                    entry,
                    SemanticLedgerEntry::ProviderResponseRejectionRecorded {
                        rejection: observed, ..
                    } if *observed == rejection
                )
            })
            .expect("the item-capacity rejection must be recorded in the ledger")
            as u64;
        let RuntimeStep::ProviderDispatch { request, .. } = driver
            .start_turn_step(
                &mut reopened,
                &mut ids,
                TurnId::new("gemini-item-follow-up").unwrap(),
                "continue with a smaller response",
            )
            .unwrap()
        else {
            panic!("the explicit follow-up must dispatch a Provider request");
        };
        let ProviderRequest::Start { context, .. } = &request else {
            panic!("the follow-up must start a new request");
        };
        assert!(context.fragments().iter().any(|fragment| {
            fragment.source() == &ContextFragmentSource::LedgerEntry(rejection_index)
                && fragment.kind() == ContextFragmentKind::AgentInstruction
                && matches!(fragment.content(), ContextFragmentContent::Text(text)
                    if text.contains("previous Provider response completed")
                        && text.contains("did not accept")
                        && text.contains(reason)
                        && text.contains("65537 bytes")
                        && text.contains("65536 bytes"))
        }));
        assert!(!context.fragments().iter().any(|fragment| matches!(
            fragment.kind(),
            ContextFragmentKind::AssistantText | ContextFragmentKind::ToolCall
        )));
        provider
            .adapter
            .encode_request(&request, None)
            .expect("the explicit Gemini follow-up must encode");
        assert_eq!(provider.cursor, 1);
    }
}

#[test]
fn unaccepted_chat_public_delta_is_observed_durably_after_abnormal_eof() {
    const COMPLETE: &str = "A07 completed control.";
    const PARTIAL: &str = "A07_PARTIAL_PUBLIC_71: 部分回答，未完成。 café ✓";

    assert_eq!(PARTIAL.len(), 60);
    let directory = TestDirectory::new("unaccepted-chat-public-delta");
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new("unaccepted-chat-public-delta-session").unwrap();
    let first_turn_id = TurnId::new("completed-control").unwrap();
    let second_turn_id = TurnId::new("partial-response").unwrap();
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();

    let complete = chat_sse(vec![json!({
        "id":"a07-control", "model":"custom-fixture-model-v1",
        "choices":[{"index":0,"delta":{"role":"assistant","content":COMPLETE},"finish_reason":"stop"}]
    })]);
    let partial = format!(
        "data: {}\n\n",
        json!({
            "id":"a07-partial", "model":"custom-fixture-model-v1",
            "choices":[{"index":0,"delta":{"role":"assistant","content":PARTIAL},"finish_reason":null}]
        })
    );
    let empty_delta = format!(
        "data: {}\n\n",
        json!({
            "id":"a07-partial", "model":"custom-fixture-model-v1",
            "choices":[{"index":0,"delta":{},"finish_reason":null}]
        })
    );
    let mut provider = ScriptedNativeProvider::new(
        Box::new(
            ChatCompletionsAdapter::new(
                target("custom", "chat_completions"),
                ChatCompletionsDialect::Custom,
            )
            .unwrap(),
        ),
        vec![
            NativeExchange {
                chunks: vec![complete.into_bytes()],
                transport_end: NativeTransportEnd::CleanEof,
            },
            NativeExchange {
                chunks: vec![partial.into_bytes(), empty_delta.into_bytes()],
                transport_end: NativeTransportEnd::CleanEof,
            },
        ],
    );
    let mut driver = RuntimeDriver::default();
    let mut ids = DeterministicIds::new("a07-partial").unwrap();
    let mut planner = FakeToolPlanner::ordered("unused", "{}", vec![], vec![], vec![]);
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Denied);
    let mut approval = ScriptedApproval::new(ApprovalDecision::Deny);
    let mut executor = FakeEffectExecutor::scripted(Vec::new());

    assert_eq!(
        driver
            .run_turn(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut ids,
                first_turn_id.clone(),
                "complete the control answer",
            )
            .unwrap(),
        TurnTerminalState::Committed
    );
    let first_turn = journal.projection().current_turn().unwrap();
    assert_eq!(first_turn.id(), &first_turn_id);
    assert_eq!(first_turn.terminal(), Some(TurnTerminalState::Committed));
    assert_eq!(first_turn.attempts().len(), 1);
    let first_attempt = &first_turn.attempts()[0];
    assert_eq!(
        first_attempt.outcome(),
        Some(codepursuit_core::ModelAttemptOutcome::Completed)
    );
    assert_eq!(first_attempt.assistant_items().len(), 1);
    let first_attempt_id = first_attempt.id().clone();
    let first_item_id = first_attempt.assistant_items()[0].clone();

    let RuntimeStep::ProviderDispatch {
        attempt_id: second_attempt_id,
        request,
    } = driver
        .start_turn_step(
            &mut journal,
            &mut ids,
            second_turn_id.clone(),
            "produce the partial response",
        )
        .unwrap()
    else {
        panic!("the second Turn must dispatch a Provider request");
    };
    assert_ne!(second_attempt_id, first_attempt_id);
    let events = provider.send(request).unwrap();
    let [
        codepursuit_core::ProviderEvent::AssistantItemStarted {
            attempt_id: started_attempt,
            assistant_item_id: started_item,
        },
        codepursuit_core::ProviderEvent::AssistantTextDelta {
            attempt_id: delta_attempt,
            assistant_item_id: delta_item,
            fragment,
        },
        codepursuit_core::ProviderEvent::TransportEnded {
            attempt_id: ended_attempt,
        },
        codepursuit_core::ProviderEvent::Terminal {
            attempt_id: terminal_attempt,
            terminal,
        },
    ] = events.as_slice()
    else {
        panic!("the real Chat normalizer must retain the unaccepted public delta: {events:?}");
    };
    assert_eq!(started_attempt, &second_attempt_id);
    assert_eq!(delta_attempt, &second_attempt_id);
    assert_eq!(ended_attempt, &second_attempt_id);
    assert_eq!(terminal_attempt, &second_attempt_id);
    assert_eq!(started_item, delta_item);
    assert_eq!(fragment, PARTIAL);
    let model = target("custom", "chat_completions").model().clone();
    let expected_eof = codepursuit_core::ProviderTerminal::abnormal_eof().with_models(
        codepursuit_core::ProviderRequestModels::new(model.clone(), Some(model)),
    );
    assert_eq!(terminal, &expected_eof);
    let second_item_id = started_item.clone();

    assert!(matches!(
        driver
            .complete_provider_dispatch(
                &mut journal,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut ids,
                second_attempt_id.clone(),
                Ok(events),
            )
            .unwrap(),
        RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Failed))
    ));
    let second_turn = journal.projection().current_turn().unwrap();
    assert_eq!(second_turn.id(), &second_turn_id);
    assert_eq!(second_turn.terminal(), Some(TurnTerminalState::Failed));
    assert_eq!(second_turn.attempts().len(), 1);
    let second_attempt = &second_turn.attempts()[0];
    assert_eq!(second_attempt.id(), &second_attempt_id);
    assert!(second_attempt.transport_ended());
    assert_eq!(
        second_attempt.outcome(),
        Some(codepursuit_core::ModelAttemptOutcome::OutcomeUnknown)
    );
    assert_eq!(second_attempt.terminal_detail(), Some(&expected_eof));
    assert!(second_attempt.usage().is_empty());
    assert!(second_attempt.diagnostics().is_empty());
    assert!(second_attempt.response_rejection().is_none());
    assert!(second_attempt.assistant_items().is_empty());
    assert!(second_attempt.tool_calls().is_empty());
    assert_eq!(provider.cursor, 2);
    assert_eq!(provider.transcript.len(), 2);
    assert_eq!(planner.call_count(), 0);
    assert!(authorizer.observed().is_empty());
    assert!(approval.observed().is_empty());
    assert_eq!(executor.call_count(), 0);

    let committed = journal
        .ledger()
        .iter()
        .filter_map(|entry| match entry {
            SemanticLedgerEntry::FinalAssistantItemCommitted {
                turn_id,
                attempt_id,
                assistant_item_id,
                text,
                ..
            } => Some((turn_id, attempt_id, assistant_item_id, text.as_str())),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        committed,
        vec![(&first_turn_id, &first_attempt_id, &first_item_id, COMPLETE)]
    );
    let committed_events = journal
        .records()
        .iter()
        .flat_map(|transaction| transaction.events())
        .filter_map(|record| match record.event() {
            ReducerEvent::AssistantItemCommitted { attempt_id, item } => {
                Some((attempt_id, item.assistant_item_id(), item.text()))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        committed_events,
        vec![(&first_attempt_id, &first_item_id, COMPLETE)]
    );
    assert!(journal.records().iter().all(|transaction| {
        transaction
            .events()
            .iter()
            .all(|record| !matches!(record.event(), ReducerEvent::ToolProposalRecorded { .. }))
    }));
    let terminal_command = journal
        .records()
        .iter()
        .find(|transaction| {
            transaction.events().iter().any(|record| {
                matches!(
                    record.event(),
                    ReducerEvent::ModelAttemptTerminalRecorded {
                        attempt_id,
                        outcome: codepursuit_core::ModelAttemptOutcome::OutcomeUnknown,
                    } if attempt_id == &second_attempt_id
                )
            })
        })
        .expect("the second attempt must have a recorded terminal")
        .command_id()
        .as_str()
        .to_owned();

    let read_observations = || {
        let connection = rusqlite::Connection::open_with_flags(
            &database,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let mut statement = connection
            .prepare(
                "SELECT turn_id, command_id, payload_json FROM execution_events
                 WHERE session_id = ?1
                   AND json_extract(payload_json, '$.kind') = 'ProviderOutputObserved'
                 ORDER BY sequence",
            )
            .unwrap();
        let rows = statement
            .query_map([session_id.as_str()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .unwrap();
        rows.map(|row| {
            let (turn_id, command_id, payload) = row.unwrap();
            (
                turn_id,
                command_id,
                serde_json::from_str::<Value>(&payload).unwrap(),
            )
        })
        .collect::<Vec<_>>()
    };
    let observations_before_reopen = read_observations();
    let live_projection = journal.projection().clone();
    let live_records = journal.records().to_vec();
    let live_ledger = journal.ledger().to_vec();
    drop(journal);

    let reopened = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
    assert_eq!(reopened.projection(), &live_projection);
    assert_eq!(reopened.records(), live_records);
    assert_eq!(reopened.ledger(), live_ledger);
    let replayed = reopened.replay().unwrap();
    assert_eq!(replayed.projection, live_projection);
    assert_eq!(replayed.ledger, live_ledger);
    assert_eq!(provider.cursor, 2);
    assert_eq!(provider.transcript.len(), 2);
    let observations = read_observations();
    assert_eq!(observations, observations_before_reopen);

    assert_eq!(
        observations.len(),
        1,
        "the unaccepted public delta must have its own durable observation"
    );
    let (turn_id, command_id, event) = &observations[0];
    assert_eq!(turn_id, second_turn_id.as_str());
    assert_eq!(command_id, &terminal_command);
    let payload = &event["payload"];
    assert_eq!(
        payload["attempt_id"].as_str(),
        Some(second_attempt_id.as_str())
    );
    let observation = &payload["observation"];
    let items = observation["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(
        items[0]["assistant_item_id"].as_str(),
        Some(second_item_id.as_str())
    );
    assert_eq!(items[0]["text"].as_str(), Some(PARTIAL));
    assert_eq!(items[0]["text"].as_str().unwrap().len(), 60);
    assert_eq!(items[0]["observed_bytes"].as_u64(), Some(60));
    assert_eq!(observation["omitted_items"].as_u64(), Some(0));
    assert_eq!(observation["omitted_bytes"].as_u64(), Some(0));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PartialNativeExpectation {
    Retained,
    RejectedUnsafe,
    Discarded,
}

struct PartialNativeFixture {
    case: &'static str,
    adapter: Box<dyn NativeProviderAdapter>,
    chunks: Vec<Vec<u8>>,
    transport_end: NativeTransportEnd,
    expectation: PartialNativeExpectation,
    public_text: &'static str,
    private_markers: &'static [&'static str],
}

#[derive(Debug, PartialEq, Eq)]
struct PartialNativeStorageSnapshot {
    observations: Vec<(String, String, Value)>,
    event_payloads: Vec<String>,
    ledger_payloads: Vec<(String, String)>,
}

fn partial_native_storage_snapshot(
    database: &Path,
    session_id: &SessionId,
) -> PartialNativeStorageSnapshot {
    let connection =
        rusqlite::Connection::open_with_flags(database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let mut statement = connection
        .prepare(
            "SELECT turn_id, command_id, payload_json FROM execution_events
             WHERE session_id = ?1 ORDER BY sequence",
        )
        .unwrap();
    let rows = statement
        .query_map([session_id.as_str()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .unwrap();
    let mut observations = Vec::new();
    let mut event_payloads = Vec::new();
    for row in rows {
        let (turn_id, command_id, payload) = row.unwrap();
        let event: Value = serde_json::from_str(&payload).unwrap();
        if event["kind"].as_str() == Some("ProviderOutputObserved") {
            observations.push((turn_id, command_id, event));
        }
        event_payloads.push(payload);
    }
    let mut statement = connection
        .prepare(
            "SELECT command_id, payload_json FROM semantic_ledger
             WHERE session_id = ?1 ORDER BY command_id, ordinal",
        )
        .unwrap();
    let ledger_payloads = statement
        .query_map([session_id.as_str()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    PartialNativeStorageSnapshot {
        observations,
        event_payloads,
        ledger_payloads,
    }
}

fn assert_partial_native_observation(fixture: PartialNativeFixture) {
    use codepursuit_core::{
        ModelAttemptOutcome, ProviderDiagnosticDisposition, ProviderEvent, ProviderTerminal,
        ProviderTerminalCause,
    };

    let directory = TestDirectory::new(fixture.case);
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new(format!("{}-session", fixture.case)).unwrap();
    let turn_id = TurnId::new(format!("{}-turn", fixture.case)).unwrap();
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    let mut provider = ScriptedNativeProvider::new(
        fixture.adapter,
        vec![NativeExchange {
            chunks: fixture.chunks,
            transport_end: fixture.transport_end,
        }],
    );
    let mut driver = RuntimeDriver::default();
    let mut ids = DeterministicIds::new(fixture.case).unwrap();
    let mut planner = FakeToolPlanner::ordered("unused", "{}", vec![], vec![], vec![]);
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Denied);
    let mut approval = ScriptedApproval::new(ApprovalDecision::Deny);
    let executor = FakeEffectExecutor::scripted(Vec::new());
    let RuntimeStep::ProviderDispatch {
        attempt_id,
        request,
    } = driver
        .start_turn_step(
            &mut journal,
            &mut ids,
            turn_id.clone(),
            "observe an unaccepted response",
        )
        .unwrap()
    else {
        panic!("{}: expected a Provider dispatch", fixture.case);
    };

    if fixture.expectation == PartialNativeExpectation::Discarded {
        let mut preview = provider.adapter.live_preview(&attempt_id).unwrap();
        let preview_events = preview.push(&provider.exchanges[0].chunks[..1]).unwrap();
        assert!(
            preview_events.iter().any(|event| matches!(
                event,
                ProviderEvent::AssistantTextDelta { fragment, .. } if fragment == fixture.public_text
            )),
            "{}: the first native frame must expose the text before the policy terminal",
            fixture.case
        );
    }

    let events = provider.send(request).unwrap();
    let deltas = events
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::AssistantTextDelta {
                attempt_id,
                assistant_item_id,
                fragment,
            } => Some((attempt_id, assistant_item_id, fragment.as_str())),
            _ => None,
        })
        .collect::<Vec<_>>();
    let item_id = if fixture.expectation == PartialNativeExpectation::Discarded {
        assert!(
            deltas.is_empty(),
            "{}: adapter must discard the text",
            fixture.case
        );
        None
    } else {
        assert_eq!(deltas.len(), 1, "{}", fixture.case);
        assert_eq!(deltas[0].0, &attempt_id, "{}", fixture.case);
        assert_eq!(deltas[0].2, fixture.public_text, "{}", fixture.case);
        Some((*deltas[0].1).clone())
    };
    let rejected_unsafe = events.iter().any(|event| {
        matches!(
            event,
            ProviderEvent::DiagnosticObserved { diagnostic, .. }
                if diagnostic.disposition() == ProviderDiagnosticDisposition::RejectedUnsafe
        )
    });
    assert_eq!(
        rejected_unsafe,
        fixture.expectation == PartialNativeExpectation::RejectedUnsafe,
        "{}",
        fixture.case
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            ProviderEvent::AssistantProposalAccepted { .. } | ProviderEvent::UsageObserved { .. }
        )),
        "{}",
        fixture.case
    );
    for &marker in fixture.private_markers {
        assert!(!format!("{events:?}").contains(marker), "{}", fixture.case);
    }
    let terminal = events
        .iter()
        .find_map(|event| match event {
            ProviderEvent::Terminal { terminal, .. } => Some(terminal.clone()),
            _ => None,
        })
        .expect("native normalization must return a terminal");
    match fixture.expectation {
        PartialNativeExpectation::Retained => {
            let expected = match fixture.transport_end {
                NativeTransportEnd::CleanEof => ProviderTerminal::abnormal_eof(),
                NativeTransportEnd::LocalAbort => ProviderTerminal::local_transport_abort(),
                _ => panic!("{}: unexpected transport", fixture.case),
            };
            let (kind, surface, reported) = match fixture.case {
                "partial-openai-eof" => ("openai", "responses", false),
                "partial-anthropic-abort" => ("anthropic", "messages", true),
                "partial-gemini-eof" => ("gemini", "generate_content", false),
                "partial-chat-abort" => ("custom", "chat_completions", true),
                _ => panic!("unexpected retained response: {}", fixture.case),
            };
            let model = target(kind, surface).model().clone();
            let expected = expected.with_models(codepursuit_core::ProviderRequestModels::new(
                model.clone(),
                reported.then_some(model),
            ));
            assert_eq!(terminal, expected, "{}", fixture.case);
        }
        PartialNativeExpectation::RejectedUnsafe => {
            assert_eq!(
                terminal.outcome(),
                ModelAttemptOutcome::Failed,
                "{}",
                fixture.case
            );
            assert!(matches!(
                terminal.cause(),
                Some(ProviderTerminalCause::Failure(_))
            ));
        }
        PartialNativeExpectation::Discarded => {
            assert_eq!(
                terminal.outcome(),
                ModelAttemptOutcome::Refused,
                "{}",
                fixture.case
            );
            assert!(matches!(
                terminal.cause(),
                Some(ProviderTerminalCause::Refusal(_))
            ));
        }
    }

    assert!(
        matches!(
            driver
                .complete_provider_dispatch(
                    &mut journal,
                    &mut planner,
                    &mut authorizer,
                    &mut approval,
                    &mut ids,
                    attempt_id.clone(),
                    Ok(events),
                )
                .unwrap(),
            RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Failed))
        ),
        "{}",
        fixture.case
    );
    let turn = journal.projection().current_turn().unwrap();
    assert_eq!(turn.id(), &turn_id, "{}", fixture.case);
    assert_eq!(
        turn.terminal(),
        Some(TurnTerminalState::Failed),
        "{}",
        fixture.case
    );
    assert_eq!(turn.attempts().len(), 1, "{}", fixture.case);
    let attempt = &turn.attempts()[0];
    assert_eq!(attempt.id(), &attempt_id, "{}", fixture.case);
    assert_eq!(
        attempt.terminal_detail(),
        Some(&terminal),
        "{}",
        fixture.case
    );
    assert_eq!(
        attempt.outcome(),
        Some(terminal.outcome()),
        "{}",
        fixture.case
    );
    assert!(attempt.transport_ended(), "{}", fixture.case);
    assert!(attempt.usage().is_empty(), "{}", fixture.case);
    assert_eq!(
        attempt.diagnostics().iter().any(|diagnostic| {
            diagnostic.disposition() == ProviderDiagnosticDisposition::RejectedUnsafe
        }),
        rejected_unsafe,
        "{}",
        fixture.case
    );
    assert!(attempt.assistant_items().is_empty(), "{}", fixture.case);
    assert!(attempt.tool_calls().is_empty(), "{}", fixture.case);
    assert_eq!(provider.cursor, 1, "{}", fixture.case);
    assert_eq!(provider.transcript.len(), 1, "{}", fixture.case);
    assert_eq!(planner.call_count(), 0, "{}", fixture.case);
    assert!(authorizer.observed().is_empty(), "{}", fixture.case);
    assert!(approval.observed().is_empty(), "{}", fixture.case);
    assert_eq!(executor.call_count(), 0, "{}", fixture.case);
    assert!(
        journal.ledger().iter().all(|entry| !matches!(
            entry,
            SemanticLedgerEntry::FinalAssistantItemCommitted { .. }
                | SemanticLedgerEntry::CanonicalToolIntentRecorded { .. }
                | SemanticLedgerEntry::CanonicalToolOutcomeCommitted { .. }
        )),
        "{}",
        fixture.case
    );
    let terminal_command = journal
        .records()
        .iter()
        .find(|transaction| {
            transaction.events().iter().any(|record| matches!(
                record.event(),
                ReducerEvent::ModelAttemptTerminalRecorded { attempt_id: id, .. } if id == &attempt_id
            ))
        })
        .expect("the original attempt terminal must be recorded")
        .command_id()
        .as_str()
        .to_owned();
    assert!(
        journal.records().iter().all(|transaction| {
            transaction.events().iter().all(|record| {
                !matches!(
                    record.event(),
                    ReducerEvent::AssistantItemCommitted { .. }
                        | ReducerEvent::ToolProposalRecorded { .. }
                )
            })
        }),
        "{}",
        fixture.case
    );

    let saved_projection = journal.projection().clone();
    let saved_records = journal.records().to_vec();
    let saved_ledger = journal.ledger().to_vec();
    let saved_storage = partial_native_storage_snapshot(&database, &session_id);
    drop(journal);
    let reopened = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
    assert_eq!(reopened.projection(), &saved_projection, "{}", fixture.case);
    assert_eq!(reopened.records(), saved_records, "{}", fixture.case);
    assert_eq!(reopened.ledger(), saved_ledger, "{}", fixture.case);
    assert_eq!(provider.transcript.len(), 1, "{}", fixture.case);
    let storage = partial_native_storage_snapshot(&database, &session_id);
    assert_eq!(storage, saved_storage, "{}", fixture.case);
    let PartialNativeStorageSnapshot {
        observations,
        event_payloads,
        ledger_payloads,
    } = storage;
    assert!(
        ledger_payloads
            .iter()
            .all(|(_, payload)| !payload.contains(fixture.public_text)),
        "{}",
        fixture.case
    );
    for &marker in fixture.private_markers {
        assert!(
            event_payloads
                .iter()
                .all(|payload| !payload.contains(marker))
                && ledger_payloads
                    .iter()
                    .all(|(_, payload)| !payload.contains(marker)),
            "{}",
            fixture.case
        );
    }
    let ledger_observations = ledger_payloads
        .iter()
        .map(|(command_id, payload)| {
            let entry: Value = serde_json::from_str(payload).unwrap();
            (command_id, entry)
        })
        .filter(|(_, entry)| entry["kind"].as_str() == Some("ProviderOutputObserved"))
        .collect::<Vec<_>>();
    if fixture.expectation == PartialNativeExpectation::Retained {
        assert_eq!(observations.len(), 1, "{}", fixture.case);
        let (observed_turn, observed_command, event) = &observations[0];
        assert_eq!(observed_turn, turn_id.as_str(), "{}", fixture.case);
        assert_eq!(observed_command, &terminal_command, "{}", fixture.case);
        let payload = &event["payload"];
        assert_eq!(
            payload["attempt_id"].as_str(),
            Some(attempt_id.as_str()),
            "{}",
            fixture.case
        );
        let observation = &payload["observation"];
        let items = observation["items"].as_array().unwrap();
        assert_eq!(items.len(), 1, "{}", fixture.case);
        assert_eq!(
            items[0]["assistant_item_id"].as_str(),
            item_id.as_ref().map(|id| id.as_str()),
            "{}",
            fixture.case
        );
        assert_eq!(
            items[0]["text"].as_str(),
            Some(fixture.public_text),
            "{}",
            fixture.case
        );
        assert_eq!(
            items[0]["observed_bytes"].as_u64(),
            Some(u64::try_from(fixture.public_text.len()).unwrap()),
            "{}",
            fixture.case
        );
        assert_eq!(
            observation["omitted_items"].as_u64(),
            Some(0),
            "{}",
            fixture.case
        );
        assert_eq!(
            observation["omitted_bytes"].as_u64(),
            Some(0),
            "{}",
            fixture.case
        );
        assert_eq!(ledger_observations.len(), 1, "{}", fixture.case);
        let (ledger_command, entry) = &ledger_observations[0];
        assert_eq!(*ledger_command, &terminal_command, "{}", fixture.case);
        let metadata = &entry["payload"];
        assert_eq!(
            metadata["turn_id"].as_str(),
            Some(turn_id.as_str()),
            "{}",
            fixture.case
        );
        assert_eq!(
            metadata["attempt_id"].as_str(),
            Some(attempt_id.as_str()),
            "{}",
            fixture.case
        );
        let metadata_items = metadata["observation"]["items"].as_array().unwrap();
        assert_eq!(metadata_items.len(), 1, "{}", fixture.case);
        assert_eq!(
            metadata_items[0]["assistant_item_id"].as_str(),
            item_id.as_ref().map(|id| id.as_str()),
            "{}",
            fixture.case
        );
        let byte_count = Some(u64::try_from(fixture.public_text.len()).unwrap());
        assert_eq!(metadata_items[0]["observed_bytes"].as_u64(), byte_count);
        assert_eq!(metadata_items[0]["retained_bytes"].as_u64(), byte_count);
    } else {
        assert!(observations.is_empty(), "{}", fixture.case);
        assert!(ledger_observations.is_empty(), "{}", fixture.case);
        assert!(
            event_payloads
                .iter()
                .all(|payload| !payload.contains(fixture.public_text)),
            "{}",
            fixture.case
        );
    }
}

#[test]
fn native_partial_public_text_survives_missing_proof_and_local_abort() {
    const PUBLIC: &str = "A07 native public Ω";
    const ANTHROPIC_PRIVATE: &str = "A07 anthropic private thinking";
    const CHAT_PRIVATE: &str = "A07 chat private reasoning";
    const GEMINI_PRIVATE: &str = "A07 gemini private thought";
    let openai = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"partial-openai","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"partial-openai-item","type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.content_part.added","item_id":"partial-openai-item","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        json!({"type":"response.output_text.delta","item_id":"partial-openai-item","output_index":0,"content_index":0,"delta":PUBLIC}),
    ]);
    let anthropic = anthropic_sse(vec![
        json!({"type":"message_start","message":{"id":"partial-anthropic","type":"message","role":"assistant","content":[],"model":"anthropic-fixture-model-v1","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":ANTHROPIC_PRIVATE}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"A07 private signature"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":PUBLIC}}),
    ]);
    let gemini = gemini_sse(json!({
        "responseId":"partial-gemini",
        "candidates":[{"index":0,"content":{"role":"model","parts":[
            {"text":GEMINI_PRIVATE,"thought":true}, {"text":PUBLIC}
        ]}}]
    }));
    let chat = format!(
        "data: {}\n\n",
        json!({
            "id":"partial-chat", "model":"custom-fixture-model-v1",
            "choices":[{"index":0,"delta":{"role":"assistant","content":PUBLIC,"reasoning":CHAT_PRIVATE},"finish_reason":null}]
        })
    );
    let fixtures = vec![
        PartialNativeFixture {
            case: "partial-openai-eof",
            adapter: Box::new(OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap()),
            chunks: vec![openai.into_bytes()],
            transport_end: NativeTransportEnd::CleanEof,
            expectation: PartialNativeExpectation::Retained,
            public_text: PUBLIC,
            private_markers: &[],
        },
        PartialNativeFixture {
            case: "partial-anthropic-abort",
            adapter: Box::new(
                AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap(),
            ),
            chunks: vec![anthropic.into_bytes()],
            transport_end: NativeTransportEnd::LocalAbort,
            expectation: PartialNativeExpectation::Retained,
            public_text: PUBLIC,
            private_markers: &[ANTHROPIC_PRIVATE, "A07 private signature"],
        },
        PartialNativeFixture {
            case: "partial-gemini-eof",
            adapter: Box::new(
                GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap(),
            ),
            chunks: vec![gemini.into_bytes()],
            transport_end: NativeTransportEnd::CleanEof,
            expectation: PartialNativeExpectation::Retained,
            public_text: PUBLIC,
            private_markers: &[GEMINI_PRIVATE],
        },
        PartialNativeFixture {
            case: "partial-chat-abort",
            adapter: Box::new(
                ChatCompletionsAdapter::new(
                    target("custom", "chat_completions"),
                    ChatCompletionsDialect::Custom,
                )
                .unwrap(),
            ),
            chunks: vec![chat.into_bytes()],
            transport_end: NativeTransportEnd::LocalAbort,
            expectation: PartialNativeExpectation::Retained,
            public_text: PUBLIC,
            private_markers: &[CHAT_PRIVATE],
        },
    ];
    for fixture in fixtures {
        assert_partial_native_observation(fixture);
    }
}

#[test]
fn rejected_unsafe_native_public_delta_is_not_observed() {
    const PUBLIC: &str = "A07 unsafe public delta";
    let response = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"unsafe-openai","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"unsafe-openai-item","type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.content_part.added","item_id":"unsafe-openai-item","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        json!({"type":"response.output_text.delta","item_id":"unsafe-openai-item","output_index":0,"content_index":0,"delta":PUBLIC}),
        json!({"type":"response.future_semantic"}),
    ]);
    assert_partial_native_observation(PartialNativeFixture {
        case: "partial-openai-unsafe",
        adapter: Box::new(OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap()),
        chunks: vec![response.into_bytes()],
        transport_end: NativeTransportEnd::CleanEof,
        expectation: PartialNativeExpectation::RejectedUnsafe,
        public_text: PUBLIC,
        private_markers: &[],
    });
}

#[test]
fn native_policy_terminal_does_not_observe_discarded_preview_text() {
    const PUBLIC: &str = "A07 safety-discarded public delta";
    let first = gemini_sse(json!({
        "responseId":"safety-gemini",
        "candidates":[{"index":0,"content":{"role":"model","parts":[{"text":PUBLIC}]}}]
    }));
    let safety = gemini_sse(json!({
        "responseId":"safety-gemini",
        "candidates":[{"index":0,"finishReason":"SAFETY"}]
    }));
    assert_partial_native_observation(PartialNativeFixture {
        case: "partial-gemini-safety",
        adapter: Box::new(
            GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap(),
        ),
        chunks: vec![first.into_bytes(), safety.into_bytes()],
        transport_end: NativeTransportEnd::CleanEof,
        expectation: PartialNativeExpectation::Discarded,
        public_text: PUBLIC,
        private_markers: &[],
    });
}

#[test]
fn shared_chat_completions_fixture_round_trips_through_runtime_and_sqlite() {
    let tool = chat_sse(vec![
        json!({"id":"kimi-runtime-tool","model":"kimi-fixture-model-v1","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call-1","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"README.md\"}"}}]},"finish_reason":null}]}),
        json!({"id":"kimi-runtime-tool","model":"kimi-fixture-model-v1","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":4,"total_tokens":14}}),
    ]);
    let assistant = chat_sse(vec![json!({
        "id":"kimi-runtime-assistant",
        "model":"kimi-fixture-model-v1",
        "choices":[{"index":0,"delta":{"role":"assistant","content":"done 🧶"},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":20,"completion_tokens":3,"total_tokens":23},
    })]);
    assert_native_runtime_roundtrip(
        "kimi",
        Box::new(
            ChatCompletionsAdapter::new(
                target("kimi", "chat_completions"),
                ChatCompletionsDialect::Kimi,
            )
            .unwrap(),
        ),
        &tool,
        &assistant,
    );
}

#[test]
fn kimi_plaintext_reasoning_multi_call_runtime_reopens_and_retains_summary_tail() {
    const PRIVATE_REASONING: &str = "PRIVATE-KIMI-REASONING-CANARY";
    const OUTPUT_A: &str = "PUBLIC-KIMI-OUTPUT-A";
    const OUTPUT_B: &str = "PUBLIC-KIMI-OUTPUT-B";
    const VISIBLE_ANSWER: &str = "The two Kimi files were inspected.";
    const SUMMARY: &str = "PUBLIC-KIMI-SUMMARY";

    let directory = TestDirectory::new("kimi-private-multi-call");
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new("kimi-private-multi-call-session").unwrap();
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    let tool_response = chat_sse(vec![
        json!({
            "id":"kimi-private-tool",
            "model":"kimi-fixture-model-v1",
            "choices":[{"index":0,"delta":{
                "role":"assistant",
                "reasoning_content":"",
                "tool_calls":[{"index":0,"id":"kimi-call-a","type":"function",
                    "function":{"name":"read_file","arguments":r#"{"path":"A.txt"}"#}}]
            },"finish_reason":null}]
        }),
        json!({
            "id":"kimi-private-tool",
            "model":"kimi-fixture-model-v1",
            "choices":[{"index":0,"delta":{
                "reasoning_content":PRIVATE_REASONING,
                "tool_calls":[{"index":1,"id":"kimi-call-b","type":"function",
                    "function":{"name":"read_file","arguments":r#"{"path":"B.txt"}"#}}]
            },"finish_reason":null}]
        }),
        json!({
            "id":"kimi-private-tool",
            "model":"kimi-fixture-model-v1",
            "choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],
            "usage":{"prompt_tokens":10,"completion_tokens":8,"total_tokens":18}
        }),
    ]);
    let final_response = chat_sse(vec![json!({
        "id":"kimi-private-final",
        "model":"kimi-fixture-model-v1",
        "choices":[{"index":0,"delta":{
            "role":"assistant",
            "content":VISIBLE_ANSWER
        },"finish_reason":"stop"}],
        "usage":{"prompt_tokens":30,"completion_tokens":9,"total_tokens":39}
    })]);

    let mut tool_bytes = tool_response.into_bytes();
    let split_at = tool_bytes.len() / 2;
    let split_tail = tool_bytes.split_off(split_at);
    let mut provider = ScriptedNativeProvider::new(
        Box::new(
            ChatCompletionsAdapter::new(
                target("kimi", "chat_completions"),
                ChatCompletionsDialect::Kimi,
            )
            .unwrap(),
        ),
        vec![NativeExchange {
            chunks: vec![tool_bytes, split_tail],
            transport_end: NativeTransportEnd::CleanEof,
        }],
    );
    let mut planner = TwoCallPlanner::default();
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut executor = FakeEffectExecutor::scripted(vec![
        FakeEffectStep::returned(EffectOutcome::Applied, OUTPUT_A),
        FakeEffectStep::returned(EffectOutcome::Applied, OUTPUT_B),
    ]);
    let mut ids = DeterministicIds::new("kimi-private-multi-call-runtime").unwrap();
    let mut driver = RuntimeDriver::default();

    let RuntimeStep::ProviderDispatch {
        attempt_id,
        request,
    } = driver
        .start_turn_step(
            &mut journal,
            &mut ids,
            TurnId::new("kimi-private-multi-call-turn").unwrap(),
            "inspect A.txt and B.txt, then report",
        )
        .unwrap()
    else {
        panic!("a new Turn dispatches the first Provider request")
    };
    let first_events = provider.send(request).unwrap();
    let RuntimeStep::EffectDispatch(first_dispatch) = driver
        .complete_provider_dispatch(
            &mut journal,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut ids,
            attempt_id,
            Ok(first_events),
        )
        .unwrap()
    else {
        panic!("the first Kimi Tool call must reach its effect")
    };
    let first_request = first_dispatch.request();
    let first_attempt_id = first_request.attempt_id().clone();
    let first_tool_call_id = first_request.intent().tool_call_id().clone();
    let first_intent_digest = first_request.intent().digest().clone();
    let first_effect_id = first_request.effect().effect_id().clone();
    let first_completion = executor.execute(*first_dispatch).unwrap();
    let RuntimeStep::EffectDispatch(second_dispatch) = driver
        .complete_effect_dispatch(
            &mut journal,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut ids,
            first_attempt_id,
            first_tool_call_id,
            first_intent_digest,
            first_effect_id,
            Ok(first_completion),
            Ok(None),
        )
        .unwrap()
    else {
        panic!("the second Kimi Tool call must follow the first effect")
    };
    let second_request = second_dispatch.request();
    let second_attempt_id = second_request.attempt_id().clone();
    let second_tool_call_id = second_request.intent().tool_call_id().clone();
    let second_intent_digest = second_request.intent().digest().clone();
    let second_effect_id = second_request.effect().effect_id().clone();
    let second_completion = executor.execute(*second_dispatch).unwrap();
    let RuntimeStep::ProviderDispatch {
        attempt_id: next_attempt_id,
        request: next_request @ ProviderRequest::Continue { .. },
    } = driver
        .complete_effect_dispatch(
            &mut journal,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut ids,
            second_attempt_id,
            second_tool_call_id,
            second_intent_digest,
            second_effect_id,
            Ok(second_completion),
            Ok(None),
        )
        .unwrap()
    else {
        panic!("both settled effects must schedule the next Provider continuation")
    };
    let next_context_before_reopen = match &next_request {
        ProviderRequest::Continue { context, .. } => context.clone(),
        ProviderRequest::Start { .. } | ProviderRequest::NativeContinuation { .. } => {
            unreachable!("a settled tool cycle must continue")
        }
    };
    assert_eq!(provider.transcript.len(), 1);
    assert_eq!(planner.calls.len(), 2);
    assert_eq!(authorizer.observed().len(), 2);
    assert_eq!(approval.observed().len(), 2);
    assert_eq!(executor.call_count(), 2);
    let context_call_ids = next_context_before_reopen
        .fragments()
        .iter()
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::ToolCall { tool_call_id, .. } => {
                Some(tool_call_id.as_str().to_owned())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(context_call_ids, ["kimi-call-a", "kimi-call-b"]);
    let context_outcome_ids = next_context_before_reopen
        .fragments()
        .iter()
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::ToolOutcome { tool_call_id, .. } => {
                Some(tool_call_id.as_str().to_owned())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(context_outcome_ids, ["kimi-call-a", "kimi-call-b"]);
    assert!(
        next_context_before_reopen
            .fragments()
            .iter()
            .any(|fragment| {
                matches!(
                    fragment.content(),
                    ContextFragmentContent::AssistantMessage {
                        text,
                        continuation: Some(continuation),
                        ..
                    } if text.is_empty() && continuation.as_str() == PRIVATE_REASONING
                )
            })
    );

    let live_projection = journal.projection().clone();
    let live_records = journal.records().to_vec();
    let live_ledger = journal.ledger().to_vec();
    drop(driver);
    drop(provider);
    drop(journal);
    let mut journal = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
    assert_eq!(journal.projection(), &live_projection);
    assert_eq!(journal.records(), live_records);
    assert_eq!(journal.ledger(), live_ledger);
    let resumed_context = ContextCompiler::default()
        .compile(journal.projection().context_epoch(), journal.ledger())
        .unwrap();
    assert_eq!(resumed_context, next_context_before_reopen);
    assert_eq!(executor.call_count(), 2);
    let resumed_request = ProviderRequest::Continue {
        attempt_id: next_attempt_id.clone(),
        context: resumed_context,
    };
    let mut resumed_provider = ScriptedNativeProvider::new(
        Box::new(
            ChatCompletionsAdapter::new(
                target("kimi", "chat_completions"),
                ChatCompletionsDialect::Kimi,
            )
            .unwrap(),
        ),
        vec![NativeExchange {
            chunks: vec![final_response.into_bytes()],
            transport_end: NativeTransportEnd::CleanEof,
        }],
    );
    let mut resumed_driver = RuntimeDriver::default();
    resumed_provider
        .adapter
        .encode_request(&resumed_request, None)
        .unwrap();
    let final_events = resumed_provider.send(resumed_request).unwrap();
    assert_eq!(
        resumed_driver
            .complete_provider_dispatch(
                &mut journal,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut ids,
                next_attempt_id,
                Ok(final_events),
            )
            .unwrap(),
        RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Committed))
    );
    assert_eq!(resumed_provider.transcript.len(), 1);
    assert_eq!(planner.calls.len(), 2);
    assert_eq!(executor.call_count(), 2);

    RuntimeDriver::default()
        .compact_context(&mut journal, &mut ids, 1, SUMMARY)
        .unwrap();
    let summary_projection = journal.projection().clone();
    let summary_records = journal.records().to_vec();
    let summary_ledger = journal.ledger().to_vec();
    drop(journal);
    let mut journal = SqliteRuntimeJournal::open(&database, session_id.clone()).unwrap();
    assert_eq!(journal.projection(), &summary_projection);
    assert_eq!(journal.records(), summary_records);
    assert_eq!(journal.ledger(), summary_ledger);
    let retained_context = ContextCompiler::default()
        .compile(journal.projection().context_epoch(), journal.ledger())
        .unwrap();
    assert!(retained_context.fragments().iter().any(|fragment| {
        matches!(fragment.content(), ContextFragmentContent::Text(text) if text == SUMMARY)
    }));
    assert!(retained_context.fragments().iter().any(|fragment| {
        matches!(
            fragment.content(),
            ContextFragmentContent::AssistantMessage {
                continuation: Some(continuation),
                ..
            } if continuation.as_str() == PRIVATE_REASONING
        )
    }));
    let retained_call_ids = retained_context
        .fragments()
        .iter()
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::ToolCall { tool_call_id, .. } => {
                Some(tool_call_id.as_str().to_owned())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(retained_call_ids, ["kimi-call-a", "kimi-call-b"]);
    let retained_outcome_ids = retained_context
        .fragments()
        .iter()
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::ToolOutcome { tool_call_id, .. } => {
                Some(tool_call_id.as_str().to_owned())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(retained_outcome_ids, ["kimi-call-a", "kimi-call-b"]);
    assert_eq!(executor.call_count(), 2);

    let follow_up = chat_sse(vec![json!({
        "id":"kimi-follow-up",
        "model":"kimi-fixture-model-v1",
        "choices":[{"index":0,"delta":{
            "role":"assistant",
            "content":"Summary retained and the next turn is ready."
        },"finish_reason":"stop"}],
        "usage":{"prompt_tokens":40,"completion_tokens":10,"total_tokens":50}
    })]);
    let mut follow_provider = ScriptedNativeProvider::new(
        Box::new(
            ChatCompletionsAdapter::new(
                target("kimi", "chat_completions"),
                ChatCompletionsDialect::Kimi,
            )
            .unwrap(),
        ),
        vec![NativeExchange {
            chunks: vec![follow_up.into_bytes()],
            transport_end: NativeTransportEnd::CleanEof,
        }],
    );
    assert_eq!(
        RuntimeDriver::default()
            .run_turn(
                &mut journal,
                &mut follow_provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut ids,
                TurnId::new("kimi-follow-up-turn").unwrap(),
                "continue after the retained summary",
            )
            .unwrap(),
        TurnTerminalState::Committed
    );
    assert_eq!(follow_provider.transcript.len(), 1);
    let follow_request = &follow_provider.transcript[0];
    let adapter = &mut follow_provider.adapter;
    let native = adapter.encode_request(follow_request, None).unwrap();
    let mut expected: Value = serde_json::from_slice(native.test_body()).unwrap();
    let messages = expected["messages"].as_array_mut().unwrap();
    let call = messages
        .iter_mut()
        .find(|message| message["tool_calls"].is_array())
        .unwrap();
    assert!(call["reasoning_content"] == PRIVATE_REASONING);
    call["reasoning_content"] = json!("");
    let model_b = ProviderModelIdentity::new("kimi-fixture-model-v2").unwrap();
    adapter
        .select_model(model_b.clone(), None, None, None)
        .unwrap();
    let public = adapter.encode_request(follow_request, None).unwrap();
    let body: Value = serde_json::from_slice(public.test_body()).unwrap();
    assert_eq!(body["model"], model_b.as_str());
    assert!(!body.to_string().contains(PRIVATE_REASONING));
    assert!(body["messages"] == expected["messages"]);
    adapter
        .select_model(
            target("kimi", "chat_completions").model().clone(),
            None,
            None,
            None,
        )
        .unwrap();
    let back = adapter.encode_request(follow_request, None).unwrap();
    assert!(back.test_body() == native.test_body());
    assert!(matches!(
        follow_provider.transcript[0],
        ProviderRequest::Start { .. }
    ));
    let ProviderRequest::Start {
        context: follow_context,
        ..
    } = &follow_provider.transcript[0]
    else {
        unreachable!("the follow-up must use a Start request")
    };
    assert!(follow_context.fragments().iter().any(|fragment| {
        matches!(
            fragment.content(),
            ContextFragmentContent::AssistantMessage {
                continuation: Some(continuation),
                ..
            } if continuation.as_str() == PRIVATE_REASONING
        )
    }));
    let follow_call_ids = follow_context
        .fragments()
        .iter()
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::ToolCall { tool_call_id, .. } => {
                Some(tool_call_id.as_str().to_owned())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(follow_call_ids, ["kimi-call-a", "kimi-call-b"]);
    let follow_outcome_ids = follow_context
        .fragments()
        .iter()
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::ToolOutcome { tool_call_id, .. } => {
                Some(tool_call_id.as_str().to_owned())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(follow_outcome_ids, ["kimi-call-a", "kimi-call-b"]);
    assert_eq!(executor.call_count(), 2);

    let view = ProductView::from_journal(&journal);
    let exported = serde_json::to_string(&codepursuit::export_session(&journal)).unwrap();
    let view_json = serde_json::to_string(&view).unwrap();
    let view_debug = format!("{view:?}");
    let public_events = journal
        .records()
        .iter()
        .flat_map(|transaction| transaction.events())
        .filter_map(|record| record.durable_event_envelope())
        .collect::<Vec<_>>();
    let public_events_json = serde_json::to_string(&public_events).unwrap();
    let public_events_debug = format!("{public_events:?}");
    for public in [
        exported,
        view_json,
        view_debug,
        public_events_json,
        public_events_debug,
    ] {
        assert!(!public.contains(PRIVATE_REASONING));
    }
    assert!(
        serde_json::to_string(&view)
            .unwrap()
            .contains(VISIBLE_ANSWER)
    );
    assert!(serde_json::to_string(&view).unwrap().contains(SUMMARY));
    assert_eq!(executor.call_count(), 2);
}

#[test]
fn deepseek_private_continuation_round_trips_across_a_settled_tool_cycle() {
    const PRIVATE_REASONING: &str = "PRIVATE-DEEPSEEK-REASONING-CANARY";
    const VISIBLE_ANSWER: &str = "The README was inspected successfully.";
    const TOOL_OUTPUT: &str = "PUBLIC-TOOL-OUTPUT-FACT";

    let directory = TestDirectory::new("deepseek-private-continuation");
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new("deepseek-private-continuation-session").unwrap();
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();

    // This first response has only private reasoning and a Tool call.  The
    // accepted assistant item therefore has an empty public body but a native
    // continuation carrier, which must not become a blank ProductView item.
    let tool_response = chat_sse(vec![
        json!({
            "id":"deepseek-private-tool",
            "model":"deepseek-fixture-model-v1",
            "choices":[{"index":0,"delta":{
                "role":"assistant",
                "reasoning_content":PRIVATE_REASONING
            },"finish_reason":null}]
        }),
        json!({
            "id":"deepseek-private-tool",
            "model":"deepseek-fixture-model-v1",
            "choices":[{"index":0,"delta":{
                "tool_calls":[{"index":0,"id":"deepseek-call-1","type":"function",
                    "function":{"name":"read_file","arguments":"{\"path\":\"README.md\"}"}}]
            },"finish_reason":null}]
        }),
        json!({
            "id":"deepseek-private-tool",
            "model":"deepseek-fixture-model-v1",
            "choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],
            "usage":{"prompt_tokens":10,"completion_tokens":4,"total_tokens":14}
        }),
    ]);
    let final_response = chat_sse(vec![json!({
        "id":"deepseek-private-final",
        "model":"deepseek-fixture-model-v1",
        "choices":[{"index":0,"delta":{
            "role":"assistant",
            "content":VISIBLE_ANSWER
        },"finish_reason":"stop"}],
        "usage":{"prompt_tokens":20,"completion_tokens":8,"total_tokens":28}
    })]);

    let mut provider = ScriptedNativeProvider::new(
        Box::new(
            ChatCompletionsAdapter::new(
                target("deepseek", "chat_completions"),
                ChatCompletionsDialect::DeepSeek,
            )
            .unwrap(),
        ),
        vec![NativeExchange {
            chunks: vec![tool_response.into_bytes()],
            transport_end: NativeTransportEnd::CleanEof,
        }],
    );
    let mut planner = FakeToolPlanner::single(
        "read_file",
        "{\"path\":\"README.md\"}",
        vec!["workspace:README.md".to_owned()],
        Vec::new(),
        EffectId::new("deepseek-private-effect").unwrap(),
        EffectRecovery::ManualRecovery,
    );
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut executor = FakeEffectExecutor::single(EffectOutcome::Applied, TOOL_OUTPUT);
    let mut ids = DeterministicIds::new("deepseek-private-runtime").unwrap();
    let mut driver = RuntimeDriver::default();

    let RuntimeStep::ProviderDispatch {
        attempt_id,
        request,
    } = driver
        .start_turn_step(
            &mut journal,
            &mut ids,
            TurnId::new("deepseek-private-turn").unwrap(),
            "inspect README and report the result",
        )
        .unwrap()
    else {
        panic!("a new Turn dispatches the first Provider request")
    };
    let first_events = provider.send(request).unwrap();
    let RuntimeStep::EffectDispatch(dispatch) = driver
        .complete_provider_dispatch(
            &mut journal,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut ids,
            attempt_id,
            Ok(first_events),
        )
        .unwrap()
    else {
        panic!("the accepted DeepSeek Tool call must reach its effect")
    };
    let effect_request = dispatch.request();
    let effect_attempt_id = effect_request.attempt_id().clone();
    let effect_tool_call_id = effect_request.intent().tool_call_id().clone();
    let effect_intent_digest = effect_request.intent().digest().clone();
    let effect_id = effect_request.effect().effect_id().clone();
    let effect_completion = executor.execute(*dispatch).unwrap();
    let next_step = driver
        .complete_effect_dispatch(
            &mut journal,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut ids,
            effect_attempt_id,
            effect_tool_call_id,
            effect_intent_digest,
            effect_id,
            Ok(effect_completion),
            Ok(None),
        )
        .unwrap();
    let RuntimeStep::ProviderDispatch {
        attempt_id: next_attempt_id,
        request: next_request @ ProviderRequest::Continue { .. },
    } = next_step
    else {
        panic!("a settled Tool cycle must schedule the next Provider continuation")
    };
    let next_context_before_reopen = match &next_request {
        ProviderRequest::Continue { context, .. } => context.clone(),
        ProviderRequest::Start { .. } | ProviderRequest::NativeContinuation { .. } => {
            unreachable!("the settled Tool cycle must continue")
        }
    };

    assert_eq!(provider.transcript.len(), 1);
    assert_eq!(planner.call_count(), 1);
    assert_eq!(authorizer.observed().len(), 1);
    assert_eq!(approval.observed().len(), 1);
    assert_eq!(executor.call_count(), 1);
    assert_eq!(
        journal
            .projection()
            .current_turn()
            .unwrap()
            .attempts()
            .len(),
        2
    );
    let first_continuation = journal
        .ledger()
        .iter()
        .find_map(|entry| match entry {
            SemanticLedgerEntry::FinalAssistantItemCommitted {
                text,
                continuation: Some(continuation),
                ..
            } => Some((text.as_str(), continuation.as_str())),
            _ => None,
        })
        .expect("the reasoning-only assistant item must be durably committed");
    assert_eq!(first_continuation, ("", PRIVATE_REASONING));
    assert!(journal.ledger().iter().any(|entry| matches!(
        entry,
        SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
            outcome: codepursuit_protocol::CanonicalToolOutcome::Effect(effect),
            ..
        } if effect.outcome == EffectOutcome::Applied
            && matches!(
                effect.result.as_ref().map(|result| result.content()),
                Some(ToolResultContent::Text(text)) if text == TOOL_OUTPUT
            )
    )));

    // Reopening at this exact boundary must preserve the next model context.
    // A new Provider fixture contains no Tool response, so a replay would be
    // observable as an exhausted/mismatched exchange.
    let live_projection = journal.projection().clone();
    let live_records = journal.records().to_vec();
    let live_ledger = journal.ledger().to_vec();
    drop(driver);
    drop(provider);
    drop(journal);

    let mut journal = SqliteRuntimeJournal::open(&database, session_id).unwrap();
    assert_eq!(journal.projection(), &live_projection);
    assert_eq!(journal.records(), live_records);
    assert_eq!(journal.ledger(), live_ledger);
    assert_eq!(planner.call_count(), 1);
    assert_eq!(authorizer.observed().len(), 1);
    assert_eq!(approval.observed().len(), 1);
    assert_eq!(executor.call_count(), 1);

    let resumed_context = ContextCompiler::default()
        .compile(journal.projection().context_epoch(), journal.ledger())
        .unwrap();
    assert_eq!(resumed_context, next_context_before_reopen);
    let resumed_carrier = resumed_context
        .fragments()
        .iter()
        .find_map(|fragment| match fragment.content() {
            ContextFragmentContent::AssistantMessage {
                text,
                continuation: Some(continuation),
                ..
            } => Some((text.as_str(), continuation.as_str())),
            _ => None,
        })
        .expect("reopened context must retain the native continuation carrier");
    assert_eq!(resumed_carrier, ("", PRIVATE_REASONING));
    assert!(resumed_context.fragments().iter().any(|fragment| matches!(
        fragment.content(),
        ContextFragmentContent::ToolOutcome {
            outcome: codepursuit_protocol::CanonicalToolOutcome::Effect(effect),
            ..
        } if effect.outcome == EffectOutcome::Applied
            && matches!(
                effect.result.as_ref().map(|result| result.content()),
                Some(ToolResultContent::Text(text)) if text == TOOL_OUTPUT
            )
    )));

    let resumed_request = ProviderRequest::Continue {
        attempt_id: next_attempt_id.clone(),
        context: resumed_context.clone(),
    };
    let ProviderRequest::Continue { context, .. } = &resumed_request else {
        unreachable!("the constructed request must be a Continue request")
    };
    let request_carrier = context
        .fragments()
        .iter()
        .find_map(|fragment| match fragment.content() {
            ContextFragmentContent::AssistantMessage {
                text,
                continuation: Some(continuation),
                ..
            } => Some((text.as_str(), continuation.as_str())),
            _ => None,
        })
        .expect("the actual resumed Provider request must carry private reasoning");
    assert_eq!(request_carrier, ("", PRIVATE_REASONING));

    let mut resumed_provider = ScriptedNativeProvider::new(
        Box::new(
            ChatCompletionsAdapter::new(
                target("deepseek", "chat_completions"),
                ChatCompletionsDialect::DeepSeek,
            )
            .unwrap(),
        ),
        vec![NativeExchange {
            chunks: vec![final_response.into_bytes()],
            transport_end: NativeTransportEnd::CleanEof,
        }],
    );
    // The Tool outcome and the next attempt were already durably committed by
    // complete_effect_dispatch.  Continue the prepared Provider step through
    // the reopened journal; there is no Tool step left to redispatch.
    let mut resumed_driver = RuntimeDriver::default();
    let final_events = resumed_provider.send(resumed_request).unwrap();
    assert_eq!(
        resumed_driver
            .complete_provider_dispatch(
                &mut journal,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut ids,
                next_attempt_id,
                Ok(final_events),
            )
            .unwrap(),
        RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Committed))
    );
    assert_eq!(resumed_provider.transcript.len(), 1);
    assert!(matches!(
        resumed_provider.transcript[0],
        ProviderRequest::Continue { .. }
    ));
    assert_eq!(planner.call_count(), 1);
    assert_eq!(authorizer.observed().len(), 1);
    assert_eq!(approval.observed().len(), 1);
    assert_eq!(executor.call_count(), 1);

    let view = ProductView::from_journal(&journal);
    let exported = serde_json::to_string(&codepursuit::export_session(&journal)).unwrap();
    assert!(!exported.contains(PRIVATE_REASONING));
    assert!(exported.contains(VISIBLE_ANSWER));
    let view_json = serde_json::to_string(&view).unwrap();
    let view_debug = format!("{view:?}");
    assert!(!view_json.contains(PRIVATE_REASONING));
    assert!(!view_debug.contains(PRIVATE_REASONING));
    assert!(view_json.contains(VISIBLE_ANSWER));
    assert!(view_json.contains(TOOL_OUTPUT));
    let assistant_items = view
        .items
        .iter()
        .filter_map(|item| match &item.content {
            ProductViewContent::Assistant { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(assistant_items, vec![VISIBLE_ANSWER]);
    assert!(!view.items.iter().any(|item| {
        matches!(
            &item.content,
            ProductViewContent::Assistant { text, .. } if text.is_empty()
        )
    }));

    let public_events = journal
        .records()
        .iter()
        .flat_map(|transaction| transaction.events())
        .filter_map(|record| record.durable_event_envelope())
        .collect::<Vec<_>>();
    let public_events_json = serde_json::to_string(&public_events).unwrap();
    let public_events_debug = format!("{public_events:?}");
    assert!(!public_events_json.contains(PRIVATE_REASONING));
    assert!(!public_events_debug.contains(PRIVATE_REASONING));

    assert_eq!(
        journal
            .records()
            .iter()
            .flat_map(|transaction| transaction.events())
            .filter(|record| matches!(record.event(), ReducerEvent::ToolProposalRecorded { .. }))
            .count(),
        1
    );
    assert_eq!(
        journal
            .ledger()
            .iter()
            .filter(|entry| {
                matches!(
                    entry,
                    SemanticLedgerEntry::CanonicalToolOutcomeCommitted { .. }
                )
            })
            .count(),
        1
    );
}

#[test]
fn incomplete_native_completion_proofs_never_become_durable_tool_proposals() {
    let openai = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"resp-incomplete","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"call-item","type":"function_call","call_id":"call-1","name":"read_file","arguments":"","status":"in_progress"}}),
        json!({"type":"response.function_call_arguments.delta","item_id":"call-item","output_index":0,"delta":"{\"path\":\"README.md\"}"}),
        json!({"type":"response.function_call_arguments.done","item_id":"call-item","output_index":0,"name":"read_file","arguments":"{\"path\":\"README.md\"}"}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"call-item","type":"function_call","call_id":"call-1","name":"read_file","arguments":"{\"path\":\"README.md\"}","status":"completed"}}),
        json!({"type":"response.future_semantic"}),
    ]);
    assert_abnormal_proof_is_inert(
        "openai-incomplete",
        Box::new(OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap()),
        &openai,
        NativeTransportEnd::CleanEof,
    );

    let anthropic = anthropic_sse(vec![
        json!({"type":"message_start","message":{"id":"msg-incomplete","type":"message","role":"assistant","content":[],"model":"anthropic-fixture-model-v1","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call-1","name":"read_file","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"README.md\"}"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
        json!({"type":"future_semantic"}),
    ]);
    assert_abnormal_proof_is_inert(
        "anthropic-incomplete",
        Box::new(AnthropicMessagesAdapter::new(target("anthropic", "messages")).unwrap()),
        &anthropic,
        NativeTransportEnd::CleanEof,
    );

    let gemini = gemini_sse(json!({
        "responseId":"gemini-runtime-incomplete",
        "candidates":[{"index":0,"content":{"parts":[
            {"functionCall":{"id":"call-1","name":"read_file","args":{"path":"README.md"}}},
            {"futurePart":{}}
        ]},"finishReason":"STOP"}]
    }));
    assert_abnormal_proof_is_inert(
        "gemini-incomplete",
        Box::new(GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap()),
        &gemini,
        NativeTransportEnd::IoError,
    );

    let kimi_malformed = chat_sse(vec![json!({
        "id":"kimi-malformed-reasoning",
        "model":"kimi-fixture-model-v1",
        "choices":[{"index":0,"delta":{
            "role":"assistant",
            "reasoning_content":7,
            "tool_calls":[{"index":0,"id":"kimi-malformed-call","type":"function",
                "function":{"name":"read_file","arguments":r#"{"path":"README.md"}"#}}]
        },"finish_reason":"tool_calls"}]
    })]);
    assert_abnormal_proof_is_inert(
        "kimi-malformed-reasoning",
        Box::new(
            ChatCompletionsAdapter::new(
                target("kimi", "chat_completions"),
                ChatCompletionsDialect::Kimi,
            )
            .unwrap(),
        ),
        &kimi_malformed,
        NativeTransportEnd::CleanEof,
    );

    let zai_missing_terminal = format!(
        "data: {}\n\n",
        json!({
            "id":"zai-missing-terminal",
            "model":"zai-fixture-model-v1",
            "choices":[{"index":0,"delta":{
                "role":"assistant",
                "reasoning_content":"private-zai-reasoning",
                "tool_calls":[{"index":0,"id":"zai-missing-call","type":"function",
                    "function":{"name":"read_file","arguments":r#"{"path":"README.md"}"#}}]
            },"finish_reason":null}]
        })
    );
    assert_abnormal_proof_is_inert(
        "zai-missing-terminal",
        Box::new(
            ChatCompletionsAdapter::new(
                target("zai", "chat_completions"),
                ChatCompletionsDialect::ZaiGlm,
            )
            .unwrap(),
        ),
        &zai_missing_terminal,
        NativeTransportEnd::CleanEof,
    );
}

#[test]
fn parallel_proposals_plan_and_recover_after_second_planner_failure() {
    let directory = TestDirectory::new("parallel-atomic");
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new("parallel-atomic-session").unwrap();
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    let tool = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"resp-tools","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"item-a","type":"function_call","call_id":"call-a","name":"read_file","arguments":"","status":"in_progress"}}),
        json!({"type":"response.function_call_arguments.done","item_id":"item-a","output_index":0,"name":"read_file","arguments":"{\"path\":\"README.md\"}"}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"item-a","type":"function_call","call_id":"call-a","name":"read_file","arguments":"{\"path\":\"README.md\"}","status":"completed"}}),
        json!({"type":"response.output_item.added","output_index":1,"item":{"id":"item-b","type":"function_call","call_id":"call-b","name":"read_file","arguments":"","status":"in_progress"}}),
        json!({"type":"response.function_call_arguments.done","item_id":"item-b","output_index":1,"name":"read_file","arguments":"{\"path\":\"README.md\"}"}),
        json!({"type":"response.output_item.done","output_index":1,"item":{"id":"item-b","type":"function_call","call_id":"call-b","name":"read_file","arguments":"{\"path\":\"README.md\"}","status":"completed"}}),
        json!({"type":"response.completed","response":{"id":"resp-tools","object":"response","status":"completed","output":[
            {"id":"item-a","type":"function_call","call_id":"call-a","name":"read_file","arguments":"{\"path\":\"README.md\"}","status":"completed"},
            {"id":"item-b","type":"function_call","call_id":"call-b","name":"read_file","arguments":"{\"path\":\"README.md\"}","status":"completed"}
        ]}}),
    ]);
    let assistant = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"resp-final","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"assistant","type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.content_part.added","item_id":"assistant","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        json!({"type":"response.output_text.delta","item_id":"assistant","output_index":0,"content_index":0,"delta":"done"}),
        json!({"type":"response.output_text.done","item_id":"assistant","output_index":0,"content_index":0,"text":"done"}),
        json!({"type":"response.content_part.done","item_id":"assistant","output_index":0,"content_index":0,"part":{"type":"output_text","text":"done","annotations":[]}}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"assistant","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"done"}]}}),
        json!({"type":"response.completed","response":{"id":"resp-final","object":"response","status":"completed","output":[{"id":"assistant","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"done"}]}]}}),
    ]);
    let mut provider = ScriptedNativeProvider::new(
        Box::new(OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap()),
        vec![
            NativeExchange {
                chunks: vec![tool.into_bytes()],
                transport_end: NativeTransportEnd::CleanEof,
            },
            NativeExchange {
                chunks: vec![assistant.into_bytes()],
                transport_end: NativeTransportEnd::CleanEof,
            },
        ],
    );
    let mut failing_planner = FailSecondPlanner::default();
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Denied);
    let mut approval = ScriptedApproval::new(ApprovalDecision::Deny);
    let mut executor = FakeEffectExecutor::scripted(Vec::new());
    let mut ids = DeterministicIds::new("parallel-atomic-first").unwrap();
    assert!(
        RuntimeDriver::default()
            .run_turn(
                &mut journal,
                &mut provider,
                &mut failing_planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut ids,
                TurnId::new("parallel-atomic-turn").unwrap(),
                "read twice",
            )
            .is_err()
    );
    assert_eq!(failing_planner.calls.len(), 2);
    assert_eq!(authorizer.observed().len(), 1);
    let attempt = journal.projection().current_attempt().unwrap();
    assert!(attempt.transport_ended());
    assert_eq!(
        attempt.outcome(),
        Some(codepursuit_core::ModelAttemptOutcome::Completed)
    );
    assert_eq!(attempt.tool_calls().len(), 2);
    assert!(attempt.tool_calls()[0].intent().is_some());
    assert!(attempt.tool_calls()[0].committed_outcome().is_some());
    assert!(attempt.tool_calls()[1].intent().is_none());
    assert!(attempt.tool_calls()[1].committed_outcome().is_none());
    assert!(journal.records().iter().any(|transaction| {
        matches!(
            transaction
                .events()
                .iter()
                .map(|record| record.event())
                .collect::<Vec<_>>()
                .as_slice(),
            [
                ReducerEvent::AssistantItemCommitted { .. },
                ReducerEvent::ToolProposalRecorded { .. },
                ReducerEvent::ToolProposalRecorded { .. },
                ReducerEvent::ProviderTerminalDetailRecorded { .. },
                ReducerEvent::ProviderTransportEnded { .. },
                ReducerEvent::ModelAttemptTerminalRecorded { .. }
            ]
        )
    }));

    drop(journal);
    let mut journal = SqliteRuntimeJournal::open(&database, session_id).unwrap();
    let mut planner = FakeToolPlanner::single(
        "read_file",
        "{\"path\":\"README.md\"}",
        Vec::new(),
        Vec::new(),
        EffectId::new("shared-denied-effect").unwrap(),
        EffectRecovery::ManualRecovery,
    );
    let mut recovery_ids = DeterministicIds::new("parallel-atomic-recovery").unwrap();
    assert_eq!(
        RuntimeDriver::default()
            .recover_turn(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut recovery_ids,
            )
            .unwrap(),
        TurnTerminalState::Committed
    );
    assert_eq!(planner.call_count(), 1);
    assert_eq!(authorizer.observed().len(), 2);
    assert!(journal.records().iter().any(|transaction| {
        transaction.events().len() == 1
            && transaction
                .events()
                .iter()
                .all(|record| matches!(record.event(), ReducerEvent::ToolIntentRecorded { .. }))
    }));
}

#[test]
fn interrupting_parallel_gemini_calls_settles_the_unplanned_proposal() {
    let directory = TestDirectory::new("gemini-interrupting-parallel");
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new("gemini-interrupting-parallel-session").unwrap();
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    let response = gemini_sse(json!({
        "responseId":"gemini-interrupting-parallel-response",
        "candidates":[{"index":0,"content":{"role":"model","parts":[
            {"functionCall":{"id":"call-a","name":"read_file","args":{"path":"A"}}},
            {"functionCall":{"id":"call-b","name":"read_file","args":{"path":"B"}}}
        ]},"finishReason":"STOP"}]
    }));
    let mut provider = ScriptedNativeProvider::new(
        Box::new(GeminiGenerateContentAdapter::new(target("gemini", "generate_content")).unwrap()),
        vec![NativeExchange {
            chunks: vec![response.into_bytes()],
            transport_end: NativeTransportEnd::CleanEof,
        }],
    );
    let mut planner = FailSecondPlanner::default();
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Allowed);
    let mut approval = ScriptedApproval::new(ApprovalDecision::AllowOnce);
    let mut executor = FakeEffectExecutor::scripted(Vec::new());
    let mut ids = DeterministicIds::new("gemini-interrupting-parallel-runtime").unwrap();
    let mut driver = RuntimeDriver::default();

    let RuntimeStep::ProviderDispatch {
        attempt_id,
        request,
    } = driver
        .start_turn_step(
            &mut journal,
            &mut ids,
            TurnId::new("gemini-interrupting-parallel-turn").unwrap(),
            "read both files",
        )
        .unwrap()
    else {
        panic!("the first step must dispatch the Gemini request")
    };
    let events = provider.send(request).unwrap();
    let RuntimeStep::EffectDispatch(_) = driver
        .complete_provider_dispatch(
            &mut journal,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut ids,
            attempt_id,
            Ok(events),
        )
        .unwrap()
    else {
        panic!("the first accepted call must be awaiting its effect")
    };
    assert_eq!(planner.calls.len(), 1);
    assert_eq!(
        journal
            .projection()
            .current_attempt()
            .unwrap()
            .tool_calls()
            .len(),
        2
    );
    assert!(
        journal.projection().current_attempt().unwrap().tool_calls()[0]
            .intent()
            .is_some()
    );
    assert!(
        journal.projection().current_attempt().unwrap().tool_calls()[1]
            .intent()
            .is_none()
    );

    driver
        .request_turn_interrupt(&mut journal, &mut ids)
        .unwrap();
    assert_eq!(
        driver
            .interrupt_turn(&mut journal, &mut provider, &mut executor, &mut ids)
            .unwrap(),
        TurnTerminalState::RecoveryRequired
    );
    assert_eq!(executor.call_count(), 0);
    assert_eq!(executor.cancellation_count(), 1);
    let calls = journal.projection().current_attempt().unwrap().tool_calls();
    assert!(matches!(
        calls[0].committed_outcome(),
        Some(CanonicalToolOutcome::Effect(effect))
            if effect.outcome == EffectOutcome::OutcomeUnknown
    ));
    assert!(matches!(
        calls[1].committed_outcome(),
        Some(CanonicalToolOutcome::NotExecuted(outcome))
            if matches!(
                outcome.reason,
                ToolNotExecutedReason::ProposalRejected { ref message }
                    if message == "interrupted before tool intent was recorded"
            )
    ));

    let settled_entries = journal
        .ledger()
        .iter()
        .filter(|entry| {
            matches!(
                entry,
                SemanticLedgerEntry::ToolProposalRejected { .. }
                    | SemanticLedgerEntry::CanonicalToolOutcomeCommitted { .. }
            )
        })
        .collect::<Vec<_>>();
    assert!(matches!(
        settled_entries.as_slice(),
        [
            SemanticLedgerEntry::ToolProposalRejected {
                tool_call_id,
                message,
                ..
            },
            SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                tool_call_id: outcome_call_id,
                outcome: CanonicalToolOutcome::Effect(effect),
                ..
            }
        ] if tool_call_id.as_str() == "call-b"
            && message == "interrupted before tool intent was recorded"
            && outcome_call_id.as_str() == "call-a"
            && effect.outcome == EffectOutcome::OutcomeUnknown
    ));

    let live_projection = journal.projection().clone();
    let live_records = journal.records().to_vec();
    let live_ledger = journal.ledger().to_vec();
    drop(journal);
    let reopened = SqliteRuntimeJournal::open(&database, session_id).unwrap();
    assert_eq!(reopened.projection(), &live_projection);
    assert_eq!(reopened.records(), live_records);
    assert_eq!(reopened.ledger(), live_ledger);
    let replayed = reopened.replay().unwrap();
    assert_eq!(replayed.projection, live_projection);
    assert_eq!(replayed.ledger, live_ledger);

    let resumed_context = ContextCompiler::default()
        .compile(reopened.projection().context_epoch(), reopened.ledger())
        .unwrap();
    let context_call_ids = resumed_context
        .fragments()
        .iter()
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::ToolCall { tool_call_id, .. } => {
                Some(tool_call_id.as_str().to_owned())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(context_call_ids, vec!["call-a", "call-b"]);
    let context_outcome_ids = resumed_context
        .fragments()
        .iter()
        .filter_map(|fragment| match fragment.content() {
            ContextFragmentContent::ToolOutcome { tool_call_id, .. } => {
                Some(tool_call_id.as_str().to_owned())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(context_outcome_ids, vec!["call-b", "call-a"]);
    let continuation = resumed_context
        .fragments()
        .iter()
        .find_map(|fragment| match fragment.content() {
            ContextFragmentContent::AssistantMessage {
                continuation: Some(continuation),
                ..
            } => Some(continuation.as_str()),
            _ => None,
        })
        .expect("reopened context retains the Gemini native carrier");
    let carrier: Value = serde_json::from_str(continuation).unwrap();
    assert_eq!(carrier["parts"].as_array().unwrap().len(), 2);
    assert_eq!(carrier["parts"][0]["functionCall"]["id"], "call-a");
    assert_eq!(carrier["parts"][1]["functionCall"]["id"], "call-b");

    let follow_up = ProviderRequest::Continue {
        attempt_id: ModelAttemptId::new("gemini-interrupting-follow-up").unwrap(),
        context: resumed_context,
    };
    assert!(provider.adapter.encode_request(&follow_up, None).is_ok());
}

struct GoalUsageRoundtrip<'a> {
    case: &'a str,
    database: &'a Path,
    workspace: &'a Path,
    session_id: &'a SessionId,
    workspace_id: &'a WorkspaceId,
    descriptor: &'a SessionDescriptor,
    goal_store: &'a SessionGoalStore,
    known_tokens: u64,
    unknown_requests: u64,
}

impl GoalUsageRoundtrip<'_> {
    fn assert_goal(&self) {
        let goal = self.goal_store.get(self.session_id).unwrap().unwrap();
        assert_eq!(goal.known_tokens, self.known_tokens, "{}", self.case);
        assert_eq!(
            goal.unknown_requests, self.unknown_requests,
            "{}",
            self.case
        );
        assert_eq!(
            self.goal_store.pending_count_for(self.session_id).unwrap(),
            0,
            "{}",
            self.case
        );
    }

    fn assert_reopen_and_recover(
        &self,
        runtime: SessionRuntime,
        adapter: Box<dyn NativeProviderAdapter>,
        terminal: TurnTerminalState,
    ) {
        let live_projection = runtime.projection().clone();
        let live_records = runtime.records().to_vec();
        self.assert_goal();
        drop(runtime);

        let reopened = SessionRuntime::open(
            self.database,
            self.workspace,
            self.session_id.clone(),
            self.workspace_id.clone(),
            self.descriptor,
            BuiltinToolPolicy::ReadOnly,
            SessionApproval::Deny,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        assert_eq!(reopened.projection(), &live_projection, "{}", self.case);
        assert_eq!(reopened.records(), live_records, "{}", self.case);
        self.assert_goal();
        drop(reopened);

        let mut journal =
            SqliteRuntimeJournal::open(self.database, self.session_id.clone()).unwrap();
        let mut quiet_provider = ScriptedNativeProvider::new(adapter, Vec::new()).fail_on_send(0);
        let mut planner = FakeToolPlanner::ordered("unused", "{}", vec![], vec![], vec![]);
        let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Denied);
        let mut approval = ScriptedApproval::new(ApprovalDecision::Deny);
        let mut executor = FakeEffectExecutor::scripted(Vec::new());
        let mut ids = DeterministicIds::new(format!("{}-recovery", self.case)).unwrap();
        assert_eq!(
            RuntimeDriver::default()
                .recover_turn(
                    &mut journal,
                    &mut quiet_provider,
                    &mut planner,
                    &mut authorizer,
                    &mut approval,
                    &mut executor,
                    &mut ids,
                )
                .unwrap(),
            terminal,
            "{}",
            self.case
        );
        assert!(quiet_provider.transcript.is_empty(), "{}", self.case);
        assert_eq!(planner.call_count(), 0, "{}", self.case);
        assert!(authorizer.observed().is_empty(), "{}", self.case);
        assert!(approval.observed().is_empty(), "{}", self.case);
        assert_eq!(executor.call_count(), 0, "{}", self.case);
        assert_eq!(journal.projection(), &live_projection, "{}", self.case);
        assert_eq!(journal.records(), live_records, "{}", self.case);
        self.assert_goal();
    }
}

fn assert_responses_terminal_usage_roundtrip(kind: &str, scenario: &str, with_usage: bool) {
    use codepursuit_core::ProviderFailureClass;

    const QUOTA_CODE: &str = "credit_balance_exhausted";
    const CANARY: &str = "private-billing-message-canary";
    const PARTIAL_ARGUMENT: &str = "partial-argument-canary";
    const PUBLIC: &str = "First finding…";
    let usage_case = if with_usage { "usage" } else { "no-usage" };
    let case = format!("{kind}-responses-{scenario}-{usage_case}");
    let directory = TestDirectory::new(&case);
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new(format!("{case}-session")).unwrap();
    let workspace_id = WorkspaceId::new(format!("{case}-workspace")).unwrap();
    let provider_target = target(kind, "responses");
    let descriptor = SessionDescriptor::new(provider_target.clone(), "{}").unwrap();
    let mut runtime = SessionRuntime::create(
        &database,
        directory.path(),
        session_id.clone(),
        workspace_id.clone(),
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let goal_store = SessionGoalStore::open(&database).unwrap();
    goal_store
        .set(&session_id, "exercise the Responses terminal", Some(100))
        .unwrap();

    let mut terminal_event = match scenario {
        "failed" | "quota-failed" => {
            let error = if scenario == "failed" {
                json!({"code":"rate_limit", "message":"provider rate limit"})
            } else {
                json!({"code":QUOTA_CODE, "message":CANARY})
            };
            json!({"type":"response.failed","response":{
                "id":"resp-terminal", "object":"response", "status":"failed", "output":[],
                "error":error
            }})
        }
        "quota-error" => json!({"type":"error","code":QUOTA_CODE,"message":CANARY}),
        "incomplete" | "truncated-tool" | "empty-tool" | "truncated-text" => {
            json!({"type":"response.incomplete","response":{
                "id":"resp-terminal", "object":"response", "status":"incomplete", "output":[],
                "incomplete_details":{"reason":"max_output_tokens"}
            }})
        }
        _ => panic!("unexpected Responses terminal status"),
    };
    if with_usage {
        terminal_event["response"]["usage"] =
            json!({"input_tokens":3,"output_tokens":2,"total_tokens":5});
    }
    let mut frames = vec![
        json!({"type":"response.created","response":{"id":"resp-terminal","object":"response","status":"in_progress"}}),
    ];
    if scenario == "truncated-text" {
        let reasoning = json!({"id":"thought","type":"reasoning","summary":[],"content":[{"type":"reasoning_text","text":"private-thought-canary"}]});
        let message = json!({"id":"answer","type":"message","role":"assistant","status":"incomplete","content":[{"type":"output_text","text":PUBLIC}]});
        frames.extend([
            json!({"type":"response.output_item.added","output_index":0,"item":reasoning}),
            json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"id":"answer","type":"message","role":"assistant","status":"in_progress","content":[]}}),
            json!({"type":"response.content_part.added","item_id":"answer","output_index":1,"content_index":0,"part":{"type":"output_text","text":""}}),
            json!({"type":"response.output_text.delta","item_id":"answer","output_index":1,"content_index":0,"delta":PUBLIC}),
            json!({"type":"response.output_item.done","output_index":1,"item":message}),
        ]);
        terminal_event["response"]["output"] = json!([reasoning, message]);
    } else if matches!(scenario, "truncated-tool" | "empty-tool") {
        frames.push(json!({"type":"response.output_item.added","output_index":0,"item":{"id":"item","type":"function_call","call_id":"call","name":"read_file","arguments":"","status":"in_progress"}}));
        let fragment = if scenario == "truncated-tool" {
            let fragment = format!("{{\"path\":\"{PARTIAL_ARGUMENT}");
            frames.push(json!({"type":"response.function_call_arguments.delta","item_id":"item","output_index":0,"delta":fragment}));
            fragment
        } else {
            String::new()
        };
        let item = json!({"id":"item","type":"function_call","call_id":"call","name":"read_file","arguments":fragment,"status":"incomplete"});
        frames.extend([
            json!({"type":"response.function_call_arguments.done","item_id":"item","output_index":0,"arguments":fragment}),
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
        ]);
        terminal_event["response"]["output"] = json!([item]);
    }
    frames.push(terminal_event);
    let response = openai_sse(frames);
    let mut provider = ScriptedNativeProvider::new(
        Box::new(OpenAiResponsesAdapter::new(provider_target.clone()).unwrap()),
        vec![NativeExchange {
            chunks: vec![response.into_bytes()],
            transport_end: NativeTransportEnd::CleanEof,
        }],
    );
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut runtime,
            &mut provider,
            Cursor::new(Vec::<u8>::new()),
            &mut output,
            &mut diagnostics,
            CliOptions {
                prompt: Some("observe a terminal response".to_owned()),
                attachments: Vec::new(),
                interactive: false,
                input_echoes_to_diagnostics: false,
                json: false,
                interactive_approval: false,
                local_config_display: None,
            },
        )
        .unwrap(),
        RunExit::Failed,
        "{case}: {}",
        String::from_utf8_lossy(&diagnostics)
    );
    assert_eq!(provider.transcript.len(), 1, "{case}");
    let turn = runtime.projection().current_turn().unwrap();
    assert_eq!(turn.terminal(), Some(TurnTerminalState::Failed), "{case}");
    assert_eq!(turn.attempts().len(), 1, "{case}");
    let attempt = runtime.projection().current_attempt().unwrap();
    assert!(attempt.transport_ended(), "{case}");
    assert!(attempt.dispatch_not_started().is_none(), "{case}");
    match scenario {
        "failed" | "quota-failed" | "quota-error" => {
            assert_eq!(
                attempt.outcome(),
                Some(codepursuit_core::ModelAttemptOutcome::Failed),
                "{case}"
            );
            let Some(codepursuit_core::ProviderTerminalCause::Failure(error)) = attempt
                .terminal_detail()
                .and_then(|terminal| terminal.cause())
            else {
                panic!("{case}: expected a provider failure");
            };
            if scenario == "failed" {
                assert_eq!(error.class(), ProviderFailureClass::RateLimit, "{case}");
                assert_eq!(error.code(), "rate_limit");
                assert_eq!(error.message(), "Provider rate limit was reached");
            } else {
                assert_eq!(
                    error.class(),
                    ProviderFailureClass::QuotaOrBilling,
                    "{case}"
                );
                assert_eq!(error.code(), "quota_or_billing");
                assert_eq!(
                    error.message(),
                    "Provider quota or billing blocked the request"
                );
                assert!(error.retry_advice().is_none(), "{case}");
                let records = format!("{:?}", runtime.records());
                for marker in [QUOTA_CODE, CANARY] {
                    assert!(!String::from_utf8_lossy(&output).contains(marker), "{case}");
                    assert!(
                        !String::from_utf8_lossy(&diagnostics).contains(marker),
                        "{case}"
                    );
                    assert!(!records.contains(marker), "{case}");
                }
            }
        }
        "incomplete" | "truncated-tool" | "empty-tool" | "truncated-text" => {
            assert!(!format!("{:?}", runtime.records()).contains(PARTIAL_ARGUMENT));
            assert!(attempt.assistant_items().is_empty(), "{case}");
            assert!(attempt.tool_calls().is_empty(), "{case}");
            assert_eq!(
                attempt.outcome(),
                Some(codepursuit_core::ModelAttemptOutcome::Incomplete),
                "{case}"
            );
            assert!(
                matches!(
                    attempt.terminal_detail().and_then(|terminal| terminal.cause()),
                    Some(codepursuit_core::ProviderTerminalCause::Incomplete(reason))
                        if reason.as_str() == "OpenAI response reached the output limit"
                ),
                "{case}"
            );
        }
        _ => unreachable!(),
    }
    if with_usage {
        assert_eq!(attempt.usage().len(), 1, "{case}");
        let usage = &attempt.usage()[0];
        assert_eq!(
            usage.source(),
            codepursuit_core::UsageSource::ProviderReported
        );
        assert_eq!(usage.finality(), codepursuit_core::UsageFinality::Final);
        assert_eq!(usage.input_tokens(), Some(3));
        assert_eq!(usage.output_tokens(), Some(2));
        assert_eq!(usage.total_tokens(), Some(5));
    } else {
        assert!(attempt.usage().is_empty(), "{case}");
    }
    let events = runtime
        .records()
        .iter()
        .flat_map(|transaction| transaction.events())
        .map(|record| record.event())
        .collect::<Vec<_>>();
    if scenario == "truncated-text" {
        let observation = events
            .iter()
            .find_map(|event| match event {
                ReducerEvent::ProviderOutputObserved { observation, .. } => Some(observation),
                _ => None,
            })
            .expect("output limit must preserve the public text");
        assert_eq!(observation.items().len(), 1);
        assert_eq!(
            observation.items()[0].assistant_item_id().as_str(),
            "answer"
        );
        assert_eq!(observation.items()[0].text(), PUBLIC);
    } else {
        assert!(attempt.provider_output_observation().is_none(), "{case}");
    }
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ReducerEvent::TurnFailed { .. }))
    );
    assert!(!events.iter().any(|event| matches!(
        event,
        ReducerEvent::ToolProposalRecorded { .. }
            | ReducerEvent::ToolIntentRecorded { .. }
            | ReducerEvent::ToolEffectExecutionStarted { .. }
            | ReducerEvent::ProviderDispatchNotStartedRecorded { .. }
    )));
    GoalUsageRoundtrip {
        case: &case,
        database: &database,
        workspace: directory.path(),
        session_id: &session_id,
        workspace_id: &workspace_id,
        descriptor: &descriptor,
        goal_store: &goal_store,
        known_tokens: if with_usage { 5 } else { 0 },
        unknown_requests: if with_usage { 0 } else { 1 },
    }
    .assert_reopen_and_recover(
        runtime,
        Box::new(OpenAiResponsesAdapter::new(provider_target).unwrap()),
        TurnTerminalState::Failed,
    );
}

#[test]
fn openai_responses_failed_usage_survives_runtime_reopen() {
    assert_responses_terminal_usage_roundtrip("openai", "failed", true);
}

#[test]
fn openai_responses_failed_without_usage_has_no_not_sent_fact_after_reopen() {
    assert_responses_terminal_usage_roundtrip("openai", "failed", false);
}

#[test]
fn openai_responses_quota_failed_usage_survives_reopen_without_retry() {
    assert_responses_terminal_usage_roundtrip("openai", "quota-failed", true);
}

#[test]
fn openai_responses_quota_stream_error_without_usage_survives_reopen_without_retry() {
    assert_responses_terminal_usage_roundtrip("openai", "quota-error", false);
}

#[test]
fn openai_responses_incomplete_usage_survives_runtime_reopen() {
    assert_responses_terminal_usage_roundtrip("openai", "incomplete", true);
}

#[test]
fn deepseek_responses_failed_usage_survives_runtime_reopen() {
    assert_responses_terminal_usage_roundtrip("deepseek", "failed", true);
}

#[test]
fn deepseek_responses_incomplete_usage_survives_runtime_reopen() {
    assert_responses_terminal_usage_roundtrip("deepseek", "incomplete", true);
}

#[test]
fn responses_truncated_tool_keeps_usage_without_a_proposal_after_reopen() {
    for kind in ["openai", "deepseek"] {
        assert_responses_terminal_usage_roundtrip(kind, "truncated-tool", true);
    }
}

#[test]
fn responses_output_limit_keeps_only_public_text_after_reopen() {
    for kind in ["openai", "deepseek"] {
        assert_responses_terminal_usage_roundtrip(kind, "truncated-text", true);
    }
}

#[test]
fn responses_empty_tool_arguments_keep_output_limit_and_usage_after_reopen() {
    for kind in ["openai", "deepseek"] {
        assert_responses_terminal_usage_roundtrip(kind, "empty-tool", true);
    }
}

fn gemini_final_usage(
    input: Option<u64>,
    output: Option<u64>,
    cached: Option<u64>,
    reasoning: Option<u64>,
    total: Option<u64>,
) -> codepursuit_core::ProviderUsage {
    codepursuit_core::ProviderUsage::new(
        codepursuit_core::UsageSource::ProviderReported,
        codepursuit_core::UsageFinality::Final,
        input,
        output,
        cached,
        reasoning,
        total,
    )
    .unwrap()
}

fn assert_gemini_goal_usage_roundtrip(
    case: &str,
    usage_metadata: Value,
    expected_usage: codepursuit_core::ProviderUsage,
    expected_goal: (u64, u64),
) {
    let directory = TestDirectory::new(case);
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new(format!("{case}-session")).unwrap();
    let workspace_id = WorkspaceId::new(format!("{case}-workspace")).unwrap();
    let provider_target = target("gemini", "generate_content");
    let descriptor = SessionDescriptor::new(provider_target.clone(), "{}").unwrap();
    let mut runtime = SessionRuntime::create(
        &database,
        directory.path(),
        session_id.clone(),
        workspace_id.clone(),
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let goal_store = SessionGoalStore::open(&database).unwrap();
    goal_store
        .set(&session_id, "exercise Gemini usage", Some(1000))
        .unwrap();

    let response = gemini_sse(json!({
        "responseId":"gemini-goal-usage-response",
        "candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"usage complete"}]},"finishReason":"STOP"}],
        "usageMetadata":usage_metadata
    }));
    let mut provider = ScriptedNativeProvider::new(
        Box::new(GeminiGenerateContentAdapter::new(provider_target.clone()).unwrap()),
        vec![NativeExchange {
            chunks: vec![response.into_bytes()],
            transport_end: NativeTransportEnd::CleanEof,
        }],
    );
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    assert_eq!(
        serve_cli(
            &mut runtime,
            &mut provider,
            Cursor::new(Vec::<u8>::new()),
            &mut output,
            &mut diagnostics,
            CliOptions {
                prompt: Some("observe Gemini usage".to_owned()),
                attachments: Vec::new(),
                interactive: false,
                input_echoes_to_diagnostics: false,
                json: false,
                interactive_approval: false,
                local_config_display: None,
            },
        )
        .unwrap(),
        RunExit::Success,
        "{case}: {}",
        String::from_utf8_lossy(&diagnostics)
    );
    assert!(
        String::from_utf8_lossy(&output).contains("usage complete"),
        "{case}"
    );
    assert_eq!(provider.transcript.len(), 1, "{case}");
    let turn = runtime.projection().current_turn().unwrap();
    assert_eq!(
        turn.terminal(),
        Some(TurnTerminalState::Committed),
        "{case}"
    );
    assert_eq!(turn.attempts().len(), 1, "{case}");
    let attempt = runtime.projection().current_attempt().unwrap();
    assert!(attempt.transport_ended(), "{case}");
    assert_eq!(attempt.usage(), &[expected_usage], "{case}");

    GoalUsageRoundtrip {
        case,
        database: &database,
        workspace: directory.path(),
        session_id: &session_id,
        workspace_id: &workspace_id,
        descriptor: &descriptor,
        goal_store: &goal_store,
        known_tokens: expected_goal.0,
        unknown_requests: expected_goal.1,
    }
    .assert_reopen_and_recover(
        runtime,
        Box::new(GeminiGenerateContentAdapter::new(provider_target).unwrap()),
        TurnTerminalState::Committed,
    );
}

#[test]
fn anthropic_cache_usage_survives_goal_reopen_and_normal_cli_inspection() {
    const CASE: &str = "anthropic-cache-usage";
    let directory = TestDirectory::new(CASE);
    let database = directory.path().join("runtime.db");
    let config_path = directory.path().join("config.json");
    let session_id = SessionId::new(format!("{CASE}-session")).unwrap();
    let workspace_id = WorkspaceId::new(format!("{CASE}-workspace")).unwrap();
    let provider_target = target("anthropic", "messages");
    let descriptor = SessionDescriptor::new(provider_target.clone(), "{}").unwrap();
    let mut runtime = SessionRuntime::create(
        &database,
        directory.path(),
        session_id.clone(),
        workspace_id.clone(),
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let goal_store = SessionGoalStore::open(&database).unwrap();
    goal_store
        .set(&session_id, "observe cache usage", Some(1000))
        .unwrap();
    let response = anthropic_sse(vec![
        json!({"type":"message_start","message":{"id":"cache-usage-message","type":"message","role":"assistant","content":[],"model":"anthropic-fixture-model-v1","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":17,"cache_creation_input_tokens":2,"cache_read_input_tokens":4,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"cache usage complete"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":8}}),
        json!({"type":"message_stop"}),
    ]);
    let mut provider = ScriptedNativeProvider::new(
        Box::new(AnthropicMessagesAdapter::new(provider_target.clone()).unwrap()),
        vec![NativeExchange {
            chunks: vec![response.into_bytes()],
            transport_end: NativeTransportEnd::CleanEof,
        }],
    );
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let options = |prompt, interactive| CliOptions {
        prompt,
        attachments: Vec::new(),
        interactive,
        input_echoes_to_diagnostics: false,
        json: false,
        interactive_approval: false,
        local_config_display: None,
    };
    assert_eq!(
        serve_cli(
            &mut runtime,
            &mut provider,
            Cursor::new(Vec::<u8>::new()),
            &mut output,
            &mut diagnostics,
            options(Some("report cache usage".to_owned()), false),
        )
        .unwrap(),
        RunExit::Success,
        "{}",
        String::from_utf8_lossy(&diagnostics),
    );
    assert_eq!(provider.transcript.len(), 1);
    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Committed)
    );
    let usage = runtime
        .projection()
        .current_attempt()
        .unwrap()
        .usage()
        .last()
        .unwrap();
    assert_eq!(usage.input_tokens(), Some(23));
    assert_eq!(usage.cache_creation_input_tokens(), Some(2));
    assert_eq!(usage.cached_input_tokens(), Some(4));
    assert_eq!(usage.output_tokens(), Some(8));
    assert_eq!(usage.total_tokens(), Some(31));
    let saved_view = serde_json::to_value(runtime.product_view()).unwrap();
    let saved_records = runtime.records().to_vec();
    output.clear();
    diagnostics.clear();
    assert_eq!(
        serve_cli(
            &mut runtime,
            &mut provider,
            Cursor::new(b"/status\n/exit\n"),
            &mut output,
            &mut diagnostics,
            options(None, true),
        )
        .unwrap(),
        RunExit::Success,
    );
    assert_eq!(
        provider.transcript.len(),
        1,
        "local status does not dispatch"
    );
    assert_eq!(runtime.records(), saved_records);
    let screen = format!(
        "{}{}",
        String::from_utf8_lossy(&output),
        String::from_utf8_lossy(&diagnostics)
    );
    assert!(screen.contains("Cache creation"), "{screen}");
    assert!(screen.contains("Ordinary input"), "{screen}");
    assert!(screen.contains("17 tokens"), "{screen}");
    println!("B20 CLI /status\n{screen}");
    GoalUsageRoundtrip {
        case: CASE,
        database: &database,
        workspace: directory.path(),
        session_id: &session_id,
        workspace_id: &workspace_id,
        descriptor: &descriptor,
        goal_store: &goal_store,
        known_tokens: 31,
        unknown_requests: 0,
    }
    .assert_reopen_and_recover(
        runtime,
        Box::new(AnthropicMessagesAdapter::new(provider_target).unwrap()),
        TurnTerminalState::Committed,
    );
    std::fs::write(&config_path, serde_json::to_vec(&json!({
        "schema_version":2,
        "database_path":database,
        "workspace_root":directory.path(),
        "workspace_id":workspace_id.as_str(),
        "session_id":session_id.as_str(),
        "provider":{
            "kind":"anthropic", "origin":"https://anthropic.fixture.invalid", "base_path":"/v1",
            "destination_fingerprint":"anthropic-destination-v1", "account_profile":"anthropic-fixture-profile",
            "api_revision":"2026-08-19", "model":"anthropic-fixture-model-v1",
            "transport_options_fingerprint":"anthropic-transport-v1", "api_surface":"messages",
            "credential_env":"CODEPURSUIT_B20_CREDENTIAL_MUST_NOT_BE_READ"
        },
        "builtin_policy":"read_only", "approval_policy":"deny", "instruction_policy":"disabled",
        "egress":{"expires_at_unix_ms":u64::MAX}
    })).unwrap()).unwrap();
    for (command, format) in [
        ("inspect", "--json"),
        ("inspect", ""),
        ("export", "--markdown"),
    ] {
        let mut cli = Command::new(env!("CARGO_BIN_EXE_codepursuit"));
        cli.args([command, "--config"]).arg(&config_path);
        if !format.is_empty() {
            cli.arg(format);
        }
        let result = cli
            .arg(session_id.as_str())
            .env_remove("CODEPURSUIT_B20_CREDENTIAL_MUST_NOT_BE_READ")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{command}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        let text = String::from_utf8(result.stdout).unwrap();
        if format == "--json" {
            let actual: Value = serde_json::from_str(&text).unwrap();
            for field in ["session_id", "cursor", "current_attempt", "items"] {
                assert_eq!(actual[field], saved_view[field], "inspect {field}");
            }
            assert_eq!(
                actual["current_attempt"]["usage"][0]["cache_creation_input_tokens"],
                2
            );
        } else {
            let creation = if command == "inspect" {
                "cache_creation_input_tokens=2"
            } else {
                "cache creation input 2"
            };
            assert!(text.contains(creation), "{command}: {text}");
            println!("B20 normal {command} {format}\n{text}");
        }
    }
    let reopened = SqliteRuntimeJournal::open_read_only(&database, session_id.clone()).unwrap();
    assert_eq!(reopened.records(), saved_records);
    let goal = goal_store.get(&session_id).unwrap().unwrap();
    assert_eq!((goal.known_tokens, goal.unknown_requests), (31, 0));
    println!(
        "B20_CACHE_USAGE input=23 creation=2 read=4 ordinary=17 output=8 total=31 goal=31 provider_requests=1 readonly_requests=0"
    );
}

#[test]
fn gemini_goal_usage_combines_reported_tool_use_and_thoughts() {
    assert_gemini_goal_usage_roundtrip(
        "gemini-goal-usage-complete",
        json!({
            "promptTokenCount":100,
            "toolUsePromptTokenCount":20,
            "cachedContentTokenCount":40,
            "candidatesTokenCount":7,
            "thoughtsTokenCount":30,
            "totalTokenCount":157
        }),
        gemini_final_usage(Some(120), Some(37), Some(40), Some(30), Some(157)),
        (157, 0),
    );
}

#[test]
fn gemini_goal_usage_total_only_remains_known() {
    assert_gemini_goal_usage_roundtrip(
        "gemini-goal-usage-total-only",
        json!({"totalTokenCount":157}),
        gemini_final_usage(None, None, None, None, Some(157)),
        (157, 0),
    );
}

#[test]
fn gemini_goal_usage_missing_prompt_remains_unknown_without_total() {
    assert_gemini_goal_usage_roundtrip(
        "gemini-goal-usage-no-prompt",
        json!({"toolUsePromptTokenCount":20,"candidatesTokenCount":7,"thoughtsTokenCount":30}),
        gemini_final_usage(None, Some(37), None, Some(30), None),
        (0, 1),
    );
}

#[test]
fn gemini_goal_usage_missing_candidates_remains_unknown_without_total() {
    assert_gemini_goal_usage_roundtrip(
        "gemini-goal-usage-no-candidates",
        json!({"promptTokenCount":100,"toolUsePromptTokenCount":20,"thoughtsTokenCount":30}),
        gemini_final_usage(Some(120), None, None, Some(30), None),
        (0, 1),
    );
}

#[test]
fn gemini_goal_usage_without_optional_subcounts_uses_reported_bases() {
    assert_gemini_goal_usage_roundtrip(
        "gemini-goal-usage-base-only",
        json!({"promptTokenCount":100,"candidatesTokenCount":7}),
        gemini_final_usage(Some(100), Some(7), None, None, None),
        (107, 0),
    );
}

#[test]
fn truncated_tool_call_is_not_executed_and_allows_follow_up_after_reopen() {
    let directory = TestDirectory::new("incomplete-terminal");
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new("incomplete-terminal-session").unwrap();
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    let incomplete = chat_sse(vec![
        json!({"id":"resp-incomplete","model":"deepseek-fixture-model-v1","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"partial-read","type":"function","function":{"name":"read_file","arguments":"{\"path\":"}}]},"finish_reason":null}]}),
        json!({"id":"resp-incomplete","model":"deepseek-fixture-model-v1","choices":[{"index":0,"delta":{},"finish_reason":"length"}],"usage":{"prompt_tokens":4276,"completion_tokens":8192,"total_tokens":12468}}),
    ]);
    let mut provider = ScriptedNativeProvider::new(
        Box::new(
            ChatCompletionsAdapter::new(
                target("deepseek", "chat_completions"),
                ChatCompletionsDialect::DeepSeek,
            )
            .unwrap(),
        ),
        vec![NativeExchange {
            chunks: vec![incomplete.into_bytes()],
            transport_end: NativeTransportEnd::CleanEof,
        }],
    );
    let mut planner = FakeToolPlanner::single(
        "read_file",
        "{\"path\":\"README.md\"}",
        Vec::new(),
        Vec::new(),
        EffectId::new("incomplete-unused-effect").unwrap(),
        EffectRecovery::ManualRecovery,
    );
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Denied);
    let mut approval = ScriptedApproval::new(ApprovalDecision::Deny);
    let mut executor = FakeEffectExecutor::scripted(Vec::new());
    let mut ids = DeterministicIds::new("incomplete-terminal-runtime").unwrap();

    assert_eq!(
        RuntimeDriver::default()
            .run_turn(
                &mut journal,
                &mut provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut ids,
                TurnId::new("incomplete-terminal-turn").unwrap(),
                "observe a bounded incomplete response",
            )
            .unwrap(),
        TurnTerminalState::Failed
    );
    assert_eq!(provider.transcript.len(), 1);
    assert_eq!(planner.call_count(), 0);
    assert!(authorizer.observed().is_empty());
    assert!(approval.observed().is_empty());
    assert_eq!(executor.call_count(), 0);
    let attempt = journal.projection().current_attempt().unwrap();
    assert_eq!(
        attempt.outcome(),
        Some(codepursuit_core::ModelAttemptOutcome::Incomplete)
    );
    assert_eq!(attempt.usage().last().unwrap().output_tokens(), Some(8192));
    assert!(matches!(
        attempt.terminal_detail().and_then(|terminal| terminal.cause()),
        Some(codepursuit_core::ProviderTerminalCause::Incomplete(reason))
            if reason.as_str() == "Provider output limit reached"
    ));
    let live_projection = journal.projection().clone();
    let live_records = journal.records().to_vec();
    let live_ledger = journal.ledger().to_vec();
    drop(journal);

    let mut reopened = SqliteRuntimeJournal::open(&database, session_id).unwrap();
    assert_eq!(reopened.projection(), &live_projection);
    assert_eq!(reopened.records(), live_records);
    assert_eq!(reopened.ledger(), live_ledger);
    let before_recovery = reopened.records().to_vec();
    let mut quiet_provider = ScriptedNativeProvider::new(
        Box::new(OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap()),
        Vec::new(),
    )
    .fail_on_send(0);
    let mut recovery_ids = DeterministicIds::new("incomplete-terminal-recovery").unwrap();
    assert_eq!(
        RuntimeDriver::default()
            .recover_turn(
                &mut reopened,
                &mut quiet_provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut recovery_ids,
            )
            .unwrap(),
        TurnTerminalState::Failed
    );
    assert!(quiet_provider.transcript.is_empty());
    assert_eq!(reopened.records(), before_recovery);
    let response = chat_sse(vec![
        json!({"id":"resp-follow-up","model":"deepseek-fixture-model-v1","choices":[{"index":0,"delta":{"role":"assistant","content":"follow-up complete"},"finish_reason":"stop"}]}),
    ]);
    let mut follow_up_provider = ScriptedNativeProvider::new(
        Box::new(
            ChatCompletionsAdapter::new(
                target("deepseek", "chat_completions"),
                ChatCompletionsDialect::DeepSeek,
            )
            .unwrap(),
        ),
        vec![NativeExchange {
            chunks: vec![response.into_bytes()],
            transport_end: NativeTransportEnd::CleanEof,
        }],
    );
    assert_eq!(
        RuntimeDriver::default()
            .run_turn(
                &mut reopened,
                &mut follow_up_provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut recovery_ids,
                TurnId::new("incomplete-follow-up").unwrap(),
                "continue the remaining work",
            )
            .unwrap(),
        TurnTerminalState::Committed
    );
    assert_eq!(follow_up_provider.transcript.len(), 1);
    assert_eq!(planner.call_count(), 0);
    assert_eq!(executor.call_count(), 0);
}

#[test]
fn process_loss_after_continuation_dispatch_is_never_resent_after_sqlite_reopen() {
    let directory = TestDirectory::new("ambiguous-continuation");
    let database = directory.path().join("runtime.db");
    let session_id = SessionId::new("ambiguous-continuation-session").unwrap();
    let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
    let tool = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"resp-tool","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"call-item","type":"function_call","call_id":"call-1","name":"read_file","arguments":"","status":"in_progress"}}),
        json!({"type":"response.function_call_arguments.done","item_id":"call-item","output_index":0,"name":"read_file","arguments":"{\"path\":\"README.md\"}"}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"call-item","type":"function_call","call_id":"call-1","name":"read_file","arguments":"{\"path\":\"README.md\"}","status":"completed"}}),
        json!({"type":"response.completed","response":{"id":"resp-tool","object":"response","status":"completed","output":[{"id":"call-item","type":"function_call","call_id":"call-1","name":"read_file","arguments":"{\"path\":\"README.md\"}","status":"completed"}]}}),
    ]);
    let mut provider = ScriptedNativeProvider::new(
        Box::new(OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap()),
        vec![NativeExchange {
            chunks: vec![tool.into_bytes()],
            transport_end: NativeTransportEnd::CleanEof,
        }],
    )
    .panic_on_send(1);
    let mut planner = FakeToolPlanner::single(
        "read_file",
        "{\"path\":\"README.md\"}",
        Vec::new(),
        Vec::new(),
        EffectId::new("ambiguous-continuation-effect").unwrap(),
        EffectRecovery::ManualRecovery,
    );
    let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Denied);
    let mut approval = ScriptedApproval::new(ApprovalDecision::Deny);
    let mut executor = FakeEffectExecutor::scripted(Vec::new());
    let mut ids = DeterministicIds::new("ambiguous-continuation-runtime").unwrap();

    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        RuntimeDriver::default().run_turn(
            &mut journal,
            &mut provider,
            &mut planner,
            &mut authorizer,
            &mut approval,
            &mut executor,
            &mut ids,
            TurnId::new("ambiguous-continuation-turn").unwrap(),
            "exercise an ambiguous continuation dispatch",
        )
    }));
    assert!(crashed.is_err());
    assert_eq!(provider.transcript.len(), 2);
    assert!(matches!(
        provider.transcript[1],
        ProviderRequest::Continue { .. }
    ));
    let attempts = journal.projection().current_turn().unwrap().attempts();
    assert_eq!(attempts.len(), 2);
    assert!(!attempts[1].transport_ended());
    assert_eq!(attempts[1].outcome(), None);
    assert_eq!(
        journal.projection().current_turn().unwrap().terminal(),
        None
    );
    let planner_calls = planner.call_count();
    let authorization_calls = authorizer.observed().len();
    let approval_calls = approval.observed().len();
    let executor_calls = executor.call_count();
    let live_records = journal.records().to_vec();
    drop(journal);

    let mut reopened = SqliteRuntimeJournal::open(&database, session_id).unwrap();
    let mut quiet_provider = ScriptedNativeProvider::new(
        Box::new(OpenAiResponsesAdapter::new(target("openai", "responses")).unwrap()),
        Vec::new(),
    );
    let mut recovery_ids = DeterministicIds::new("ambiguous-continuation-recovery").unwrap();
    assert_eq!(
        RuntimeDriver::default()
            .recover_turn(
                &mut reopened,
                &mut quiet_provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut recovery_ids,
            )
            .unwrap(),
        TurnTerminalState::Failed
    );
    assert!(quiet_provider.transcript.is_empty());
    assert_eq!(planner.call_count(), planner_calls);
    assert_eq!(authorizer.observed().len(), authorization_calls);
    assert_eq!(approval.observed().len(), approval_calls);
    assert_eq!(executor.call_count(), executor_calls);
    assert_eq!(reopened.records().len(), live_records.len() + 4);
    let interrupted_attempt = reopened.projection().current_attempt().unwrap();
    assert_eq!(
        interrupted_attempt.outcome(),
        Some(codepursuit_core::ModelAttemptOutcome::OutcomeUnknown)
    );
    assert!(
        matches!(interrupted_attempt.terminal_detail().unwrap().cause(),
            Some(codepursuit_core::ProviderTerminalCause::UnknownLifecycle(reason))
            if reason.as_str().contains("completion was not recorded")
        )
    );
    assert!(matches!(
        reopened.records().last().unwrap().events()[0].event(),
        ReducerEvent::TurnFailed { reason: None }
    ));
    let after_first_recovery = reopened.records().to_vec();
    let mut second_recovery_ids =
        DeterministicIds::new("ambiguous-continuation-second-recovery").unwrap();
    assert_eq!(
        RuntimeDriver::default()
            .recover_turn(
                &mut reopened,
                &mut quiet_provider,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut executor,
                &mut second_recovery_ids,
            )
            .unwrap(),
        TurnTerminalState::Failed
    );
    assert!(quiet_provider.transcript.is_empty());
    assert_eq!(reopened.records(), after_first_recovery);
}

#[test]
fn openai_service_tier_survives_reopen_and_normal_cli_inspection() {
    use codepursuit_core::ProviderServiceTier;
    let directory = TestDirectory::new("service-tier");
    let database = directory.path().join("runtime.db");
    let config_path = directory.path().join("config.json");
    let session_id = SessionId::new("service-tier-session").unwrap();
    let workspace_id = WorkspaceId::new("service-tier-workspace").unwrap();
    let provider_target = target("openai", "responses");
    let descriptor = SessionDescriptor::new(provider_target.clone(), "{}")
        .unwrap()
        .with_service_tier(Some(ProviderServiceTier::new("priority").unwrap()));
    let mut runtime = SessionRuntime::create(
        &database,
        directory.path(),
        session_id.clone(),
        workspace_id.clone(),
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let text = "service tier observed";
    let response = openai_sse(vec![
        json!({"type":"response.created","response":{"id":"tier-response","object":"response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"tier-item","type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.content_part.added","item_id":"tier-item","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        json!({"type":"response.output_text.delta","item_id":"tier-item","output_index":0,"content_index":0,"delta":text}),
        json!({"type":"response.output_text.done","item_id":"tier-item","output_index":0,"content_index":0,"text":text}),
        json!({"type":"response.content_part.done","item_id":"tier-item","output_index":0,"content_index":0,"part":{"type":"output_text","text":text,"annotations":[]}}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"tier-item","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":text}]}}),
        json!({"type":"response.completed","response":{"id":"tier-response","object":"response","status":"completed","service_tier":"default","output":[{"id":"tier-item","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":text}]}]}}),
    ]);
    let mut provider = ScriptedNativeProvider::new(
        Box::new(OpenAiResponsesAdapter::new(provider_target).unwrap()),
        vec![NativeExchange {
            chunks: vec![response.into_bytes()],
            transport_end: NativeTransportEnd::CleanEof,
        }],
    );
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let options = |prompt, interactive| CliOptions {
        prompt,
        attachments: Vec::new(),
        interactive,
        input_echoes_to_diagnostics: false,
        json: false,
        interactive_approval: false,
        local_config_display: None,
    };
    assert_eq!(
        serve_cli(
            &mut runtime,
            &mut provider,
            Cursor::new(Vec::<u8>::new()),
            &mut output,
            &mut diagnostics,
            options(Some("observe service tier".to_owned()), false)
        )
        .unwrap(),
        RunExit::Success
    );
    assert_eq!(provider.transcript.len(), 1);
    let view = runtime.product_view();
    assert_eq!(view.requested_service_tier.as_deref(), Some("priority"));
    assert_eq!(
        view.current_attempt
            .as_ref()
            .unwrap()
            .actual_service_tier
            .as_deref(),
        Some("default")
    );
    assert!(
        view.current_attempt.as_ref().unwrap().usage.is_empty(),
        "service tier is not usage"
    );
    let records = runtime.records().to_vec();
    serve_cli(
        &mut runtime,
        &mut provider,
        Cursor::new(b"/status\n/exit\n"),
        &mut output,
        &mut diagnostics,
        options(None, true),
    )
    .unwrap();
    assert_eq!(provider.transcript.len(), 1);
    let screen = String::from_utf8(diagnostics).unwrap();
    assert!(
        screen.contains("requested_service_tier=priority"),
        "{screen}"
    );
    assert!(screen.contains("actual_service_tier=default"), "{screen}");
    assert!(
        screen.contains("https://openai.com/api/pricing/"),
        "{screen}"
    );
    println!("B01 service tier CLI /status\n{screen}");
    drop(runtime);
    std::fs::write(&config_path, serde_json::to_vec(&json!({
        "schema_version":2,"database_path":database,"workspace_root":directory.path(),
        "workspace_id":workspace_id.as_str(),"session_id":session_id.as_str(),
        "provider":{"kind":"openai","origin":"https://openai.fixture.invalid","base_path":"/v1",
            "destination_fingerprint":"openai-destination-v1","account_profile":"openai-fixture-profile",
            "api_revision":"2026-08-19","model":"openai-fixture-model-v1",
            "transport_options_fingerprint":"openai-transport-v1","api_surface":"responses",
            "service_tier":"flex","credential_env":"CODEPURSUIT_TIER_CREDENTIAL_MUST_NOT_BE_READ"},
        "builtin_policy":"read_only","approval_policy":"deny","instruction_policy":"disabled",
        "egress":{"expires_at_unix_ms":u64::MAX}
    })).unwrap()).unwrap();
    for json_output in [true, false] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_codepursuit"));
        command.args(["inspect", "--config"]).arg(&config_path);
        if json_output {
            command.arg("--json");
        }
        let result = command
            .arg(session_id.as_str())
            .env_remove("CODEPURSUIT_TIER_CREDENTIAL_MUST_NOT_BE_READ")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let screen = String::from_utf8(result.stdout).unwrap();
        if json_output {
            let value: Value = serde_json::from_str(&screen).unwrap();
            assert_eq!(value["requested_service_tier"], "priority");
            assert_eq!(value["current_attempt"]["actual_service_tier"], "default");
            assert_eq!(value["current_attempt"]["usage"], json!([]));
        } else {
            assert!(
                screen.contains("Requested service tier: priority"),
                "{screen}"
            );
            assert!(screen.contains("Actual service tier: default"), "{screen}");
            println!("B01 normal inspect\n{screen}");
        }
    }
    let reopened = SqliteRuntimeJournal::open_read_only(&database, session_id).unwrap();
    assert_eq!(reopened.records(), records);
    assert_eq!(
        ProductView::from_journal(&reopened)
            .requested_service_tier
            .as_deref(),
        Some("priority")
    );
    assert_eq!(
        provider.transcript.len(),
        1,
        "status and inspect do not dispatch"
    );
}

#[test]
fn anthropic_speed_survives_reopen_and_normal_cli_inspection() {
    use codepursuit_core::ProviderSpeed;
    let directory = TestDirectory::new("anthropic-speed");
    let database = directory.path().join("runtime.db");
    let config_path = directory.path().join("config.json");
    let session_id = SessionId::new("anthropic-speed-session").unwrap();
    let workspace_id = WorkspaceId::new("anthropic-speed-workspace").unwrap();
    let provider_target = target("anthropic", "messages");
    let descriptor = SessionDescriptor::new(provider_target.clone(), "{}")
        .unwrap()
        .with_anthropic_speed(Some(ProviderSpeed::new("fast").unwrap()));
    let mut runtime = SessionRuntime::create(
        &database,
        directory.path(),
        session_id.clone(),
        workspace_id.clone(),
        &descriptor,
        BuiltinToolPolicy::ReadOnly,
        SessionApproval::Deny,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let text = "speed observed";
    let response = anthropic_sse(vec![
        json!({"type":"message_start","message":{"id":"speed-message","type":"message","role":"assistant",
            "model":"anthropic-fixture-model-v1","content":[],"stop_reason":null,"stop_sequence":null,
            "usage":{"input_tokens":20,"output_tokens":0,"speed":"standard"}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},
            "usage":{"output_tokens":3}}),
        json!({"type":"message_stop"}),
    ]);
    let mut provider = ScriptedNativeProvider::new(
        Box::new(AnthropicMessagesAdapter::new(provider_target).unwrap()),
        vec![NativeExchange {
            chunks: vec![response.into_bytes()],
            transport_end: NativeTransportEnd::CleanEof,
        }],
    );
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let options = |prompt, interactive| CliOptions {
        prompt,
        attachments: Vec::new(),
        interactive,
        input_echoes_to_diagnostics: false,
        json: false,
        interactive_approval: false,
        local_config_display: None,
    };
    assert_eq!(
        serve_cli(
            &mut runtime,
            &mut provider,
            Cursor::new(Vec::<u8>::new()),
            &mut output,
            &mut diagnostics,
            options(Some("observe speed".to_owned()), false)
        )
        .unwrap(),
        RunExit::Success
    );
    assert_eq!(provider.transcript.len(), 1);
    let view = runtime.product_view();
    assert_eq!(view.requested_anthropic_speed.as_deref(), Some("fast"));
    assert_eq!(
        view.current_attempt
            .as_ref()
            .unwrap()
            .actual_speed
            .as_deref(),
        Some("standard")
    );
    assert_eq!(view.current_attempt.as_ref().unwrap().usage.len(), 1);
    assert_eq!(
        view.current_attempt.as_ref().unwrap().usage[0].total_tokens,
        Some(23)
    );
    let records = runtime.records().to_vec();
    serve_cli(
        &mut runtime,
        &mut provider,
        Cursor::new(b"/status\n/exit\n"),
        &mut output,
        &mut diagnostics,
        options(None, true),
    )
    .unwrap();
    assert_eq!(provider.transcript.len(), 1);
    let screen = String::from_utf8(diagnostics).unwrap();
    assert!(
        screen.contains("requested_anthropic_speed=fast"),
        "{screen}"
    );
    assert!(screen.contains("actual_speed=standard"), "{screen}");
    assert!(
        screen.contains("https://platform.claude.com/docs/en/about-claude/pricing"),
        "{screen}"
    );
    println!("B01 speed CLI /status\n{screen}");
    drop(runtime);
    std::fs::write(&config_path, serde_json::to_vec(&json!({
        "schema_version":2,"database_path":database,"workspace_root":directory.path(),
        "workspace_id":workspace_id.as_str(),"session_id":session_id.as_str(),
        "provider":{"kind":"anthropic","origin":"https://anthropic.fixture.invalid","base_path":"/v1",
            "destination_fingerprint":"anthropic-destination-v1","account_profile":"anthropic-fixture-profile",
            "api_revision":"2026-08-19","model":"anthropic-fixture-model-v1",
            "transport_options_fingerprint":"anthropic-transport-v1","api_surface":"messages",
            "anthropic_speed":"standard","credential_env":"CODEPURSUIT_SPEED_CREDENTIAL_MUST_NOT_BE_READ"},
        "builtin_policy":"read_only","approval_policy":"deny","instruction_policy":"disabled",
        "egress":{"expires_at_unix_ms":u64::MAX}
    })).unwrap()).unwrap();
    for json_output in [true, false] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_codepursuit"));
        command.args(["inspect", "--config"]).arg(&config_path);
        if json_output {
            command.arg("--json");
        }
        let result = command
            .arg(session_id.as_str())
            .env_remove("CODEPURSUIT_SPEED_CREDENTIAL_MUST_NOT_BE_READ")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let screen = String::from_utf8(result.stdout).unwrap();
        if json_output {
            let value: Value = serde_json::from_str(&screen).unwrap();
            assert_eq!(value["requested_anthropic_speed"], "fast");
            assert_eq!(value["current_attempt"]["actual_speed"], "standard");
            assert_eq!(value["current_attempt"]["usage"][0]["total_tokens"], 23);
        } else {
            assert!(screen.contains("Requested speed: fast"), "{screen}");
            assert!(screen.contains("Actual speed: standard"), "{screen}");
            println!("B01 normal inspect\n{screen}");
        }
    }
    let reopened = SqliteRuntimeJournal::open_read_only(&database, session_id).unwrap();
    assert_eq!(reopened.records(), records);
    assert_eq!(
        ProductView::from_journal(&reopened)
            .requested_anthropic_speed
            .as_deref(),
        Some("fast")
    );
    assert_eq!(
        provider.transcript.len(),
        1,
        "status and inspect do not dispatch"
    );
}
