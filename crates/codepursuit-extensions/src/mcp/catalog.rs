//! A catalog belongs to one connection. Cursors and entries never cross servers.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
pub(super) struct Catalog {
    pub capabilities: Map<String, Value>,
    pub tools_changed: bool,
    resources: Listed,
    prompts: Listed,
}

impl Catalog {
    pub fn notice(&mut self, method: &str) {
        match method {
            "notifications/tools/list_changed" => self.tools_changed = true,
            "notifications/resources/list_changed" => self.resources = Listed::default(),
            "notifications/prompts/list_changed" => self.prompts = Listed::default(),
            _ => {}
        }
    }
}

#[derive(Default)]
struct Listed {
    // The argument map is empty for resources. For prompts each flag marks
    // whether the server requires that argument on this connection.
    entries: BTreeMap<String, BTreeMap<String, bool>>,
    cursors: BTreeSet<String>,
    next: Option<String>,
    pending: bool,
}

impl Listed {
    fn start_page(&mut self, params: &Map<String, Value>) -> Result<(), McpError> {
        if params.is_empty() {
            *self = Self::default();
        } else if params.len() != 1
            || self.next.is_none()
            || params.get("cursor").and_then(Value::as_str) != self.next.as_deref()
        {
            return Err(McpError::InvalidIntent(
                "use the next cursor from this server and list".into(),
            ));
        }
        self.next = None;
        self.pending = true;
        Ok(())
    }

    fn finish_page(
        &mut self,
        result: &Map<String, Value>,
        field: &'static str,
        key: &'static str,
    ) -> Result<(), McpError> {
        if !std::mem::take(&mut self.pending) {
            return Err(McpError::InvalidResponse(
                "catalog changed while listing. Start from the first page",
            ));
        }
        let entries = array(result, field)?;
        let next = optional_string(result.get("nextCursor"), "nextCursor")?;
        if next
            .as_ref()
            .is_some_and(|c| c.is_empty() || self.cursors.contains(c))
        {
            return Err(McpError::InvalidResponse(
                "catalog returned an empty or repeated cursor",
            ));
        }
        if self.entries.len() + entries.len() > 128 || (self.cursors.len() >= 31 && next.is_some())
        {
            return Err(McpError::InvalidResponse(
                "catalog exceeds 128 entries or 32 pages",
            ));
        }
        let mut page = BTreeMap::new();
        for entry in entries {
            let name = required_string(entry.get(key), key)?;
            let mut arguments = BTreeMap::new();
            if field == "prompts"
                && let Some(args) = entry.get("arguments")
            {
                for arg in args
                    .as_array()
                    .ok_or(McpError::InvalidResponse("prompt arguments"))?
                {
                    let arg_name = required_string(arg.get("name"), "prompt argument name")?;
                    let required = match arg.get("required") {
                        None => false,
                        Some(Value::Bool(value)) => *value,
                        _ => {
                            return Err(McpError::InvalidResponse("prompt argument required flag"));
                        }
                    };
                    if arguments.insert(arg_name, required).is_some() {
                        return Err(McpError::InvalidResponse("duplicate prompt argument"));
                    }
                }
            }
            if self.entries.contains_key(&name) || page.insert(name, arguments).is_some() {
                return Err(McpError::InvalidResponse("duplicate catalog entry"));
            }
        }
        if let Some(cursor) = &next {
            self.cursors.insert(cursor.clone());
        }
        self.next = next;
        self.entries.extend(page);
        Ok(())
    }

    fn check(&self, params: &Map<String, Value>, key: &str) -> Result<(), McpError> {
        let Some(declared) = params
            .get(key)
            .and_then(Value::as_str)
            .and_then(|name| self.entries.get(name))
        else {
            return Err(McpError::InvalidIntent(format!(
                "list this server's catalog first and use a listed {key}"
            )));
        };
        let supplied = params.get("arguments").and_then(Value::as_object);
        if supplied.is_some_and(|args| args.keys().any(|name| !declared.contains_key(name)))
            || declared.iter().any(|(name, required)| {
                *required && !supplied.is_some_and(|args| args.contains_key(name))
            })
        {
            return Err(McpError::InvalidIntent(
                "use only listed prompt arguments and include all required arguments".into(),
            ));
        }
        Ok(())
    }
}

// MCP metadata can include values intended only for the client. Select
// public fields down to the individual prompt argument and text block.
fn text_fields(item: &Value, keys: &[&str]) -> Value {
    let mut data = Map::new();
    for key in keys {
        if let Some(value) = item.get(key).and_then(Value::as_str) {
            data.insert((*key).to_owned(), Value::String(value.to_owned()));
        }
    }
    Value::Object(data)
}

fn public_entry(field: &str, item: &Value) -> Value {
    match field {
        "resources" => text_fields(item, &["uri", "name", "title", "description", "mimeType"]),
        "contents" => text_fields(item, &["uri", "mimeType", "text"]),
        "messages" => {
            json!({"role":item["role"], "content":{"type":"text","text":item["content"]["text"]}})
        }
        "prompts" => {
            let mut prompt = text_fields(item, &["name", "title", "description"]);
            if let Some(args) = item.get("arguments").and_then(Value::as_array) {
                prompt["arguments"] = Value::Array(
                    args.iter()
                        .map(|arg| {
                            let mut entry = text_fields(arg, &["name", "title", "description"]);
                            if let Some(required) = arg.get("required").and_then(Value::as_bool) {
                                entry["required"] = Value::Bool(required);
                            }
                            entry
                        })
                        .collect(),
                );
            }
            prompt
        }
        _ => unreachable!("only known catalog fields are projected"),
    }
}

fn array<'a>(result: &'a Map<String, Value>, field: &'static str) -> Result<&'a [Value], McpError> {
    result
        .get(field)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or(McpError::InvalidResponse(field))
}

impl McpToolBinding {
    /// Reserve a local adapter name and include its native method in the approved scope.
    pub fn for_catalog_method(mut self, method: &'static str) -> Result<Self, McpError> {
        if !matches!(
            method,
            "resources/list" | "resources/read" | "prompts/list" | "prompts/get"
        ) || self.tool_name != method.replace('/', "_")
            || !self.header_bindings.is_empty()
        {
            return Err(McpError::InvalidConfiguration(
                "invalid catalog method binding",
            ));
        }
        self.method = method;
        self.resources.push(format!("mcp-method:{method}"));
        Ok(self)
    }

    pub fn is_catalog_method(&self) -> bool {
        self.method != "tools/call"
    }
}

impl McpClient {
    // A stdio notification can follow the preceding terminal response in the
    // same read. ProcessSession buffers partial lines across bounded reads.
    pub(super) fn drain_notifications(&mut self) -> Result<(), McpError> {
        let Some(process) = self.process.as_mut() else {
            return Ok(());
        };
        let cancel = ProcessCancellation::default();
        let start = Instant::now();
        loop {
            if start.elapsed() >= Duration::from_millis(100) {
                return Err(McpError::InvalidResponse(
                    "MCP notification backlog exceeded its time bound",
                ));
            }
            let line =
                match process.read_line(MCP_STDIO_CAPTURE_BYTES, Duration::from_millis(1), &cancel)
                {
                    Ok(line) => line,
                    Err(ProcessExecutionError::SessionTerminated(ProcessTermination::TimedOut)) => {
                        return Ok(());
                    }
                    Err(error) => return Err(error.into()),
                };
            let message: Value =
                serde_json::from_slice(&line).map_err(|error| McpError::Json(error.to_string()))?;
            if message.get("id").is_some() {
                return Err(McpError::InvalidResponse(
                    "unsolicited response between MCP requests",
                ));
            }
            let method = required_string(message.get("method"), "notification method")?;
            parse_rpc_response(message, "")?;
            self.catalog.notice(&method);
        }
    }

    pub fn capabilities(&self) -> &Map<String, Value> {
        &self.catalog.capabilities
    }

    pub fn server(&self) -> McpServerIdentityView<'_> {
        self.identity.view()
    }

    pub(super) fn catalog_request(
        &mut self,
        method: &'static str,
        arguments: Value,
        digest: &IntentDigest,
        sensitivity: ToolResultSensitivity,
    ) -> Result<(EffectOutcome, ToolResult, Option<SelectedMcpResult>), McpError> {
        let Value::Object(params) = arguments else {
            return Err(McpError::InvalidArguments);
        };
        match method {
            "resources/list" => self.catalog.resources.start_page(&params)?,
            "prompts/list" => self.catalog.prompts.start_page(&params)?,
            "resources/read" if params.len() == 1 => {
                self.catalog.resources.check(&params, "uri")?
            }
            "prompts/get"
                if params
                    .keys()
                    .all(|key| matches!(key.as_str(), "name" | "arguments"))
                    && params.get("arguments").is_none_or(|args| {
                        args.as_object()
                            .is_some_and(|map| map.values().all(Value::is_string))
                    }) =>
            {
                self.catalog.prompts.check(&params, "name")?
            }
            _ => {
                return Err(McpError::InvalidIntent(
                    "invalid resource or prompt parameters".into(),
                ));
            }
        }
        let response = self.request(method, params.clone(), Some(digest.clone()), &[])?;
        let version = self.identity.protocol_version();
        let parsed = (|| {
            let result = complete_result(response.result, version)?;
            let field = match method {
                "resources/list" => {
                    self.catalog
                        .resources
                        .finish_page(&result, "resources", "uri")?;
                    "resources"
                }
                "prompts/list" => {
                    self.catalog
                        .prompts
                        .finish_page(&result, "prompts", "name")?;
                    "prompts"
                }
                "resources/read" => {
                    let contents = array(&result, "contents")?;
                    if contents.is_empty()
                        || contents.iter().any(|item| {
                            item.get("uri") != params.get("uri")
                                || !item.get("text").is_some_and(Value::is_string)
                                || item.get("blob").is_some()
                        })
                    {
                        return Err(McpError::InvalidResponse(
                            "expected text for the requested resource URI",
                        ));
                    }
                    "contents"
                }
                "prompts/get" => {
                    let messages = array(&result, "messages")?;
                    if messages.iter().any(|item| {
                        !matches!(item["role"].as_str(), Some("user" | "assistant"))
                            || item["content"]["type"] != "text"
                            || !item["content"]["text"].is_string()
                    }) {
                        return Err(McpError::InvalidResponse("expected text prompt messages"));
                    }
                    "messages"
                }
                _ => unreachable!("catalog method already checked"),
            };
            // Keep even user/assistant prompt messages inside one untrusted tool result.
            let entries = array(&result, field)?
                .iter()
                .map(|item| public_entry(field, item))
                .collect::<Vec<_>>();
            let mut data = json!({"server": self.identity.id, "method": method, (field): entries});
            if method.ends_with("/list") {
                if let Some(cursor) = result.get("nextCursor") {
                    data["nextCursor"] = cursor.clone();
                }
            } else if method == "prompts/get" {
                data["name"] = params["name"].clone();
            }
            parse_call_result(
                json!({"resultType":"complete", "structuredContent":data}),
                version,
                sensitivity,
            )
        })();
        match parsed {
            Err(error) if self.identity.is_remote() => Err(remote_tool_result_error(error)),
            Err(_) if self.identity.preview_port().is_some() => {
                Err(McpError::PreviewOutcomeUnknown)
            }
            result => result,
        }
    }
}
