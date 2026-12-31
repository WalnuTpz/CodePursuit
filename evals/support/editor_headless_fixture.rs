//! Fixed Provider Headless owner for isolated editor acceptance runs.
//! The supplied config, workspace, and database must share a fixture directory.

use std::collections::VecDeque;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, BufReader, Write};
use std::path::{Path, PathBuf};

use codepursuit::{
    Product, ProductConfig, invocation_disclosure_jsonl, serve_headless_with_local_approvals,
};
use codepursuit_core::{ContextFragmentContent, ContextFragmentKind, ProviderRequest};
use codepursuit_platform::ProcessCancellation;
use codepursuit_protocol::SessionId;
use codepursuit_storage::SqliteRuntimeJournal;
use serde_json::json;

#[path = "../../tests/support/scripted_tools.rs"]
#[allow(dead_code)]
mod scripted_tools;

const CREDENTIAL_ENV: &str = "CODEPURSUIT_N25_FIXTURE_CREDENTIAL";
const FAKE_CREDENTIAL: &str = "synthetic-n25-local-no-dispatch";

fn main() {
    if let Err(error) = run(env::args_os().skip(1).collect()) {
        eprintln!("editor-headless-fixture: {error}");
        std::process::exit(2);
    }
}

fn run(arguments: Vec<std::ffi::OsString>) -> Result<(), String> {
    let Some(command) = arguments.first().and_then(|value| value.to_str()) else {
        return Err(usage());
    };
    match command {
        "seed" if arguments.len() == 2 => seed(PathBuf::from(&arguments[1])),
        "headless" => run_headless(arguments.into_iter().skip(1).collect()),
        _ => Err(usage()),
    }
}

fn usage() -> String {
    "usage: editor-headless-fixture seed <config.json> | editor-headless-fixture headless <config.json> --session <existing-id> --local-approvals".to_owned()
}

fn load_config(path: &Path) -> Result<ProductConfig, String> {
    let contents = fs::read_to_string(path)
        .map_err(|error| format!("could not read config {}: {error}", path.display()))?;
    let wire: serde_json::Value =
        serde_json::from_str(&contents).map_err(|error| error.to_string())?;
    for field in ["mcp_servers", "lsp_servers", "after_edit"] {
        if wire
            .get(field)
            .and_then(serde_json::Value::as_array)
            .is_some_and(|entries| !entries.is_empty())
        {
            return Err(format!("fixture config must not enable {field}"));
        }
    }
    ProductConfig::from_json(&contents).map_err(|error| error.to_string())
}

fn verify_fixture_config(config: &ProductConfig, config_path: &Path) -> Result<(), String> {
    let disclosure = config.invocation_disclosure();
    if disclosure.approval_policy != "interactive" {
        return Err("fixture requires approval_policy=interactive".to_owned());
    }
    if disclosure.provider.kind != "openai"
        || disclosure.provider.origin != "https://127.0.0.1:1"
        || disclosure.provider.model != "fixture-model"
    {
        return Err("fixture requires its synthetic loopback Provider target".to_owned());
    }
    if disclosure.credential.environment_variable.as_deref() != Some(CREDENTIAL_ENV) {
        return Err(format!(
            "fixture config must use credential_env={CREDENTIAL_ENV}"
        ));
    }
    if env::var(CREDENTIAL_ENV).ok().as_deref() != Some(FAKE_CREDENTIAL) {
        return Err(format!(
            "fixture must run with its fixed synthetic credential in {CREDENTIAL_ENV}"
        ));
    }
    let run_directory = fs::canonicalize(config_path.parent().unwrap_or(Path::new(".")))
        .map_err(|error| format!("could not resolve fixture directory: {error}"))?;
    let workspace = fs::canonicalize(config.workspace_root())
        .map_err(|error| format!("could not resolve fixture workspace: {error}"))?;
    let database_directory = config
        .database_path()
        .parent()
        .ok_or_else(|| "fixture database path needs a parent directory".to_owned())
        .and_then(|path| {
            fs::canonicalize(path)
                .map_err(|error| format!("could not resolve fixture database directory: {error}"))
        })?;
    if !workspace.starts_with(&run_directory) || !database_directory.starts_with(&run_directory) {
        return Err(
            "fixture workspace and database must be inside its config directory".to_owned(),
        );
    }
    Ok(())
}

fn seed(path: PathBuf) -> Result<(), String> {
    let config = load_config(&path)?;
    verify_fixture_config(&config, &path)?;
    if config.database_path().exists() {
        return Err("seed requires a fresh database; use a new run directory".to_owned());
    }
    let session_id = config.session_id().clone();
    let workspace_root = config.workspace_root().to_path_buf();
    let product = Product::open_or_create(config, ProcessCancellation::default(), |_| {})
        .map_err(|error| error.to_string())?;
    drop(product);
    println!(
        "seeded session={} workspace={}",
        session_id.as_str(),
        workspace_root.display()
    );
    Ok(())
}

struct HeadlessArguments {
    config_path: PathBuf,
    session_id: SessionId,
}

fn parse_headless(arguments: Vec<std::ffi::OsString>) -> Result<HeadlessArguments, String> {
    let mut config_path = None;
    let mut session_id = None;
    let mut local_approvals = false;
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        if argument == "--session" {
            if session_id.is_some() {
                return Err("headless accepts --session once".to_owned());
            }
            let value = arguments
                .next()
                .ok_or_else(|| "headless --session requires one existing Session ID".to_owned())?
                .into_string()
                .map_err(|_| "headless Session ID must be UTF-8".to_owned())?;
            session_id = Some(
                SessionId::new(value)
                    .map_err(|_| "headless Session ID must not be empty".to_owned())?,
            );
        } else if argument == "--local-approvals" {
            if local_approvals {
                return Err("headless accepts --local-approvals once".to_owned());
            }
            local_approvals = true;
        } else if argument.to_string_lossy().starts_with('-') {
            return Err(format!(
                "unknown headless option {}",
                argument.to_string_lossy()
            ));
        } else if config_path.is_some() {
            return Err("headless accepts exactly one config path".to_owned());
        } else {
            config_path = Some(PathBuf::from(argument));
        }
    }
    if !local_approvals {
        return Err("fixture headless requires --local-approvals".to_owned());
    }
    Ok(HeadlessArguments {
        config_path: config_path.ok_or_else(|| "headless requires one config path".to_owned())?,
        session_id: session_id.ok_or_else(|| "headless requires --session".to_owned())?,
    })
}

fn run_headless(arguments: Vec<std::ffi::OsString>) -> Result<(), String> {
    let HeadlessArguments {
        config_path,
        session_id,
    } = parse_headless(arguments)?;
    let run_directory = config_path
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let capture_path = run_directory.join("provider-request-input.safe.jsonl");
    let config = load_config(&config_path)?;
    verify_fixture_config(&config, &config_path)?;
    let mut disclosure = config.invocation_disclosure();
    disclosure.approval_authority = Some("local");
    let journal = SqliteRuntimeJournal::open_read_only(config.database_path(), session_id.clone())
        .map_err(|error| error.to_string())?;
    let cursor = journal.last_event_sequence();
    drop(journal);
    let disclosure_line = invocation_disclosure_jsonl(session_id.clone(), cursor, &disclosure)
        .map_err(|error| error.to_string())?;

    let mut product =
        Product::open_existing(config, session_id, ProcessCancellation::default(), |_| {})
            .map_err(|error| error.to_string())?;
    let (runtime, _configured_provider, _) = product.parts_mut();
    let mut provider = scripted_provider();
    let mut stdout = io::stdout().lock();
    stdout
        .write_all(disclosure_line.as_bytes())
        .and_then(|()| stdout.flush())
        .map_err(|error| error.to_string())?;
    let serve_result = serve_headless_with_local_approvals(
        runtime,
        &mut provider,
        BufReader::new(io::stdin()),
        &mut stdout,
    );
    let flush_result = stdout.flush();
    let capture_result = write_safe_provider_requests(&capture_path, &provider.requests);
    let mut failures = Vec::new();
    if let Err(error) = serve_result {
        failures.push(error.to_string());
    }
    if let Err(error) = flush_result {
        failures.push(format!("could not flush Headless output: {error}"));
    }
    if let Err(error) = capture_result {
        failures.push(format!(
            "could not save ProviderRequest input capture: {error}"
        ));
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

fn write_safe_provider_requests(
    path: &std::path::Path,
    requests: &[ProviderRequest],
) -> io::Result<()> {
    // This fixture capture contains submitted user text and plain-text attachment bytes.
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    for request in requests {
        serde_json::to_writer(&mut file, &safe_provider_request(request))
            .map_err(io::Error::other)?;
        file.write_all(b"\n")?;
    }
    file.sync_all()
}

fn safe_provider_request(request: &ProviderRequest) -> serde_json::Value {
    let (request_kind, attempt_id, context) = match request {
        ProviderRequest::Start {
            attempt_id,
            context,
        } => ("start", attempt_id, context),
        ProviderRequest::Continue {
            attempt_id,
            context,
        } => ("continue", attempt_id, context),
        ProviderRequest::NativeContinuation { .. } => {
            panic!("the editor fixture does not emit native continuation offers")
        }
    };
    let user_inputs = context
        .fragments()
        .iter()
        .filter(|fragment| fragment.kind() == ContextFragmentKind::UserInput)
        .filter_map(|fragment| {
            let (text, attachments, content_variant) = match fragment.content() {
                ContextFragmentContent::Text(text) => (text.as_str(), &[][..], "text"),
                ContextFragmentContent::UserInput { text, attachments } => {
                    (text.as_str(), attachments.as_slice(), "user_input")
                }
                _ => return None,
            };
            let attachments = attachments
                .iter()
                .map(|attachment| {
                    let bytes = attachment.bytes();
                    let text_content = if attachment.media_type() == "text/plain" {
                        std::str::from_utf8(bytes)
                            .ok()
                            .map(|text| serde_json::Value::String(text.to_owned()))
                            .unwrap_or(serde_json::Value::Null)
                    } else {
                        serde_json::Value::Null
                    };
                    json!({
                        "display_name": attachment.display_name(),
                        "media_type": attachment.media_type(),
                        "size_bytes": bytes.len(),
                        "text_content": text_content,
                    })
                })
                .collect::<Vec<_>>();
            Some(json!({
                "content_variant": content_variant,
                "sensitivity": format!("{:?}", fragment.sensitivity()),
                "text": text,
                "attachments": attachments,
            }))
        })
        .collect::<Vec<_>>();
    json!({
        "request_kind": request_kind,
        "attempt_id": attempt_id.as_str(),
        "context_bytes": context.total_bytes(),
        "capture_policy": "user-input fragments and text/plain attachment content only; other context omitted",
        "user_inputs": user_inputs,
    })
}

fn scripted_provider() -> scripted_tools::ScriptedProvider {
    use codepursuit::WORKSPACE_PATCH_OPERATION;

    scripted_tools::ScriptedProvider {
        calls: VecDeque::from([
            (
                WORKSPACE_PATCH_OPERATION,
                json!({
                    "schema_version": 1,
                    "path": "src/quote.js",
                    "edits": [{
                        "old_text": "  const shippingCents = shippingCentsFor(merchandiseSubtotalCents - discountCents);\n",
                        "new_text": "  const shippingCents = shippingCentsFor(merchandiseSubtotalCents);\n"
                    }]
                }),
            ),
            (
                WORKSPACE_PATCH_OPERATION,
                json!({
                    "schema_version": 1,
                    "path": "src/shipping.js",
                    "edits": [{
                        "old_text": "export const FREE_SHIPPING_THRESHOLD_CENTS = \"5000\";\n",
                        "new_text": "export const FREE_SHIPPING_THRESHOLD_CENTS = 5000;\n"
                    }]
                }),
            ),
        ]),
        final_text: Some(
            "Scripted no-Provider control completed; this response does not claim model reasoning.",
        ),
        ..Default::default()
    }
}
