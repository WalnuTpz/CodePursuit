mod write;

use crate::{ProductConfig, ProductError};
use serde::Deserialize;
use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use std::error::Error;
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use write::Version;

const MAX_CONFIG_BYTES: usize = 128 * 1024;

pub fn create_config(path: impl AsRef<Path>, text: &str) -> Result<(), ConfigFileError> {
    if text.len() > MAX_CONFIG_BYTES {
        return Err(ConfigFileError::TooLarge);
    }
    ProductConfig::from_json(text).map_err(ConfigFileError::InvalidConfiguration)?;
    let path = path.as_ref();
    crate::data_directory::create_parent(path).map_err(ConfigFileError::Io)?;
    write::publish(path, None, text.as_bytes()).map_err(ConfigFileError::Io)
}

pub fn show_config(path: impl AsRef<Path>) -> Result<String, ConfigFileError> {
    let (value, _) = read_validated(path.as_ref())?;
    let mut rendered = serde_json::to_string_pretty(&value)
        .expect("a parsed product configuration is serializable");
    rendered.push('\n');
    Ok(rendered)
}

pub(crate) fn load_product_config(
    path: impl AsRef<Path>,
) -> Result<ProductConfig, ConfigFileError> {
    let (_, config) = read_validated(path.as_ref())?;
    Ok(config)
}

pub fn set_config(path: impl AsRef<Path>, key: &str, value: &str) -> Result<(), ConfigFileError> {
    let path = path.as_ref();
    let (mut document, original) = read_editable(path)?;
    let disable_external_approval = key == "approval_policy" && value != "external";
    let value = match key {
        "session_id"
        | "provider.model"
        | "provider.api_surface"
        | "provider.account_profile"
        | "provider.credential_env"
        | "provider.reasoning_effort"
        | "provider.service_tier"
        | "provider.anthropic_speed"
        | "provider.anthropic_prompt_cache"
        | "response_language"
        | "builtin_policy"
        | "approval_policy"
        | "external_approval_env"
        | "instruction_policy"
        | "process_toolchains.rust"
        | "process_toolchains.node"
        | "process_toolchains.cargo_registry" => Value::String(value.to_owned()),
        "tui_notifications" => {
            Value::Bool(
                value
                    .parse::<bool>()
                    .map_err(|_| ConfigFileError::InvalidValue {
                        key: key.to_owned(),
                    })?,
            )
        }
        "provider"
        | "mcp_servers"
        | "instruction_exclusions"
        | "provider.anthropic_thinking"
        | "provider.gemini_thinking" => {
            parse_unique_json(value).map_err(|_| ConfigFileError::InvalidValue {
                key: key.to_owned(),
            })?
        }
        "egress.expires_at_unix_ms" | "provider.max_output_tokens" => Value::from(
            value
                .parse::<u64>()
                .map_err(|_| ConfigFileError::InvalidValue {
                    key: key.to_owned(),
                })?,
        ),
        _ => {
            return Err(ConfigFileError::UnknownKey {
                key: key.to_owned(),
            });
        }
    };
    set_value(&mut document, key, value)?;
    if key == "external_approval_env" {
        document.insert(
            "approval_policy".to_owned(),
            Value::String("external".to_owned()),
        );
    } else if disable_external_approval {
        document.remove("external_approval_env");
    }
    persist_validated(path, &original, &document)
}

pub fn unset_config(path: impl AsRef<Path>, key: &str) -> Result<(), ConfigFileError> {
    let path = path.as_ref();
    let (mut document, original) = read_editable(path)?;
    match key {
        "process_toolchains" => {
            document.remove("process_toolchains");
        }
        "process_toolchains.rust"
        | "process_toolchains.node"
        | "process_toolchains.cargo_registry" => match document.get_mut("process_toolchains") {
            None | Some(Value::Null) => {}
            Some(Value::Object(paths)) => {
                paths.remove(
                    key.strip_prefix("process_toolchains.")
                        .expect("matched toolchain key"),
                );
                if paths.is_empty() {
                    document.remove("process_toolchains");
                }
            }
            Some(_) => return Err(expected_object("process_toolchains")),
        },
        "provider.account_profile"
        | "provider.api_surface"
        | "provider.max_output_tokens"
        | "provider.reasoning_effort"
        | "provider.service_tier"
        | "provider.anthropic_speed"
        | "provider.anthropic_thinking"
        | "provider.anthropic_prompt_cache"
        | "provider.gemini_thinking"
        | "provider.credential_env" => {
            object_mut(&mut document, "provider")?
                .remove(key.strip_prefix("provider.").expect("matched provider key"));
        }
        "response_language" => {
            document.remove("response_language");
        }
        "tui_notifications" => {
            document.remove("tui_notifications");
        }
        "instruction_exclusions" => {
            document.remove("instruction_exclusions");
        }
        "external_approval_env" => {
            document.remove("external_approval_env");
            document.insert(
                "approval_policy".to_owned(),
                Value::String("deny".to_owned()),
            );
        }
        "session_id"
        | "provider.model"
        | "builtin_policy"
        | "approval_policy"
        | "instruction_policy"
        | "egress.expires_at_unix_ms" => {
            return Err(ConfigFileError::RequiredKey {
                key: key.to_owned(),
            });
        }
        _ => {
            return Err(ConfigFileError::UnknownKey {
                key: key.to_owned(),
            });
        }
    }
    persist_validated(path, &original, &document)
}

fn read_config_text(path: &Path) -> Result<String, ConfigFileError> {
    let file = File::open(path).map_err(ConfigFileError::Io)?;
    let mut bytes = Vec::with_capacity(MAX_CONFIG_BYTES + 1);
    file.take((MAX_CONFIG_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(ConfigFileError::Io)?;
    if bytes.len() > MAX_CONFIG_BYTES {
        return Err(ConfigFileError::TooLarge);
    }
    String::from_utf8(bytes).map_err(|_| ConfigFileError::InvalidUtf8)
}

fn read_validated(path: &Path) -> Result<(Value, ProductConfig), ConfigFileError> {
    let text = read_config_text(path)?;
    let config = ProductConfig::from_json(&text).map_err(ConfigFileError::InvalidConfiguration)?;
    let value = serde_json::from_str(&text)
        .expect("ProductConfig accepted the same JSON document that is being edited");
    Ok((value, config))
}

fn read_editable(path: &Path) -> Result<(Map<String, Value>, Version), ConfigFileError> {
    let original = Version::read(path).map_err(ConfigFileError::Io)?;
    if original.bytes.len() > MAX_CONFIG_BYTES {
        return Err(ConfigFileError::TooLarge);
    }
    let text = std::str::from_utf8(&original.bytes).map_err(|_| ConfigFileError::InvalidUtf8)?;
    match parse_unique_json(text).map_err(editing_json_error)? {
        Value::Object(document) => Ok((document, original)),
        _ => Err(expected_object("root")),
    }
}

fn parse_unique_json(text: &str) -> Result<Value, serde_json::Error> {
    let mut deserializer = serde_json::Deserializer::from_str(text);
    let UniqueJson(value) = UniqueJson::deserialize(&mut deserializer)?;
    deserializer.end()?;
    Ok(value)
}

fn editing_json_error(error: serde_json::Error) -> ConfigFileError {
    let reason = match error.classify() {
        serde_json::error::Category::Eof => "incomplete JSON document",
        serde_json::error::Category::Syntax => "invalid JSON syntax",
        serde_json::error::Category::Data
            if error.to_string().starts_with("duplicate JSON object key") =>
        {
            "duplicate JSON object key"
        }
        serde_json::error::Category::Data => "invalid JSON data",
        serde_json::error::Category::Io => "configuration input could not be read",
    };
    ConfigFileError::InvalidConfiguration(ProductError::InvalidJson {
        line: error.line(),
        column: error.column(),
        field: None,
        reason,
    })
}

struct UniqueJson(Value);

impl<'de> Deserialize<'de> for UniqueJson {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(UniqueJsonVisitor)
    }
}

struct UniqueJsonVisitor;

impl<'de> Visitor<'de> for UniqueJsonVisitor {
    type Value = UniqueJson;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value without duplicate object keys")
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(UniqueJson(Value::Null))
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(UniqueJson(Value::Bool(value)))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(UniqueJson(Value::from(value)))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(UniqueJson(Value::from(value)))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        serde_json::Number::from_f64(value)
            .map(|number| UniqueJson(Value::Number(number)))
            .ok_or_else(|| E::custom("invalid JSON number"))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        Ok(UniqueJson(Value::String(value.to_owned())))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(UniqueJson(Value::String(value)))
    }

    fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut values = Vec::new();
        while let Some(UniqueJson(value)) = sequence.next_element()? {
            values.push(value);
        }
        Ok(UniqueJson(Value::Array(values)))
    }

    fn visit_map<A>(self, mut object: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut values = Map::new();
        while let Some(key) = object.next_key::<String>()? {
            if values.contains_key(&key) {
                return Err(de::Error::custom("duplicate JSON object key"));
            }
            let UniqueJson(value) = object.next_value()?;
            values.insert(key, value);
        }
        Ok(UniqueJson(Value::Object(values)))
    }
}

fn set_value(
    document: &mut Map<String, Value>,
    key: &str,
    value: Value,
) -> Result<(), ConfigFileError> {
    match key {
        "process_toolchains.rust"
        | "process_toolchains.node"
        | "process_toolchains.cargo_registry" => {
            let field = key
                .strip_prefix("process_toolchains.")
                .expect("matched toolchain key");
            let paths = document
                .entry("process_toolchains".to_owned())
                .or_insert(Value::Null);
            if paths.is_null() {
                *paths = Value::Object(Map::new());
            }
            paths
                .as_object_mut()
                .ok_or_else(|| expected_object("process_toolchains"))?
                .insert(field.to_owned(), value);
        }
        "provider.model"
        | "provider.api_surface"
        | "provider.account_profile"
        | "provider.credential_env"
        | "provider.max_output_tokens"
        | "provider.reasoning_effort"
        | "provider.service_tier"
        | "provider.anthropic_speed"
        | "provider.anthropic_thinking"
        | "provider.anthropic_prompt_cache"
        | "provider.gemini_thinking" => {
            let field = key.strip_prefix("provider.").expect("matched provider key");
            object_mut(document, "provider")?.insert(field.to_owned(), value);
        }
        "egress.expires_at_unix_ms" => {
            object_mut(document, "egress")?.insert("expires_at_unix_ms".to_owned(), value);
        }
        _ => {
            document.insert(key.to_owned(), value);
        }
    }
    Ok(())
}

fn expected_object(field: &'static str) -> ConfigFileError {
    ConfigFileError::InvalidConfiguration(ProductError::InvalidConfigurationField {
        field: field.to_owned(),
        reason: "must be a JSON object",
    })
}

fn object_mut<'a>(
    document: &'a mut Map<String, Value>,
    key: &'static str,
) -> Result<&'a mut Map<String, Value>, ConfigFileError> {
    document
        .get_mut(key)
        .and_then(Value::as_object_mut)
        .ok_or_else(|| expected_object(key))
}

fn persist_validated(
    path: &Path,
    original: &Version,
    document: &Map<String, Value>,
) -> Result<(), ConfigFileError> {
    let mut bytes = serde_json::to_vec_pretty(document)
        .expect("a parsed product configuration is serializable");
    bytes.push(b'\n');
    if bytes.len() > MAX_CONFIG_BYTES {
        return Err(ConfigFileError::TooLarge);
    }
    let text = std::str::from_utf8(&bytes).expect("JSON serialization produces UTF-8");
    ProductConfig::from_json(text).map_err(ConfigFileError::InvalidConfiguration)?;

    write::publish(path, Some(original), &bytes).map_err(ConfigFileError::Io)
}

#[derive(Debug)]
pub enum ConfigFileError {
    Io(io::Error),
    InvalidUtf8,
    TooLarge,
    InvalidConfiguration(ProductError),
    UnknownKey { key: String },
    RequiredKey { key: String },
    InvalidValue { key: String },
}

impl fmt::Display for ConfigFileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "config file I/O failed: {error}"),
            Self::InvalidUtf8 => formatter.write_str("config file is not UTF-8"),
            Self::TooLarge => formatter.write_str("config exceeds the 128 KiB limit"),
            Self::InvalidConfiguration(error) => write!(formatter, "{error}"),
            Self::UnknownKey { key } => write!(formatter, "config key {key} is not supported"),
            Self::RequiredKey { key } => write!(formatter, "config key {key} cannot be unset"),
            Self::InvalidValue { key } => write!(formatter, "config value for {key} is invalid"),
        }
    }
}

impl Error for ConfigFileError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::InvalidConfiguration(error) => Some(error),
            Self::InvalidUtf8
            | Self::TooLarge
            | Self::UnknownKey { .. }
            | Self::RequiredKey { .. }
            | Self::InvalidValue { .. } => None,
        }
    }
}
