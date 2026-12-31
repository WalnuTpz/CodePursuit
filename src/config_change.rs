use crate::product::{LoadedConfigField, LoadedConfigSnapshot};
use crate::{
    InvocationDisclosure, LocalConfigDisplay, Product, ProductConfig, ProductError,
    SessionApproval, SessionRuntime,
};
use codepursuit_platform::ProcessCancellation;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::PathBuf;

/// A prepared replacement remains separate until the old owner has cleaned up.
pub struct PreparedConfiguration {
    pub product: Product,
    pub display: LocalConfigDisplay,
    pub disclosure: InvocationDisclosure,
}

pub(crate) struct ConfigurationCandidate {
    config: ProductConfig,
    config_path: PathBuf,
    config_source: String,
    preview: String,
}

impl ConfigurationCandidate {
    pub(crate) fn load(
        display: &LocalConfigDisplay,
        current: &SessionRuntime,
    ) -> Result<Self, String> {
        // The parser reads once; no credentials, server discovery, or Session
        // creation are involved in comparing the resulting configuration.
        let config = crate::config_file::load_product_config(&display.config_path)
            .map_err(|error| error.to_string())?;
        let snapshot = config.configuration_snapshot();
        let preview = preview(&display.loaded_config, &snapshot, current, &config)?;
        Ok(Self {
            config,
            config_path: display.config_path.clone(),
            config_source: display.config_source.clone(),
            preview,
        })
    }

    pub(crate) fn preview_text(&self) -> String {
        self.preview.clone()
    }

    pub(crate) fn prepare(
        self,
        current: &SessionRuntime,
        cancellation: ProcessCancellation,
        loading: impl FnMut(&str),
    ) -> Result<PreparedConfiguration, ProductError> {
        let mut display = LocalConfigDisplay::from_config(
            self.config_path,
            self.config_source,
            self.config.workspace_root().to_path_buf(),
            &self.config,
        );
        let disclosure = self.config.invocation_disclosure();
        let mut product =
            Product::create_new_from_runtime(current, self.config, cancellation, loading)?;
        let (runtime, _, _) = product.parts_mut();
        let session_id = runtime.projection().session_id().clone();
        let workspace = runtime.workspace_handle();
        display.workspace_root = std::path::absolute(workspace.root_path()).map_err(|source| {
            ProductError::NewSession {
                session_id,
                source: Box::new(ProductError::WorkspaceDisplayPath(source)),
            }
        })?;
        Ok(PreparedConfiguration {
            product,
            display,
            disclosure,
        })
    }
}

const MAX_PREVIEW_BYTES: usize = 12 * 1024;
const MAX_DIFF_LINES: usize = 64;

fn preview(
    old: &LoadedConfigSnapshot,
    new: &LoadedConfigSnapshot,
    current: &SessionRuntime,
    candidate: &ProductConfig,
) -> Result<String, String> {
    let descriptor = current.current_descriptor();
    let language = current
        .response_language()
        .map_err(|error| error.to_string())?;
    let anthropic = descriptor.anthropic_thinking().map(|value| {
        json!({
            "type": value.mode(), "budget_tokens": value.budget_tokens()
        })
    });
    let gemini = descriptor.gemini_thinking().map(|value| {
        json!({
            "level": value.level_value(), "budget_tokens": value.budget_tokens()
        })
    });
    let coding = matches!(
        &new.fields["builtin_policy"],
        LoadedConfigField::Simple(policy) if policy == "coding"
    );
    let enables_commands =
        coding && current.builtin_tool_policy() != crate::BuiltinToolPolicy::Coding;
    let mut output = String::from(
        "Session selections (current → candidate new Session default; keep retains current):\n",
    );
    for (label, field, value) in [
        (
            "model",
            "provider.model",
            json!(descriptor.provider_target().model().as_str()),
        ),
        (
            "reasoning_effort",
            "provider.reasoning_effort",
            json!(descriptor.reasoning_effort()),
        ),
        (
            "service_tier",
            "provider.service_tier",
            json!(descriptor.service_tier().map(|tier| tier.as_str())),
        ),
        (
            "anthropic_speed",
            "provider.anthropic_speed",
            json!(descriptor.anthropic_speed().map(|speed| speed.as_str())),
        ),
        (
            "anthropic_thinking",
            "provider.anthropic_thinking",
            json!(anthropic),
        ),
        ("gemini_thinking", "provider.gemini_thinking", json!(gemini)),
        (
            "response_language",
            "response_language",
            json!(language.as_str()),
        ),
        (
            "permission_mode",
            "approval_policy",
            json!(permission_name(current.permission_mode())),
        ),
    ] {
        let Some(LoadedConfigField::Simple(candidate)) = new.fields.get(field) else {
            unreachable!("candidate snapshot includes each Session default")
        };
        output.push_str(&format!(
            "  {label}: {} → {}\n",
            render_simple(&value),
            render_simple(candidate),
        ));
        if field == "approval_policy" && (&value != candidate || enables_commands) {
            let scope = match candidate.as_str() {
                Some("full") if coding => {
                    "Authorized calls run without prompts. Foreground commands default to host files and network."
                }
                Some("full") => "Authorized calls run without prompts.",
                Some("auto") => {
                    "Commands default to Strong offline. Eligible Host and web requests go to the automatic reviewer."
                }
                Some("ask") => {
                    "Commands default to Strong offline. You decide Host and web requests."
                }
                Some("allow_once") => {
                    "Each authorized call is approved automatically, including Host commands."
                }
                Some("deny") => "Calls requiring approval are denied.",
                Some("external") => "The configured external controller decides approval requests.",
                Some("interactive") => "You decide individual command and edit requests.",
                _ => unreachable!("startup approval policy is validated"),
            };
            output.push_str(&format!("    {scope}\n"));
        }
    }
    if !descriptor
        .provider_target()
        .same_connection(candidate.provider_target())
    {
        output.push_str("The Provider connection or account will change. The new Session starts without the old conversation or private Provider continuation data. Keep the original configuration to resume that Session.\n");
    }
    output.push_str("MCP: current registry may have been changed by /mcp reload; use /mcp for its current catalog.\n\nStartup configuration → previewed configuration for a new Session:\n");
    let mut lines = Vec::new();
    for (name, old_value) in &old.fields {
        let Some(new_value) = new.fields.get(name) else {
            continue;
        };
        if old_value == new_value {
            continue;
        }
        if let Some(note) = change_note(name, new_value) {
            lines.push(format!("  {note}"));
        }
        match (old_value, new_value) {
            (LoadedConfigField::Simple(a), LoadedConfigField::Simple(b)) => {
                lines.push(format!(
                    "  {name}: {} → {}",
                    render_simple(a),
                    render_simple(b)
                ));
            }
            (LoadedConfigField::Private(_), LoadedConfigField::Private(_)) => {
                lines.push(format!("  {name}: changed"));
            }
            (LoadedConfigField::Complex(a), LoadedConfigField::Complex(b)) => {
                complex_changes(name, a, b, &mut lines);
            }
            _ => unreachable!("snapshot fields use a fixed representation"),
        }
    }
    if lines.is_empty() {
        output.push_str("  No startup configuration changes.\n");
    } else {
        for (index, line) in lines.iter().enumerate() {
            if index == MAX_DIFF_LINES || output.len() + line.len() + 200 > MAX_PREVIEW_BYTES {
                output.push_str("  Further changes omitted from this preview.\n");
                break;
            }
            output.push_str(line);
            output.push('\n');
        }
    }
    output.push_str("The new Session uses the previewed configuration and a fresh ID; configured session_id is ignored. /config keep retains the current Session.\n");
    Ok(output)
}

fn change_note(name: &str, new: &LoadedConfigField) -> Option<&'static str> {
    if let LoadedConfigField::Complex(value) = new
        && collection_count(value) == Some(0)
    {
        return None;
    }
    match name {
        "instruction_policy" => {
            Some("Rules and Skills supply instructions. Tool permissions are separate.")
        }
        "reference_directories" => {
            Some("Reference tools and Strong commands can read these roots in the new Session.")
        }
        "linked_workspace.root" | "workspace_root" => {
            Some("The new Session uses this root for Workspace tools. Coding also permits writes.")
        }
        "after_edit" => Some(
            "Checks run after managed edits in the primary Workspace. Strong, read-only, network denied.",
        ),
        "lsp_servers" => {
            Some("Servers start when the new Session opens. Strong, read-only, network denied.")
        }
        "mcp_servers" => Some(
            "Discovery starts when the new Session opens. HTTPS uses a separate service grant. Local servers use Strong, read-only, with network denied except configured preview channels.",
        ),
        "process_toolchains.rust" | "process_toolchains.node" => {
            Some("Strong mounts this toolchain read-only. Host commands use its bin directory.")
        }
        "process_toolchains.cargo_registry" => {
            Some("Strong mounts the Cargo registry read-only for offline builds.")
        }
        _ => None,
    }
}

fn permission_name(mode: SessionApproval) -> &'static str {
    match mode {
        SessionApproval::AllowOnce => "allow_once",
        SessionApproval::Deny => "deny",
        SessionApproval::RequireResponse => "external",
        SessionApproval::Interactive => "interactive",
        SessionApproval::Ask => "ask",
        SessionApproval::Auto => "auto",
        SessionApproval::Full => "full",
    }
}

fn render_simple(value: &Value) -> String {
    let text = match value {
        Value::Null => "default / unset".to_owned(),
        Value::String(text) => text.clone(),
        _ => value.to_string(),
    };
    let text = crate::terminal_text::single_line_terminal_text(&text);
    if text.len() <= 160 {
        return text;
    }
    let head = text.floor_char_boundary(93);
    let tail = text.ceil_char_boundary(text.len() - 64);
    format!("{}…{}", &text[..head], &text[tail..])
}

fn collection_count(value: &Value) -> Option<usize> {
    match value {
        Value::Array(values) => Some(values.len()),
        Value::Object(values) => Some(values.len()),
        _ => None,
    }
}

fn change_summary(name: &str, old: &Value, new: &Value) -> String {
    match (collection_count(old), collection_count(new)) {
        (Some(a), Some(b)) => format!("  {name}: changed ({a} → {b} entries)"),
        _ => format!("  {name}: changed"),
    }
}

fn complex_changes(name: &str, old: &Value, new: &Value, lines: &mut Vec<String>) {
    lines.push(change_summary(name, old, new));
    if name == "reference_directories" {
        let ids: BTreeSet<_> = [old, new]
            .into_iter()
            .flat_map(|v| {
                v.as_object()
                    .expect("reference roots are keyed by ID")
                    .keys()
            })
            .collect();
        for id in ids {
            if old[id] != new[id] {
                lines.push(format!(
                    "  {name}.{id}: {} → {}",
                    render_simple(&old[id]),
                    render_simple(&new[id])
                ));
            }
        }
        return;
    }
    if name == "instruction_exclusions" {
        let (Some(old), Some(new)) = (old.as_array(), new.as_array()) else {
            return;
        };
        let initial_len = lines.len();
        for (symbol, entries, other) in [("-", old, new), ("+", new, old)] {
            for entry in entries.iter().filter(|entry| !other.contains(entry)) {
                if lines.len() - initial_len == 12 {
                    lines.push(format!("  {name}: additional changed entries omitted"));
                    return;
                }
                lines.push(format!(
                    "  {name}: {symbol} {} {}",
                    render_simple(&entry["source"]),
                    render_simple(&entry["path"]),
                ));
            }
        }
        return;
    }
    if !matches!(name, "mcp_servers" | "lsp_servers" | "after_edit") {
        return;
    }
    let (Some(old), Some(new)) = (old.as_array(), new.as_array()) else {
        return;
    };
    let initial_len = lines.len();
    for index in 0..old.len().max(new.len()) {
        let a = old.get(index).unwrap_or(&Value::Null);
        let b = new.get(index).unwrap_or(&Value::Null);
        if a == b {
            continue;
        }
        if lines.len() - initial_len >= 12 {
            lines.push(format!("  {name}: additional changed entries omitted"));
            return;
        }
        let keys: BTreeSet<_> = [a, b]
            .into_iter()
            .filter_map(Value::as_object)
            .flat_map(|item| item.keys())
            .collect();
        let before_id = &a["id"];
        let after_id = &b["id"];
        let identity = if before_id == after_id {
            render_simple(before_id)
        } else {
            format!("{} → {}", render_simple(before_id), render_simple(after_id))
        };
        lines.push(format!("  {name}[{index}].id: {identity}"));
        for key in keys {
            let before = &a[key];
            let after = &b[key];
            if key == "id" || before == after {
                continue;
            }
            if lines.len() - initial_len >= 12 {
                lines.push(format!("  {name}: additional changed fields omitted"));
                return;
            }
            lines.push(format!(
                "    {name}[{index}].{key}: {}",
                service_change(key, before, after)
            ));
        }
    }
}

fn service_change(key: &str, before: &Value, after: &Value) -> String {
    match key {
        "url" => {
            fn origin(value: &Value) -> String {
                let Some(url) = value.as_str() else {
                    return "absent".to_owned();
                };
                let uri: ureq::http::Uri = url.parse().expect("validated MCP URL");
                format!("https://{}", uri.authority().expect("MCP authority"))
            }
            format!(
                "{} → {} (URL changed, path hidden)",
                origin(before),
                origin(after)
            )
        }
        "command" => {
            let n = before.as_array().map_or(0, Vec::len);
            let m = after.as_array().map_or(0, Vec::len);
            let first = (0..n.max(m))
                .find(|&i| before.get(i) != after.get(i))
                .expect("different argv");
            format!("{n} → {m} arguments, first change at argv[{first}] (values hidden)")
        }
        "transport"
        | "preview_port"
        | "language_id"
        | "readiness"
        | "cwd"
        | "timeout_ms"
        | "protocol_version"
        | "egress_expires_at_unix_ms" => {
            format!("{} → {}", render_simple(before), render_simple(after))
        }
        _ => "changed (value hidden)".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::response_language::ResponseLanguage;
    use crate::session::acquire_owner_lock;
    use codepursuit_storage::SqliteRuntimeJournal;
    use std::fs;
    use tempfile::TempDir;

    fn fixture() -> (TempDir, PathBuf, Value, LocalConfigDisplay, Product) {
        fixture_with_approval("deny")
    }

    fn fixture_with_approval(
        approval: &str,
    ) -> (TempDir, PathBuf, Value, LocalConfigDisplay, Product) {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        let path = directory.path().join("config.json");
        let document = json!({
            "schema_version": 2,
            "database_path": directory.path().join("session.db"),
            "workspace_root": workspace,
            "session_id": "original",
            "workspace_id": "workspace",
            "provider": {
                "kind": "custom", "origin": "http://127.0.0.1:1", "base_path": "/v1",
                "destination_fingerprint": "fixture", "api_revision": "fixture",
                "model": "loaded-model", "transport_options_fingerprint": "fixture",
                "api_surface": "chat_completions"
            },
            "builtin_policy": "read_only", "approval_policy": approval,
            "instruction_policy": "disabled", "egress": {"expires_at_unix_ms": u64::MAX}
        });
        fs::write(&path, document.to_string()).unwrap();
        let config = ProductConfig::from_json(&document.to_string()).unwrap();
        let display = LocalConfigDisplay::from_config(
            path.clone(),
            "explicit",
            config.workspace_root().to_path_buf(),
            &config,
        );
        let product =
            Product::open_or_create(config, ProcessCancellation::default(), |_| {}).unwrap();
        (directory, path, document, display, product)
    }

    #[test]
    fn preview_shows_candidate_defaults_when_session_choices_changed_without_disk_drift() {
        let (_directory, _path, _document, display, mut original) = fixture_with_approval("full");
        let (current, _, _) = original.parts_mut();
        current.set_permission_mode(SessionApproval::Ask).unwrap();
        current.select_language(ResponseLanguage::English).unwrap();

        let candidate = ConfigurationCandidate::load(&display, current).unwrap();
        let text = candidate.preview_text();
        assert!(text.contains("permission_mode: ask → full"));
        assert!(!text.contains("host files and network"), "{text}");
        assert!(text.contains("response_language: en → auto"));
        assert!(text.contains("model: loaded-model → loaded-model"));
        assert!(text.contains("reasoning_effort: default / unset → default / unset"));
        assert!(text.contains("service_tier: default / unset → default / unset"));
        assert!(text.contains("anthropic_speed: default / unset → default / unset"));
        assert!(text.contains("anthropic_thinking: default / unset → default / unset"));
        assert!(text.contains("gemini_thinking: default / unset → default / unset"));
        assert!(text.contains("No startup configuration changes."));
    }

    #[test]
    fn enabling_coding_with_unchanged_full_discloses_unprompted_host_commands() {
        let (_directory, path, mut document, display, mut original) = fixture_with_approval("full");
        let (current, _, _) = original.parts_mut();
        document["builtin_policy"] = json!("coding");
        fs::write(&path, document.to_string()).unwrap();

        let text = ConfigurationCandidate::load(&display, current)
            .unwrap()
            .preview_text();
        assert!(text.contains("permission_mode: full → full"), "{text}");
        assert!(
            text.contains("builtin_policy: read_only → coding"),
            "{text}"
        );
        assert!(
            text.contains("Authorized calls run without prompts."),
            "{text}"
        );
        assert!(
            text.contains("Foreground commands default to host files and network."),
            "{text}"
        );
    }

    #[test]
    fn removing_last_services_keeps_the_diff_without_promising_startup() {
        let (_directory, path, mut document, mut display, mut original) = fixture();
        let (current, _, _) = original.parts_mut();
        document["mcp_servers"] = json!([{"id":"docs", "command":["python3", "docs.py"]}]);
        document["lsp_servers"] = json!([{
            "id":"python", "command":["python3", "server.py"], "language_id":"python"
        }]);
        document["after_edit"] = json!([{
            "id":"lint", "command":["python3", "lint.py"], "timeout_ms":5000
        }]);
        fs::write(&path, document.to_string()).unwrap();
        let added = ConfigurationCandidate::load(&display, current).unwrap();
        let notes = [
            "Discovery starts",
            "Servers start",
            "Checks run after managed edits",
        ];
        for note in notes {
            assert!(added.preview.contains(note), "{}", added.preview);
        }

        // Use the parsed startup snapshot without starting the fixture services.
        display.loaded_config = added.config.configuration_snapshot();
        for field in ["mcp_servers", "lsp_servers", "after_edit"] {
            document[field] = json!([]);
        }
        fs::write(&path, document.to_string()).unwrap();
        let text = ConfigurationCandidate::load(&display, current)
            .unwrap()
            .preview_text();
        for (field, id) in [
            ("mcp_servers", "docs"),
            ("lsp_servers", "python"),
            ("after_edit", "lint"),
        ] {
            assert!(
                text.contains(&format!("{field}: changed (1 → 0 entries)")),
                "{text}"
            );
            assert!(
                text.contains(&format!("{field}[0].id: {id} → default / unset")),
                "{text}"
            );
        }
        for note in notes {
            assert!(!text.contains(note), "{text}");
        }
    }

    #[test]
    fn preview_is_bounded_redacted_and_failure_keeps_original_usable() {
        let (_directory, path, mut document, display, mut original) = fixture();
        let (current, _, _) = original.parts_mut();
        current.set_permission_mode(SessionApproval::Full).unwrap();
        let database = current.database_path().to_path_buf();
        let descriptor = current.current_descriptor().clone();
        let count = SqliteRuntimeJournal::list_sessions(&database)
            .unwrap()
            .len();
        let absent_variable = format!("CODEPURSUIT_PREVIEW_ABSENT_{}", std::process::id());
        assert!(std::env::var_os(&absent_variable).is_none());
        document["provider"]["origin"] = json!("https://provider.invalid");
        document["provider"]["credential_env"] = json!(absent_variable);
        document["provider"]["model"] = json!("candidate-model");
        document["mcp_servers"] =
            json!([{"id": "sample", "command": ["/bin/false", "secret-command-argument"]}]);
        fs::write(&path, document.to_string()).unwrap();
        let candidate = ConfigurationCandidate::load(&display, current).unwrap();
        let text = candidate.preview_text();
        assert!(text.contains("loaded-model") && text.contains("candidate-model"));
        assert!(text.contains("permission_mode: full"));
        assert!(text.contains("private Provider continuation data"));
        assert!(text.contains("mcp_servers[0].command"));
        assert!(!text.contains("secret-command-argument"));
        assert!(text.len() <= MAX_PREVIEW_BYTES);
        assert_eq!(
            SqliteRuntimeJournal::list_sessions(&database)
                .unwrap()
                .len(),
            count
        );
        assert!(matches!(
            candidate.prepare(current, ProcessCancellation::default(), |_| {}),
            Err(ProductError::CredentialMissing)
        ));
        assert_eq!(current.current_descriptor(), &descriptor);
        current.select_language(ResponseLanguage::English).unwrap();
    }

    #[test]
    fn equal_counts_keep_the_changed_target_and_hide_private_values() {
        let common = format!("/opt/{}", "long-name/".repeat(24));
        let snapshot = |name: &str| {
            json!({
                "reference_directories": {"manual": format!("{common}{name}")},
                "mcp_servers": [{"id": "docs", "url": format!("https://127.0.0.1:8443/{name}")}],
                "lsp_servers": [{"id": "rust", "command": ["server", "--profile", name]}],
            })
        };
        let old = snapshot("previous");
        let new = snapshot("replacement");
        let mut lines = Vec::new();
        complex_changes(
            "reference_directories",
            &old["reference_directories"],
            &new["reference_directories"],
            &mut lines,
        );
        let roots = lines.join("\n");
        assert!(
            roots.contains("manual") && roots.contains("previous") && roots.contains("replacement"),
            "{roots}"
        );
        lines.clear();
        for field in ["mcp_servers", "lsp_servers"] {
            complex_changes(field, &old[field], &new[field], &mut lines);
        }
        let services = lines.join("\n");
        for expected in [
            "docs",
            "https://127.0.0.1:8443",
            "path hidden",
            "rust",
            "argv[2]",
        ] {
            assert!(services.contains(expected), "{services}");
        }
        assert!(!services.contains("previous") && !services.contains("replacement"));
    }

    #[test]
    fn previewed_choice_is_prepared_with_continuous_same_database_owner() {
        let (_directory, path, mut document, display, mut original) = fixture();
        let (current, _, _) = original.parts_mut();
        let database = current.database_path().to_path_buf();
        let old_id = current.projection().session_id().clone();
        let descriptor = current.current_descriptor().clone();
        let records = current.records().len();
        document["provider"]["model"] = json!("previewed-model");
        fs::write(&path, document.to_string()).unwrap();
        let candidate = ConfigurationCandidate::load(&display, current).unwrap();
        document["provider"]["model"] = json!("later-disk-model");
        fs::write(&path, document.to_string()).unwrap();
        let mut prepared = candidate
            .prepare(current, ProcessCancellation::default(), |_| {})
            .unwrap();
        assert_eq!(current.current_descriptor(), &descriptor);
        assert_eq!(current.records().len(), records);
        assert_eq!(prepared.disclosure.provider.model, "previewed-model");
        assert_eq!(prepared.display.loaded_model, "previewed-model");
        let (new_runtime, _, _) = prepared.product.parts_mut();
        assert_ne!(new_runtime.projection().session_id(), &old_id);
        assert_eq!(
            new_runtime
                .current_descriptor()
                .provider_target()
                .model()
                .as_str(),
            "previewed-model"
        );
        assert_eq!(new_runtime.database_path(), database);
        current.select_language(ResponseLanguage::English).unwrap();
        assert!(acquire_owner_lock(&database).is_err());
        drop(original);
        assert!(acquire_owner_lock(&database).is_err());
        drop(prepared);
        drop(acquire_owner_lock(&database).unwrap());
    }

    #[test]
    fn instruction_exclusions_preview_and_new_session_keep_old_identity() {
        let (_directory, path, _document, display, mut original) = fixture();
        let (current, _, _) = original.parts_mut();
        let old_id = current.projection().session_id().clone();
        let old_descriptor = current.current_descriptor().clone();
        let selected = r#"[{"source":"workspace","path":"vendor/AGENTS.md"},{"source":"personal","path":"AGENTS.md"}]"#;
        crate::config_file::set_config(&path, "instruction_exclusions", selected).unwrap();
        let before_invalid = fs::read(&path).unwrap();
        assert!(
            crate::config_file::set_config(
                &path,
                "instruction_exclusions",
                r#"[{"source":"personal","path":"vendor/AGENTS.md"}]"#,
            )
            .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), before_invalid);

        let shown: Value =
            serde_json::from_str(&crate::config_file::show_config(&path).unwrap()).unwrap();
        assert_eq!(shown["instruction_exclusions"].as_array().unwrap().len(), 2);
        let candidate = ConfigurationCandidate::load(&display, current).unwrap();
        let preview = candidate.preview_text();
        assert!(preview.contains("instruction_exclusions: changed (0 → 2 entries)"));
        assert!(preview.contains("+ workspace vendor/AGENTS.md"));
        assert!(preview.contains("+ personal AGENTS.md"));
        let mut prepared = candidate
            .prepare(current, ProcessCancellation::default(), |_| {})
            .unwrap();
        let (new_runtime, _, _) = prepared.product.parts_mut();
        let new_id = new_runtime.projection().session_id().clone();
        assert_ne!(new_id, old_id);
        assert_eq!(current.current_descriptor(), &old_descriptor);
        let snapshot: Value =
            serde_json::from_str(new_runtime.current_descriptor().configuration_snapshot())
                .unwrap();
        assert_eq!(
            snapshot["instruction_exclusions"],
            json!([
                {"source": "personal", "path": "AGENTS.md"},
                {"source": "workspace", "path": "vendor/AGENTS.md"}
            ])
        );
        drop(prepared);
        drop(original);

        let selected_config = crate::config_file::load_product_config(&path).unwrap();
        assert_eq!(
            selected_config
                .resume_preflight(&old_id)
                .unwrap()
                .configuration(),
            crate::ResumeBindingStatus::Changed
        );
        assert!(
            selected_config
                .open_existing_session(old_id.clone())
                .is_err()
        );
        drop(selected_config.open_existing_session(new_id).unwrap());
        crate::config_file::unset_config(&path, "instruction_exclusions").unwrap();
        let shown: Value =
            serde_json::from_str(&crate::config_file::show_config(&path).unwrap()).unwrap();
        assert!(shown.get("instruction_exclusions").is_none());
        let restored = crate::config_file::load_product_config(&path).unwrap();
        drop(restored.open_existing_session(old_id).unwrap());
    }

    #[test]
    fn alias_routes_to_current_database_and_replaced_path_does_not_reuse_owner() {
        let (directory, path, mut document, display, mut original) = fixture();
        let (current, _, _) = original.parts_mut();
        let database = current.database_path().to_path_buf();
        let alias = directory.path().join("alias.db");
        fs::hard_link(&database, &alias).unwrap();
        document["database_path"] = json!(alias);
        fs::write(&path, document.to_string()).unwrap();
        let candidate = ConfigurationCandidate::load(&display, current).unwrap();
        let mut prepared = candidate
            .prepare(current, ProcessCancellation::default(), |_| {})
            .unwrap();
        assert_eq!(prepared.product.parts_mut().0.database_path(), database);
        assert!(!directory.path().join("alias.db-wal").exists());
        drop(prepared);

        fs::remove_file(&database).unwrap();
        let candidate = ConfigurationCandidate::load(&display, current).unwrap();
        let error = candidate
            .prepare(current, ProcessCancellation::default(), |_| {})
            .err()
            .unwrap();
        assert!(
            matches!(error, ProductError::NewSession { source, .. } if matches!(*source, ProductError::Session(crate::SessionRuntimeError::DatabaseIdentityChanged { .. })))
        );
    }

    #[test]
    fn candidate_for_different_database_takes_its_own_owner() {
        let (directory, path, mut document, display, mut original) = fixture();
        let (current, _, _) = original.parts_mut();
        let old_database = current.database_path().to_path_buf();
        let new_database = directory.path().join("other.db");
        document["database_path"] = json!(new_database);
        fs::write(&path, document.to_string()).unwrap();
        let candidate = ConfigurationCandidate::load(&display, current).unwrap();
        let mut prepared = candidate
            .prepare(current, ProcessCancellation::default(), |_| {})
            .unwrap();
        assert_eq!(prepared.product.parts_mut().0.database_path(), new_database);
        assert!(acquire_owner_lock(&old_database).is_err());
        assert!(acquire_owner_lock(&new_database).is_err());
    }
}
