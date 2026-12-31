use codepursuit::{
    ConfigFileError, ProductConfig, create_config, set_config, show_config, unset_config,
};
use serde_json::{Value, json};
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-m6-config-file-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn config() -> Value {
    json!({
        "schema_version": 2,
        "database_path": "/tmp/codepursuit-config-file.db",
        "workspace_root": "/tmp/codepursuit-config-file-workspace",
        "session_id": "config-file-session",
        "workspace_id": "config-file-workspace",
        "provider": {
            "kind": "openai",
            "origin": "https://provider.invalid",
            "base_path": "/v1",
            "destination_fingerprint": "config-file-destination-v1",
            "account_profile": "config-file-profile",
            "api_revision": "2026-08-24",
            "model": "config-file-model",
            "transport_options_fingerprint": "config-file-transport-v1",
            "credential_env": "PATH"
        },
        "builtin_policy": "read_only",
        "approval_policy": "deny",
        "instruction_policy": "disabled",
        "egress": { "expires_at_unix_ms": 100 }
    })
}

fn write_config(path: &Path, value: &Value) {
    fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
}

#[test]
fn initial_config_validates_before_creating_parents_and_never_replaces_a_link() {
    let directory = TestDirectory::new();
    let path = directory.path().join("state/config.json");
    assert!(matches!(
        create_config(&path, "{}"),
        Err(ConfigFileError::InvalidConfiguration(_))
    ));
    assert!(!path.parent().unwrap().exists());

    std::fs::create_dir(path.parent().unwrap()).unwrap();
    let target = directory.path().join("keep.json");
    std::os::unix::fs::symlink(&target, &path).unwrap();
    let document = serde_json::to_string(&config()).unwrap();
    assert!(
        matches!(create_config(&path, &document), Err(ConfigFileError::Io(error))
        if error.kind() == std::io::ErrorKind::AlreadyExists)
    );
    assert_eq!(std::fs::read_link(&path).unwrap(), target);
    assert!(!target.exists());
    assert_eq!(
        std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
        1
    );
}

#[test]
fn show_is_strict_and_names_but_never_reads_the_credential_environment() {
    let directory = TestDirectory::new();
    let path = directory.path().join("config.json");
    write_config(&path, &config());

    let shown = show_config(&path).unwrap();
    assert!(shown.contains(r#""credential_env": "PATH""#));
    assert!(!shown.contains(&std::env::var("PATH").unwrap()));
    ProductConfig::from_json(&shown).unwrap();

    let mut unknown = config();
    unknown["unexpected"] = json!(true);
    write_config(&path, &unknown);
    assert!(matches!(
        show_config(&path),
        Err(ConfigFileError::InvalidConfiguration(_))
    ));
}

#[test]
fn service_tier_can_be_shown_set_and_unset_without_rewriting_invalid_values() {
    let directory = TestDirectory::new();
    let path = directory.path().join("config.json");
    write_config(&path, &config());

    for tier in [
        "auto",
        "default",
        "flex",
        "scale",
        "priority",
        "fast",
        "ultrafast",
    ] {
        set_config(&path, "provider.service_tier", tier).unwrap();
        let shown: Value = serde_json::from_str(&show_config(&path).unwrap()).unwrap();
        assert_eq!(shown["provider"]["service_tier"], tier);
    }
    let before = fs::read(&path).unwrap();
    assert!(set_config(&path, "provider.service_tier", "future").is_err());
    assert_eq!(fs::read(&path).unwrap(), before);
    unset_config(&path, "provider.service_tier").unwrap();
    let shown: Value = serde_json::from_str(&show_config(&path).unwrap()).unwrap();
    assert!(shown["provider"].get("service_tier").is_none());

    let mut anthropic = config();
    anthropic["provider"]["kind"] = json!("anthropic");
    write_config(&path, &anthropic);
    for speed in ["standard", "fast"] {
        set_config(&path, "provider.anthropic_speed", speed).unwrap();
        let shown: Value = serde_json::from_str(&show_config(&path).unwrap()).unwrap();
        assert_eq!(shown["provider"]["anthropic_speed"], speed);
    }
    let before = fs::read(&path).unwrap();
    assert!(set_config(&path, "provider.anthropic_speed", "future").is_err());
    assert_eq!(fs::read(&path).unwrap(), before);
    unset_config(&path, "provider.anthropic_speed").unwrap();
    let shown: Value = serde_json::from_str(&show_config(&path).unwrap()).unwrap();
    assert!(shown["provider"].get("anthropic_speed").is_none());
}

#[test]
fn set_repairs_invalid_output_limit_and_language_by_atomic_replacement() {
    let directory = TestDirectory::new();
    let path = directory.path().join("config.json");
    let mut invalid_limit = config();
    invalid_limit["provider"]["max_output_tokens"] = json!("8192");
    let mut invalid_language = config();
    invalid_language["response_language"] = json!("xx");

    for (mut document, key, replacement, expected, code) in [
        (
            invalid_limit,
            "provider.max_output_tokens",
            "8192",
            json!(8192),
            "product.invalid_json",
        ),
        (
            invalid_language,
            "response_language",
            "en",
            json!("en"),
            "product.invalid_configuration",
        ),
    ] {
        write_config(&path, &document);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let original = fs::read(&path).unwrap();
        let mut original_handle = fs::File::open(&path).unwrap();

        let show_error = show_config(&path).unwrap_err();
        let show_message = match show_error {
            ConfigFileError::InvalidConfiguration(error) => {
                assert_eq!(error.code(), code);
                error.to_string()
            }
            other => panic!("unexpected show error: {other:?}"),
        };

        set_config(&path, key, replacement).unwrap();
        assert!(show_message.contains(key));
        let saved = fs::read_to_string(&path).unwrap();
        ProductConfig::from_json(&saved).unwrap();
        match key {
            "provider.max_output_tokens" => {
                document["provider"]["max_output_tokens"] = expected;
            }
            "response_language" => document["response_language"] = expected,
            _ => unreachable!(),
        }
        assert_eq!(serde_json::from_str::<Value>(&saved).unwrap(), document);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
        let mut old_contents = Vec::new();
        original_handle.read_to_end(&mut old_contents).unwrap();
        assert_eq!(old_contents, original);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }
}

#[test]
fn set_keeps_original_when_candidate_is_invalid_or_known_keys_are_duplicated() {
    let directory = TestDirectory::new();
    let path = directory.path().join("config.json");
    let mut document = config();
    document["provider"]["max_output_tokens"] = json!("8192");
    document["response_language"] = json!("xx");
    write_config(&path, &document);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    let original = fs::read(&path).unwrap();

    let error = set_config(&path, "provider.max_output_tokens", "8192").unwrap_err();
    match error {
        ConfigFileError::InvalidConfiguration(error) => {
            assert_eq!(error.code(), "product.invalid_configuration");
            assert!(error.to_string().contains("response_language"));
        }
        other => panic!("unexpected candidate error: {other:?}"),
    }
    assert_eq!(fs::read(&path).unwrap(), original);
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);

    let mut duplicate_document = config();
    duplicate_document["response_language"] = json!("xx");
    let single_key = serde_json::to_string_pretty(&duplicate_document).unwrap();
    let duplicate_keys = single_key.replace(
        r#""model": "config-file-model""#,
        r#""model": "config-file-model", "model": "other-model""#,
    );
    assert_ne!(duplicate_keys, single_key);
    fs::write(&path, &duplicate_keys).unwrap();
    let original = fs::read(&path).unwrap();

    let error = set_config(&path, "response_language", "en").unwrap_err();
    match error {
        ConfigFileError::InvalidConfiguration(error) => {
            assert_eq!(error.code(), "product.invalid_json");
        }
        other => panic!("unexpected duplicate-key error: {other:?}"),
    }
    assert_eq!(fs::read(&path).unwrap(), original);
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn unset_repairs_invalid_fields_and_set_creates_missing_toolchain_object() {
    let directory = TestDirectory::new();
    let path = directory.path().join("config.json");
    let mut invalid_limit = config();
    invalid_limit["provider"]["max_output_tokens"] = json!("8192");
    let mut invalid_language = config();
    invalid_language["response_language"] = json!("xx");

    for (mut document, key) in [
        (invalid_limit, "provider.max_output_tokens"),
        (invalid_language, "response_language"),
    ] {
        write_config(&path, &document);
        unset_config(&path, key).unwrap();
        if key == "provider.max_output_tokens" {
            document["provider"]
                .as_object_mut()
                .unwrap()
                .remove("max_output_tokens");
        } else {
            document
                .as_object_mut()
                .unwrap()
                .remove("response_language");
        }
        let saved = fs::read_to_string(&path).unwrap();
        ProductConfig::from_json(&saved).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&saved).unwrap(), document);
    }

    write_config(&path, &config());
    set_config(&path, "process_toolchains.rust", "/opt/rust").unwrap();
    let saved = fs::read_to_string(&path).unwrap();
    ProductConfig::from_json(&saved).unwrap();
    let saved: Value = serde_json::from_str(&saved).unwrap();
    assert_eq!(saved["process_toolchains"]["rust"], "/opt/rust");
}

#[test]
fn edit_rejects_non_object_roots_and_parents_without_publishing() {
    let directory = TestDirectory::new();
    let path = directory.path().join("config.json");
    let assert_shape_error = |error: ConfigFileError, field: &str| {
        let message = error.to_string();
        match &error {
            ConfigFileError::InvalidConfiguration(error) => {
                assert_eq!(error.code(), "product.invalid_configuration");
            }
            other => panic!("unexpected shape error: {other:?}"),
        }
        assert!(message.contains(field));
        assert!(message.to_ascii_lowercase().contains("object"));
        assert!(!format!("{error:?} {error}").contains("B01_PRIVATE_PARENT"));
    };

    for root in [json!(null), json!([]), json!("B01_PRIVATE_PARENT")] {
        write_config(&path, &root);
        let original = fs::read(&path).unwrap();
        assert_shape_error(
            set_config(&path, "response_language", "en").unwrap_err(),
            "root",
        );
        assert_shape_error(
            unset_config(&path, "response_language").unwrap_err(),
            "root",
        );
        assert_eq!(fs::read(&path).unwrap(), original);
    }

    for (parent, set_key, value, unset_key) in [
        (
            "provider",
            "provider.model",
            "new-model",
            Some("provider.max_output_tokens"),
        ),
        ("egress", "egress.expires_at_unix_ms", "42", None),
        (
            "process_toolchains",
            "process_toolchains.rust",
            "/opt/rust",
            Some("process_toolchains.rust"),
        ),
    ] {
        for invalid_parent in [json!([1]), json!("B01_PRIVATE_PARENT")] {
            let mut document = config();
            document[parent] = invalid_parent;
            write_config(&path, &document);
            let original = fs::read(&path).unwrap();
            assert_shape_error(set_config(&path, set_key, value).unwrap_err(), parent);
            if let Some(key) = unset_key {
                assert_shape_error(unset_config(&path, key).unwrap_err(), parent);
            }
            assert_eq!(fs::read(&path).unwrap(), original);
        }
    }
}

#[test]
fn edit_rejects_duplicate_dynamic_keys_and_thinking_arguments() {
    let directory = TestDirectory::new();
    let path = directory.path().join("config.json");
    let mut document = config();
    document["response_language"] = json!("xx");
    document["reference_directories"] = json!({"B01_DYNAMIC_PRIVATE": "/tmp/ref-one"});
    let single_key = serde_json::to_string(&document).unwrap();
    let duplicate_keys = single_key.replace(
        r#""B01_DYNAMIC_PRIVATE":"/tmp/ref-one""#,
        r#""B01_DYNAMIC_PRIVATE":"/tmp/ref-one","B01_DYNAMIC_PRIVATE":"/tmp/ref-two""#,
    );
    assert_ne!(duplicate_keys, single_key);
    fs::write(&path, &duplicate_keys).unwrap();
    let original = fs::read(&path).unwrap();

    for unset in [false, true] {
        let result = if unset {
            unset_config(&path, "response_language")
        } else {
            set_config(&path, "response_language", "en")
        };
        let error = result.unwrap_err();
        match &error {
            ConfigFileError::InvalidConfiguration(error) => {
                assert_eq!(error.code(), "product.invalid_json");
            }
            other => panic!("unexpected duplicate-key error: {other:?}"),
        }
        assert!(error.to_string().to_ascii_lowercase().contains("duplicate"));
        assert!(!format!("{error:?} {error}").contains("B01_DYNAMIC_PRIVATE"));
        assert_eq!(fs::read(&path).unwrap(), original);
    }

    let trailing = format!("{single_key} {{}}");
    fs::write(&path, &trailing).unwrap();
    let error = set_config(&path, "response_language", "en").unwrap_err();
    assert!(matches!(
        error,
        ConfigFileError::InvalidConfiguration(error) if error.code() == "product.invalid_json"
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), trailing);

    for (kind, model, key, argument) in [
        (
            "anthropic",
            "claude-fixture",
            "provider.anthropic_thinking",
            r#"{"type":"adaptive","type":"adaptive"}"#,
        ),
        (
            "gemini",
            "gemini-fixture",
            "provider.gemini_thinking",
            r#"{"budget_tokens":0,"budget_tokens":-1}"#,
        ),
    ] {
        let mut document = config();
        document["provider"]["kind"] = json!(kind);
        document["provider"]["model"] = json!(model);
        write_config(&path, &document);
        let original = fs::read(&path).unwrap();
        let error = set_config(&path, key, argument).unwrap_err();
        assert!(matches!(
            error,
            ConfigFileError::InvalidValue { key: ref actual } if actual == key
        ));
        assert_eq!(fs::read(&path).unwrap(), original);
    }
}

#[test]
fn loopback_config_accepts_an_absent_credential_and_rejects_setting_one_atomically() {
    let directory = TestDirectory::new();
    let path = directory.path().join("loopback-config.json");
    let mut local = config();
    local["provider"]["kind"] = json!("custom");
    local["provider"]["api_surface"] = json!("chat_completions");
    local["provider"]["origin"] = json!("http://127.0.0.1:11434");
    local["provider"]
        .as_object_mut()
        .unwrap()
        .remove("credential_env");
    write_config(&path, &local);

    let shown = show_config(&path).unwrap();
    assert!(ProductConfig::from_json(&shown).unwrap().credential_ready());
    assert!(
        ProductConfig::from_json(&shown)
            .unwrap()
            .credential_env()
            .is_none()
    );

    let before_rejected_credential = fs::read(&path).unwrap();
    assert!(matches!(
        set_config(&path, "provider.credential_env", "LOCAL_TOKEN"),
        Err(ConfigFileError::InvalidConfiguration(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), before_rejected_credential);

    unset_config(&path, "provider.credential_env").unwrap();
    assert!(
        ProductConfig::from_json(&show_config(&path).unwrap())
            .unwrap()
            .credential_env()
            .is_none()
    );
}

#[test]
fn group_set_replaces_provider_from_anonymous_loopback_to_https_with_credential() {
    let directory = TestDirectory::new();
    let path = directory.path().join("config.json");
    let mut initial = config();
    initial["provider"]["kind"] = json!("custom");
    initial["provider"]["api_surface"] = json!("chat_completions");
    initial["provider"]["origin"] = json!("http://127.0.0.1:11434");
    initial["provider"]
        .as_object_mut()
        .unwrap()
        .remove("credential_env");
    write_config(&path, &initial);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    assert!(
        ProductConfig::from_json(&show_config(&path).unwrap())
            .unwrap()
            .credential_env()
            .is_none()
    );

    let mut replacement = initial["provider"].clone();
    replacement["origin"] = json!("https://provider.invalid");
    replacement["model"] = json!("remote-model");
    replacement["credential_env"] = json!("CODEPURSUIT_PROVIDER_TOKEN");
    replacement
        .as_object_mut()
        .unwrap()
        .remove("account_profile");
    let mut expected = initial.clone();
    expected["provider"] = replacement.clone();
    ProductConfig::from_json(&expected.to_string()).unwrap();

    set_config(&path, "provider", &replacement.to_string()).unwrap();
    let shown = show_config(&path).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&shown).unwrap(), expected);
    assert_eq!(
        ProductConfig::from_json(&shown).unwrap().credential_env(),
        Some("CODEPURSUIT_PROVIDER_TOKEN")
    );
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o640
    );
    let before_unset = fs::read(&path).unwrap();
    assert!(matches!(
        unset_config(&path, "provider"),
        Err(ConfigFileError::UnknownKey { .. })
    ));
    assert_eq!(fs::read(&path).unwrap(), before_unset);
}

#[test]
fn group_set_replaces_mcp_servers_and_accepts_empty_array_or_null() {
    let directory = TestDirectory::new();
    let path = directory.path().join("config.json");
    let mut expected = config();
    expected["mcp_servers"] = json!([{"id": "project", "command": ["mcp-server"]}]);
    expected["response_language"] = json!("zh");
    write_config(&path, &expected);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    show_config(&path).unwrap();

    for replacement in [
        json!([{
            "id": "project",
            "transport": "streamable_http",
            "url": "https://mcp.invalid/mcp",
            "credential_env": "CODEPURSUIT_MCP_TOKEN",
            "egress_expires_at_unix_ms": 100
        }]),
        json!([]),
        Value::Null,
    ] {
        expected["mcp_servers"] = replacement.clone();
        ProductConfig::from_json(&expected.to_string()).unwrap();
        set_config(&path, "mcp_servers", &replacement.to_string()).unwrap();
        let shown = show_config(&path).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&shown).unwrap(), expected);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }
}

#[test]
fn group_set_rejects_invalid_duplicate_and_oversized_candidates_without_publishing() {
    let directory = TestDirectory::new();
    let path = directory.path().join("config.json");
    let mut initial = config();
    initial["mcp_servers"] = json!([{"id": "project", "command": ["mcp-server"]}]);
    write_config(&path, &initial);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    let original = fs::read(&path).unwrap();

    for (key, input, invalid_json) in [
        ("provider", "[]", false),
        ("provider", r#"{"kind":"custom"}"#, false),
        (
            "provider",
            r#"{"anthropic_thinking":{"type":"adaptive","type":"enabled"}}"#,
            true,
        ),
        ("provider", "{", true),
        ("mcp_servers", "{}", false),
        (
            "mcp_servers",
            r#"[{"id":"remote","transport":"streamable_http","url":"https://mcp.invalid/mcp"}]"#,
            false,
        ),
        (
            "mcp_servers",
            r#"[{"id":"project","id":"other","command":["mcp-server"]}]"#,
            true,
        ),
    ] {
        let error = set_config(&path, key, input).unwrap_err();
        if invalid_json {
            assert!(
                matches!(error, ConfigFileError::InvalidValue { .. }),
                "{key}: {error:?}"
            );
        } else {
            assert!(
                matches!(error, ConfigFileError::InvalidConfiguration(_)),
                "{key}: {error:?}"
            );
        }
        assert_eq!(fs::read(&path).unwrap(), original);
    }

    const LIMIT: usize = 128 * 1024;
    for key in ["provider", "mcp_servers"] {
        let mut candidate = initial.clone();
        if key == "provider" {
            candidate["provider"]["model"] = json!("");
        } else {
            candidate["mcp_servers"][0]["id"] = json!("");
        }
        let empty_size = serde_json::to_vec_pretty(&candidate).unwrap().len() + 1;
        let padding = "x".repeat(LIMIT - empty_size + 1);
        if key == "provider" {
            candidate["provider"]["model"] = json!(padding);
        } else {
            candidate["mcp_servers"][0]["id"] = json!(padding);
        }
        let argument = candidate[key].to_string();
        assert!(argument.len() < LIMIT);
        assert_eq!(
            serde_json::to_vec_pretty(&candidate).unwrap().len() + 1,
            LIMIT + 1
        );
        assert!(matches!(
            set_config(&path, key, &argument),
            Err(ConfigFileError::TooLarge)
        ));
        assert_eq!(fs::read(&path).unwrap(), original);
    }
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o640
    );
}

#[test]
fn tui_notifications_are_an_optional_default_off_config_boolean() {
    let directory = TestDirectory::new();
    let path = directory.path().join("config.json");
    write_config(&path, &config());

    let loaded = ProductConfig::from_json(&show_config(&path).unwrap()).unwrap();
    assert!(!loaded.tui_notifications());

    set_config(&path, "tui_notifications", "true").unwrap();
    assert!(
        ProductConfig::from_json(&show_config(&path).unwrap())
            .unwrap()
            .tui_notifications()
    );

    let before_invalid_value = fs::read(&path).unwrap();
    assert!(matches!(
        set_config(&path, "tui_notifications", "enabled"),
        Err(ConfigFileError::InvalidValue { .. })
    ));
    assert_eq!(fs::read(&path).unwrap(), before_invalid_value);

    unset_config(&path, "tui_notifications").unwrap();
    assert!(
        !ProductConfig::from_json(&show_config(&path).unwrap())
            .unwrap()
            .tui_notifications()
    );
}

#[test]
fn optional_toolchain_paths_can_be_set_and_removed_without_changing_other_config() {
    let directory = TestDirectory::new();
    let path = directory.path().join("config.json");
    let mut initial = config();
    initial["process_toolchains"] = Value::Null;
    write_config(&path, &initial);
    set_config(&path, "process_toolchains.rust", "/opt/rust/1.90").unwrap();
    set_config(&path, "process_toolchains.node", "/opt/node/22").unwrap();
    set_config(
        &path,
        "process_toolchains.cargo_registry",
        "/opt/cargo-registry",
    )
    .unwrap();
    let before = fs::read(&path).unwrap();
    assert!(matches!(
        set_config(&path, "process_toolchains.node", "relative/node"),
        Err(ConfigFileError::InvalidConfiguration(_)),
    ));
    assert_eq!(fs::read(&path).unwrap(), before);
    unset_config(&path, "process_toolchains.rust").unwrap();
    let updated: Value = serde_json::from_str(&show_config(&path).unwrap()).unwrap();
    assert_eq!(updated["process_toolchains"]["node"], "/opt/node/22");
    assert!(updated["process_toolchains"].get("rust").is_none());
    unset_config(&path, "process_toolchains").unwrap();
    let updated: Value = serde_json::from_str(&show_config(&path).unwrap()).unwrap();
    assert_eq!(updated, config());
}

#[test]
fn deepseek_reasoning_effort_can_be_changed_and_unset() {
    let directory = TestDirectory::new();
    let path = directory.path().join("config.json");
    let mut initial = config();
    initial["provider"]["kind"] = json!("deepseek");
    initial["provider"]["model"] = json!("deepseek-v4-flash");
    write_config(&path, &initial);

    set_config(&path, "provider.reasoning_effort", "high").unwrap();
    let updated: Value = serde_json::from_str(&show_config(&path).unwrap()).unwrap();
    assert_eq!(updated["provider"]["reasoning_effort"], "high");

    set_config(&path, "provider.reasoning_effort", "low").unwrap();
    let updated: Value = serde_json::from_str(&show_config(&path).unwrap()).unwrap();
    assert_eq!(updated["provider"]["reasoning_effort"], "low");

    set_config(&path, "provider.reasoning_effort", "none").unwrap();
    let updated: Value = serde_json::from_str(&show_config(&path).unwrap()).unwrap();
    assert_eq!(updated["provider"]["reasoning_effort"], "none");

    unset_config(&path, "provider.reasoning_effort").unwrap();
    let updated: Value = serde_json::from_str(&show_config(&path).unwrap()).unwrap();
    assert!(updated["provider"].get("reasoning_effort").is_none());
}

#[test]
fn anthropic_reasoning_effort_preserves_an_exact_unconfirmed_token() {
    let directory = TestDirectory::new();
    let path = directory.path().join("config.json");
    let mut initial = config();
    initial["provider"]["kind"] = json!("anthropic");
    initial["provider"]["model"] = json!("claude-fixture");
    write_config(&path, &initial);

    set_config(&path, "provider.reasoning_effort", "future-level").unwrap();
    let updated: Value = serde_json::from_str(&show_config(&path).unwrap()).unwrap();
    assert_eq!(updated["provider"]["reasoning_effort"], "future-level");

    unset_config(&path, "provider.reasoning_effort").unwrap();
    let updated: Value = serde_json::from_str(&show_config(&path).unwrap()).unwrap();
    assert!(updated["provider"].get("reasoning_effort").is_none());
}

#[test]
fn reasoning_effort_rejects_invalid_values_and_unsupported_providers_atomically() {
    let directory = TestDirectory::new();
    let path = directory.path().join("config.json");
    let mut deepseek = config();
    deepseek["provider"]["kind"] = json!("deepseek");
    deepseek["provider"]["model"] = json!("deepseek-v4-flash");
    write_config(&path, &deepseek);

    let before_invalid = fs::read(&path).unwrap();
    assert!(matches!(
        set_config(&path, "provider.reasoning_effort", "not a token"),
        Err(ConfigFileError::InvalidConfiguration(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), before_invalid);

    let mut unsupported = config();
    unsupported["provider"]["kind"] = json!("custom");
    write_config(&path, &unsupported);
    let before_unsupported_set = fs::read(&path).unwrap();
    assert!(matches!(
        set_config(&path, "provider.reasoning_effort", "high"),
        Err(ConfigFileError::InvalidConfiguration(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), before_unsupported_set);
}

#[test]
fn anthropic_thinking_is_a_complete_atomic_object_with_real_cap_validation() {
    let directory = TestDirectory::new();
    let path = directory.path().join("config.json");
    let mut initial = config();
    initial["provider"]["kind"] = json!("anthropic");
    initial["provider"]["model"] = json!("claude-fixture");
    write_config(&path, &initial);

    set_config(
        &path,
        "provider.anthropic_thinking",
        r#"{"type":"enabled","budget_tokens":2048}"#,
    )
    .unwrap();
    let updated: Value = serde_json::from_str(&show_config(&path).unwrap()).unwrap();
    assert_eq!(
        updated["provider"]["anthropic_thinking"],
        json!({"type":"enabled","budget_tokens":2048})
    );
    let disclosure = ProductConfig::from_json(&updated.to_string())
        .unwrap()
        .invocation_disclosure();
    assert_eq!(
        disclosure.provider.anthropic_thinking.as_deref(),
        Some("enabled 2048")
    );
    let mut expanded = updated.clone();
    expanded["provider"]["max_output_tokens"] = json!(50_000);
    expanded["provider"]["anthropic_thinking"] = json!({"type":"enabled","budget_tokens":40_000});
    ProductConfig::from_json(&expanded.to_string()).unwrap();

    let before_unknown = fs::read(&path).unwrap();
    assert!(matches!(
        set_config(
            &path,
            "provider.anthropic_thinking",
            r#"{"type":"adaptive","budget_tokens":2048}"#,
        ),
        Err(ConfigFileError::InvalidConfiguration(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), before_unknown);

    let before_null = fs::read(&path).unwrap();
    assert!(matches!(
        set_config(
            &path,
            "provider.anthropic_thinking",
            r#"{"type":"adaptive","budget_tokens":null}"#,
        ),
        Err(ConfigFileError::InvalidConfiguration(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), before_null);

    let before_null_object = fs::read(&path).unwrap();
    assert!(matches!(
        set_config(&path, "provider.anthropic_thinking", "null"),
        Err(ConfigFileError::InvalidConfiguration(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), before_null_object);

    let before_cap = fs::read(&path).unwrap();
    assert!(set_config(&path, "provider.max_output_tokens", "2048").is_err());
    assert_eq!(fs::read(&path).unwrap(), before_cap);

    set_config(
        &path,
        "provider.anthropic_thinking",
        r#"{"type":"adaptive"}"#,
    )
    .unwrap();
    unset_config(&path, "provider.anthropic_thinking").unwrap();
    let updated: Value = serde_json::from_str(&show_config(&path).unwrap()).unwrap();
    assert!(updated["provider"].get("anthropic_thinking").is_none());

    let mut non_anthropic = updated;
    non_anthropic["provider"]["kind"] = json!("openai");
    write_config(&path, &non_anthropic);
    let before_non_anthropic = fs::read(&path).unwrap();
    assert!(matches!(
        set_config(
            &path,
            "provider.anthropic_thinking",
            r#"{"type":"adaptive"}"#,
        ),
        Err(ConfigFileError::InvalidConfiguration(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), before_non_anthropic);
}

#[test]
fn gemini_thinking_is_an_exact_atomic_object_with_omission_and_signed_budget() {
    let directory = TestDirectory::new();
    let path = directory.path().join("config.json");
    let mut initial = config();
    initial["provider"]["kind"] = json!("gemini");
    initial["provider"]["model"] = json!("gemini-fixture");
    write_config(&path, &initial);

    set_config(
        &path,
        "provider.gemini_thinking",
        r#"{"level":"future_level"}"#,
    )
    .unwrap();
    let updated: Value = serde_json::from_str(&show_config(&path).unwrap()).unwrap();
    assert_eq!(
        updated["provider"]["gemini_thinking"],
        json!({"level":"future_level"})
    );
    assert_eq!(
        ProductConfig::from_json(&updated.to_string())
            .unwrap()
            .invocation_disclosure()
            .provider
            .gemini_thinking
            .as_deref(),
        Some("level future_level (support unconfirmed)")
    );

    set_config(&path, "provider.gemini_thinking", r#"{"budget_tokens":0}"#).unwrap();
    let updated: Value = serde_json::from_str(&show_config(&path).unwrap()).unwrap();
    assert_eq!(
        updated["provider"]["gemini_thinking"],
        json!({"budget_tokens": 0})
    );
    assert_eq!(
        ProductConfig::from_json(&updated.to_string())
            .unwrap()
            .invocation_disclosure()
            .provider
            .gemini_thinking
            .as_deref(),
        Some("budget 0 (support unconfirmed)")
    );

    set_config(&path, "provider.gemini_thinking", r#"{"budget_tokens":-1}"#).unwrap();
    let before_invalid = fs::read(&path).unwrap();
    for value in [
        r#"{}"#,
        r#"{"level":"a","budget_tokens":1}"#,
        r#"{"level":null,"budget_tokens":1}"#,
        r#"{"level":null}"#,
        r#"{"budget_tokens":-2}"#,
        r#"{"level":"bad token"}"#,
        r#"{"level":"future_level","unexpected":true}"#,
    ] {
        assert!(matches!(
            set_config(&path, "provider.gemini_thinking", value),
            Err(ConfigFileError::InvalidConfiguration(_))
        ));
        assert_eq!(fs::read(&path).unwrap(), before_invalid);
    }

    set_config(&path, "provider.gemini_thinking", "null").unwrap_err();
    assert_eq!(fs::read(&path).unwrap(), before_invalid);
    unset_config(&path, "provider.gemini_thinking").unwrap();
    let updated: Value = serde_json::from_str(&show_config(&path).unwrap()).unwrap();
    assert!(updated["provider"].get("gemini_thinking").is_none());

    let mut non_gemini = updated;
    non_gemini["provider"]["kind"] = json!("openai");
    write_config(&path, &non_gemini);
    let before_non_gemini = fs::read(&path).unwrap();
    assert!(matches!(
        set_config(
            &path,
            "provider.gemini_thinking",
            r#"{"level":"future_level"}"#,
        ),
        Err(ConfigFileError::InvalidConfiguration(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), before_non_gemini);
}

#[test]
fn set_and_unset_validate_before_one_atomic_replacement() {
    let directory = TestDirectory::new();
    let path = directory.path().join("config.json");
    write_config(&path, &config());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();

    set_config(&path, "provider.model", "new-model").unwrap();
    set_config(&path, "provider.max_output_tokens", "48000").unwrap();
    set_config(&path, "egress.expires_at_unix_ms", "42").unwrap();
    set_config(&path, "response_language", "zh").unwrap();
    unset_config(&path, "provider.account_profile").unwrap();
    set_config(
        &path,
        "external_approval_env",
        "CODEPURSUIT_EXTERNAL_APPROVAL",
    )
    .unwrap();
    set_config(&path, "approval_policy", "interactive").unwrap();
    set_config(
        &path,
        "external_approval_env",
        "CODEPURSUIT_EXTERNAL_APPROVAL",
    )
    .unwrap();
    unset_config(&path, "external_approval_env").unwrap();

    let updated = fs::read_to_string(&path).unwrap();
    ProductConfig::from_json(&updated).unwrap();
    let updated: Value = serde_json::from_str(&updated).unwrap();
    assert_eq!(updated["provider"]["model"], "new-model");
    assert_eq!(updated["provider"]["max_output_tokens"], 48000);
    assert_eq!(updated["egress"]["expires_at_unix_ms"], 42);
    assert_eq!(updated["response_language"], "zh");
    assert!(updated["provider"].get("account_profile").is_none());
    assert_eq!(updated["approval_policy"], "deny");
    assert!(updated.get("external_approval_env").is_none());
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);

    let before_rejected_edit = fs::read(&path).unwrap();
    assert!(set_config(&path, "provider.max_output_tokens", "0").is_err());
    assert_eq!(fs::read(&path).unwrap(), before_rejected_edit);
    assert!(matches!(
        set_config(&path, "approval_policy", "external"),
        Err(ConfigFileError::InvalidConfiguration(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), before_rejected_edit);
    assert!(matches!(
        set_config(&path, "provider.origin", "https://elsewhere.invalid"),
        Err(ConfigFileError::UnknownKey { .. })
    ));
    assert!(matches!(
        set_config(&path, "response_language", "xx"),
        Err(ConfigFileError::InvalidConfiguration(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), before_rejected_edit);
    assert!(matches!(
        unset_config(&path, "provider.model"),
        Err(ConfigFileError::RequiredKey { .. })
    ));
    assert!(matches!(
        unset_config(&path, "provider.origin"),
        Err(ConfigFileError::UnknownKey { .. })
    ));
    assert_eq!(fs::read(&path).unwrap(), before_rejected_edit);
    unset_config(&path, "provider.max_output_tokens").unwrap();
    unset_config(&path, "response_language").unwrap();
    let reset: Value = serde_json::from_str(&show_config(&path).unwrap()).unwrap();
    assert!(reset["provider"].get("max_output_tokens").is_none());
    assert!(reset.get("response_language").is_none());
}
