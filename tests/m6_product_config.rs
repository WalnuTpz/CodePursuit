use codepursuit::{Product, ProductConfig, ProductError};
use serde_json::{Value, json};

fn config(extra: &str, kind: &str, credential_env: &str) -> String {
    format!(
        r#"{{
            "schema_version": 2,
            "database_path": "/tmp/codepursuit-missing-credential.db",
            "workspace_root": "/tmp/codepursuit-missing-credential-workspace",
            "session_id": "product-config-session",
            "workspace_id": "product-config-workspace",
            "provider": {{
                "kind": "{kind}",
                "origin": "https://provider.invalid",
                "base_path": "/v1",
                "destination_fingerprint": "provider-destination-v1",
                "account_profile": "product-profile",
                "api_revision": "2026-08-24",
                "model": "product-model",
                "transport_options_fingerprint": "transport-v1",
                "credential_env": "{credential_env}"
            }},
            "builtin_policy": "read_only",
            "approval_policy": "deny",
            "instruction_policy": "agents",
            "egress": {{
                "expires_at_unix_ms": 18446744073709551615
            }}{extra}
        }}"#
    )
}

fn config_error(result: Result<ProductConfig, ProductError>) -> ProductError {
    match result {
        Err(error) => error,
        Ok(_) => panic!("configuration unexpectedly succeeded"),
    }
}

fn local_chat_config() -> Value {
    let mut document: Value =
        serde_json::from_str(&config("", "custom", "UNUSED_LOCAL_CREDENTIAL_NAME")).unwrap();
    document["provider"]["origin"] = json!("http://127.0.0.1:11434");
    document["provider"]["api_surface"] = json!("chat_completions");
    document["provider"]
        .as_object_mut()
        .unwrap()
        .remove("credential_env");
    document
}

fn product_error(result: Result<Product, ProductError>) -> ProductError {
    match result {
        Err(error) => error,
        Ok(_) => panic!("product unexpectedly opened"),
    }
}

#[test]
fn strict_config_rejects_unknown_fields_and_unsupported_provider() {
    assert_eq!(
        config_error(ProductConfig::from_json(&config(
            r#", "future": true"#,
            "openai",
            "CODEPURSUIT_UNUSED_CREDENTIAL"
        )))
        .code(),
        "product.invalid_json"
    );
    assert_eq!(
        config_error(ProductConfig::from_json(&config(
            "",
            "future-provider",
            "CODEPURSUIT_UNUSED_CREDENTIAL"
        )))
        .code(),
        "product.unsupported_provider"
    );
}

#[test]
fn openai_responses_accepts_explicit_service_tier() {
    let mut document: Value =
        serde_json::from_str(&config("", "openai", "CODEPURSUIT_UNUSED_CREDENTIAL")).unwrap();
    document["provider"]["api_surface"] = json!("responses");
    document["provider"]["service_tier"] = json!("priority");
    ProductConfig::from_json(&document.to_string()).unwrap();
}

#[test]
fn openai_responses_accepts_all_service_tiers() {
    let mut document: Value =
        serde_json::from_str(&config("", "openai", "CODEPURSUIT_UNUSED_CREDENTIAL")).unwrap();
    for tier in [
        "auto",
        "default",
        "flex",
        "scale",
        "priority",
        "fast",
        "ultrafast",
    ] {
        document["provider"]["service_tier"] = json!(tier);
        let parsed = ProductConfig::from_json(&document.to_string()).unwrap();
        assert_eq!(parsed.service_tier().unwrap().as_str(), tier);
    }
    document["provider"]
        .as_object_mut()
        .unwrap()
        .remove("service_tier");
    let parsed = ProductConfig::from_json(&document.to_string()).unwrap();
    assert!(parsed.service_tier().is_none());
}

#[test]
fn service_tier_rejects_invalid_values_and_other_provider_surfaces() {
    let mut document: Value =
        serde_json::from_str(&config("", "openai", "CODEPURSUIT_UNUSED_CREDENTIAL")).unwrap();
    for invalid in [
        json!(null),
        json!(7),
        json!(""),
        json!("Priority"),
        json!("future"),
    ] {
        document["provider"]["service_tier"] = invalid;
        let error = config_error(ProductConfig::from_json(&document.to_string()));
        assert_eq!(error.code(), "product.invalid_configuration");
        assert!(error.to_string().contains("provider.service_tier"));
    }
    document["provider"]["service_tier"] = json!("future_Tier-9");
    let error = config_error(ProductConfig::from_json(&document.to_string()));
    assert!(error.to_string().contains("ultrafast"));
    assert!(!error.to_string().contains("future_Tier-9"));

    for kind in ["anthropic", "gemini", "deepseek", "custom"] {
        document["provider"]["kind"] = json!(kind);
        document["provider"]["service_tier"] = json!("priority");
        let error = config_error(ProductConfig::from_json(&document.to_string()));
        assert!(error.to_string().contains("provider.service_tier"));
    }
    document["provider"]["kind"] = json!("deepseek");
    document["provider"]["api_surface"] = json!("responses");
    let error = config_error(ProductConfig::from_json(&document.to_string()));
    assert!(error.to_string().contains("provider.service_tier"));
}

#[test]
fn anthropic_messages_speed_accepts_current_values_and_rejects_other_surfaces() {
    let mut document: Value =
        serde_json::from_str(&config("", "anthropic", "CODEPURSUIT_UNUSED_CREDENTIAL")).unwrap();
    for (value, expected) in [
        (json!(null), None),
        (json!("standard"), Some("standard")),
        (json!("fast"), Some("fast")),
    ] {
        document["provider"]["anthropic_speed"] = value;
        let configured = ProductConfig::from_json(&document.to_string()).unwrap();
        assert_eq!(
            configured.anthropic_speed().map(|speed| speed.as_str()),
            expected
        );
        assert_eq!(
            configured
                .invocation_disclosure()
                .provider
                .anthropic_speed
                .as_deref(),
            expected
        );
    }
    document["provider"]
        .as_object_mut()
        .unwrap()
        .remove("anthropic_speed");
    assert!(
        ProductConfig::from_json(&document.to_string())
            .unwrap()
            .anthropic_speed()
            .is_none()
    );
    for invalid in [
        json!(7),
        json!(true),
        json!(""),
        json!("Fast"),
        json!("future"),
    ] {
        document["provider"]["anthropic_speed"] = invalid;
        let error = config_error(ProductConfig::from_json(&document.to_string()));
        assert!(error.to_string().contains("provider.anthropic_speed"));
    }
    for kind in ["openai", "gemini", "deepseek", "custom"] {
        document["provider"]["kind"] = json!(kind);
        document["provider"]["anthropic_speed"] = json!("fast");
        let error = config_error(ProductConfig::from_json(&document.to_string()));
        assert!(error.to_string().contains("provider.anthropic_speed"));
        document["provider"]["anthropic_speed"] = json!(null);
        assert!(ProductConfig::from_json(&document.to_string()).is_ok());
    }
}

#[test]
fn invalid_configuration_reports_its_location_without_echoing_values() {
    let syntax = config_error(ProductConfig::from_json("{\n  \"schema_version\": 1,\n}"));
    assert_eq!(syntax.code(), "product.invalid_json");
    assert!(syntax.to_string().contains("line 3, column 1"));

    let wrong_type = config_error(ProductConfig::from_json(
        "{\n  \"schema_version\": \"PRIVATE_VALUE_DO_NOT_PRINT\"\n}",
    ));
    assert!(wrong_type.to_string().contains("line 2, column"));
    assert!(!format!("{wrong_type:?} {wrong_type}").contains("PRIVATE_VALUE_DO_NOT_PRINT"));
}

#[test]
fn invalid_output_limit_and_language_report_safe_field_reasons() {
    const CANARY: &str = "B01_PRIVATE_\"\\\n_DO_NOT_PRINT";
    let cases = [
        ("provider.max_output_tokens", "8192", "product.invalid_json"),
        ("response_language", "xx", "product.invalid_configuration"),
    ];

    for (field, invalid_value, code) in cases {
        let mut document: Value =
            serde_json::from_str(&config("", "openai", "CODEPURSUIT_UNUSED_CREDENTIAL")).unwrap();
        document["database_path"] = json!(format!("/tmp/{CANARY}"));
        match field {
            "provider.max_output_tokens" => {
                document["provider"]["max_output_tokens"] = json!(invalid_value);
            }
            "response_language" => document["response_language"] = json!(invalid_value),
            _ => unreachable!(),
        }

        let error = config_error(ProductConfig::from_json(&document.to_string()));
        assert_eq!(error.code(), code);
        let message = error.to_string();
        let rendered = format!("{error:?} {error}");
        assert!(message.contains(field), "missing field path: {message}");
        assert!(!rendered.contains(invalid_value));
        assert!(!rendered.contains("B01_PRIVATE_"));

        if field == "provider.max_output_tokens" {
            assert!(message.to_ascii_lowercase().contains("integer"));
        } else {
            let words: Vec<_> = message
                .split(|character: char| !character.is_ascii_alphanumeric())
                .collect();
            for allowed in ["auto", "zh", "en", "ja", "ko", "es", "fr", "de", "pt"] {
                assert!(
                    words.contains(&allowed),
                    "missing language choice: {message}"
                );
            }
        }
    }
}

#[test]
fn config_json_diagnostics_redact_dynamic_keys_and_unknown_names() {
    let base = config("", "openai", "CODEPURSUIT_UNUSED_CREDENTIAL");
    let mut document: Value = serde_json::from_str(&base).unwrap();
    document["provider"]["model_limits"] =
        json!({"PRIVATE_MODEL_KEY": {"context_tokens": "PRIVATE_VALUE"}});
    let error = config_error(ProductConfig::from_json(&document.to_string()));
    assert!(matches!(
        &error,
        ProductError::InvalidJson { field: Some(field), .. }
            if field == "provider.model_limits.<key>.context_tokens"
    ));
    assert!(!format!("{error:?} {error}").contains("PRIVATE_"));

    let mut document: Value = serde_json::from_str(&base).unwrap();
    document["reference_directories"] = json!({"response_language": 7});
    let error = config_error(ProductConfig::from_json(&document.to_string()));
    assert!(matches!(
        &error,
        ProductError::InvalidJson { field: Some(field), .. }
            if field == "reference_directories.<key>"
    ));
    assert!(!format!("{error:?} {error}").contains("response_language"));

    let mut document: Value = serde_json::from_str(&base).unwrap();
    document["provider"]["PRIVATE_UNKNOWN_FIELD"] = json!("PRIVATE_VALUE");
    let error = config_error(ProductConfig::from_json(&document.to_string()));
    assert_eq!(error.code(), "product.invalid_json");
    assert!(!format!("{error:?} {error}").contains("PRIVATE_"));

    let mut document: Value = serde_json::from_str(&base).unwrap();
    document["lsp_servers"] = json!([{"id":"server", "command":["lsp"], "language_id":7}]);
    let error = config_error(ProductConfig::from_json(&document.to_string()));
    assert!(matches!(
        error,
        ProductError::InvalidJson { field: Some(field), .. }
            if field == "lsp_servers[0].language_id"
    ));
}

#[test]
fn config_json_diagnostics_locate_missing_duplicate_and_trailing_data() {
    let base = config("", "openai", "CODEPURSUIT_UNUSED_CREDENTIAL");
    let model = "\"model\": \"product-model\",";
    for (document, expected_reason) in [
        (base.replace(model, ""), "missing"),
        (base.replace(model, &format!("{model} {model}")), "repeated"),
    ] {
        let error = config_error(ProductConfig::from_json(&document));
        assert_eq!(error.code(), "product.invalid_json");
        assert!(matches!(
            &error,
            ProductError::InvalidJson { field: Some(field), .. } if field == "provider.model"
        ));
        assert!(error.to_string().contains(expected_reason));
    }

    let error = config_error(ProductConfig::from_json(&format!("{base} {{}}")));
    assert_eq!(error.code(), "product.invalid_json");
    assert!(matches!(
        error,
        ProductError::InvalidJson { field: None, .. }
    ));
}

#[test]
fn anthropic_thinking_type_error_identifies_the_inner_field() {
    let mut document: Value =
        serde_json::from_str(&config("", "anthropic", "CODEPURSUIT_UNUSED_CREDENTIAL")).unwrap();
    document["provider"]["anthropic_thinking"] = json!({"type": 7});
    let error = config_error(ProductConfig::from_json(&document.to_string()));
    assert_eq!(error.code(), "product.invalid_json");
    assert!(matches!(
        error,
        ProductError::InvalidJson {
            field: Some(field),
            reason: "must be a string",
            ..
        } if field == "provider.anthropic_thinking.type"
    ));
}

#[test]
fn native_thinking_diagnostics_preserve_null_and_report_mutual_exclusion() {
    let mut gemini: Value =
        serde_json::from_str(&config("", "gemini", "CODEPURSUIT_UNUSED_CREDENTIAL")).unwrap();
    gemini["provider"]["gemini_thinking"] = json!({"level":"PRIVATE_LEVEL", "budget_tokens":0});
    let error = config_error(ProductConfig::from_json(&gemini.to_string()));
    assert_eq!(error.code(), "product.invalid_configuration");
    assert!(error.to_string().contains("provider.gemini_thinking"));
    assert!(error.to_string().contains("mutually exclusive"));
    assert!(!format!("{error:?} {error}").contains("PRIVATE_LEVEL"));

    for (kind, field) in [
        ("anthropic", "anthropic_thinking"),
        ("gemini", "gemini_thinking"),
    ] {
        let mut document: Value =
            serde_json::from_str(&config("", kind, "CODEPURSUIT_UNUSED_CREDENTIAL")).unwrap();
        document["provider"][field] = Value::Null;
        let error = config_error(ProductConfig::from_json(&document.to_string()));
        assert_eq!(error.code(), "product.invalid_json");
        assert!(error.to_string().contains(&format!("provider.{field}")));
    }
}

#[test]
fn toolchain_config_names_only_explicit_absolute_roots() {
    let json = config(
        r#", "process_toolchains":{"rust":"/opt/rust","node":"/opt/node","cargo_registry":"/opt/cargo-registry"}"#,
        "openai",
        "CODEPURSUIT_UNUSED_CREDENTIAL",
    );
    let configured = ProductConfig::from_json(&json).unwrap();
    assert_eq!(
        configured
            .invocation_disclosure()
            .sandbox
            .read_only_toolchain_roots,
        ["/opt/rust", "/opt/node", "/opt/cargo-registry"].map(std::path::PathBuf::from)
    );
    for extra in [
        r#", "process_toolchains":{"rust":"relative/rust"}"#,
        r#", "process_toolchains":{"node":""}"#,
        r#", "process_toolchains":{"mounts":["/home"]}"#,
    ] {
        assert!(
            ProductConfig::from_json(&config(extra, "openai", "CODEPURSUIT_UNUSED_CREDENTIAL"))
                .is_err()
        );
    }
    let configured = ProductConfig::from_json(&config(
        r#", "process_toolchains":{"rust":"/codepursuit-test-nonexistent-toolchain"}"#,
        "openai",
        "CODEPURSUIT_UNUSED_CREDENTIAL",
    ))
    .unwrap();
    assert_eq!(
        product_error(Product::open_or_create(
            configured,
            Default::default(),
            |_| {}
        ))
        .code(),
        "product.toolchains_unavailable"
    );
}

#[test]
fn full_mode_disclosure_omits_strong_only_read_only_toolchain_roots() {
    let json = config(
        r#", "process_toolchains":{"rust":"/opt/rust","node":"/opt/node","cargo_registry":"/opt/cargo-registry"}"#,
        "openai",
        "CODEPURSUIT_UNUSED_CREDENTIAL",
    )
    .replace("\"approval_policy\": \"deny\"", "\"approval_policy\": \"full\"");
    let configured = ProductConfig::from_json(&json).unwrap();

    assert_eq!(
        configured.invocation_disclosure().sandbox.selected_policy,
        "full_host_guarded"
    );
    assert!(
        configured
            .invocation_disclosure()
            .sandbox
            .read_only_toolchain_roots
            .is_empty()
    );
}

#[test]
fn missing_environment_credential_is_stable_and_redacted() {
    const SECRET_CANARY: &str = "CODEPURSUIT_SECRET_CANARY_MUST_NOT_APPEAR";
    let config = ProductConfig::from_json(&config("", "openai", SECRET_CANARY)).unwrap();
    let error = product_error(Product::open_or_create(config, Default::default(), |_| {}));
    assert_eq!(error.code(), "product.credential_missing");
    assert!(!format!("{error:?} {error}").contains(SECRET_CANARY));
}

#[test]
fn loopback_config_needs_no_credential_and_discloses_null_without_claiming_readiness() {
    let configured = ProductConfig::from_json(&local_chat_config().to_string()).unwrap();
    assert_eq!(configured.credential_env(), None);
    assert!(!configured.credential_required());
    assert!(!configured.credential_present());
    assert!(configured.credential_ready());

    let disclosure = serde_json::to_value(configured.invocation_disclosure()).unwrap();
    assert_eq!(disclosure["schema_version"], 5);
    assert_eq!(disclosure["provider"]["origin"], "http://127.0.0.1:11434");
    assert_eq!(disclosure["provider"]["transport"], "loopback_http");
    assert_eq!(disclosure["provider"]["capability_evidence"], "unknown");
    assert_eq!(disclosure["provider"]["live_verification"], "not_run");
    assert_eq!(
        disclosure["credential"],
        json!({
            "source": "none",
            "environment_variable": null,
            "presence": "not_required",
            "last_validation": "not_run"
        })
    );

    let mut explicit_null = local_chat_config();
    explicit_null["provider"]["credential_env"] = Value::Null;
    assert!(ProductConfig::from_json(&explicit_null.to_string()).is_ok());
}

#[test]
fn endpoint_and_credential_pairing_is_rejected_before_any_credential_lookup() {
    let mut local_with_name = local_chat_config();
    local_with_name["provider"]["credential_env"] = json!("LOCAL_PROVIDER_TOKEN");
    assert!(ProductConfig::from_json(&local_with_name.to_string()).is_err());

    let mut local_with_empty_name = local_chat_config();
    local_with_empty_name["provider"]["credential_env"] = json!("");
    assert!(ProductConfig::from_json(&local_with_empty_name.to_string()).is_err());

    let mut remote_without_name: Value =
        serde_json::from_str(&config("", "openai", "REMOTE_PROVIDER_TOKEN")).unwrap();
    remote_without_name["provider"]
        .as_object_mut()
        .unwrap()
        .remove("credential_env");
    assert!(ProductConfig::from_json(&remote_without_name.to_string()).is_err());

    let mut remote_with_null: Value =
        serde_json::from_str(&config("", "openai", "REMOTE_PROVIDER_TOKEN")).unwrap();
    remote_with_null["provider"]["credential_env"] = Value::Null;
    assert!(ProductConfig::from_json(&remote_with_null.to_string()).is_err());

    let mut old_origin_alias = local_chat_config();
    old_origin_alias["provider"]["tls_origin"] = old_origin_alias["provider"]["origin"].clone();
    assert!(ProductConfig::from_json(&old_origin_alias.to_string()).is_err());
}

#[test]
fn oversized_toolchain_configuration_reports_an_error_instead_of_panicking() {
    let extra = format!(
        ", \"process_toolchains\":{{\"rust\":\"/{}\"}}",
        "r".repeat(70 * 1024)
    );
    let configured =
        ProductConfig::from_json(&config(&extra, "openai", "CODEPURSUIT_UNUSED_CREDENTIAL"))
            .unwrap();
    let error = product_error(Product::open_or_create(
        configured,
        Default::default(),
        |_| {},
    ));
    assert_eq!(error.code(), "product.invalid_configuration");
    assert!(
        error
            .to_string()
            .contains("configuration snapshot is too large")
    );
}
