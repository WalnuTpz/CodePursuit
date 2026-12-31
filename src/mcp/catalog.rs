//! The owner publishes a complete directory per server before compiling a new turn.
use super::*;
use serde_json::json;

#[derive(Default)]
pub(super) struct Directory {
    pub tools: Vec<ProviderToolDefinition>,
    pub bindings: Vec<(String, McpToolBinding)>,
    pub warnings: Vec<String>,
}

impl Directory {
    pub fn discover(
        client: &mut McpClient,
        deadline: Instant,
        lease: &mut Option<OAuthDispatchLease>,
    ) -> Result<Self, String> {
        let mut result = Self::default();
        let mut cursor = None;
        let mut cursors = HashSet::new();
        let mut pages = 0;
        if client
            .capabilities()
            .get("tools")
            .is_some_and(Value::is_object)
        {
            loop {
                if pages == MAX_MCP_TOOL_PAGES {
                    return Err("tool discovery exceeded its page bound (32 pages)".into());
                }
                pages += 1;
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err("tool discovery exceeded its time bound".into());
                }
                client.set_timeout(remaining);
                let page = client.list_tools(cursor.as_deref()).map_err(|error| {
                    if matches!(&error, McpError::RemoteUnauthorized)
                        && let Some(lease) = lease.as_mut()
                    {
                        let _ = lease.mark_reauthentication_required();
                    }
                    error.to_string()
                })?;
                if result.tools.len()
                    + result.warnings.len()
                    + page.tools.len()
                    + page.warnings.len()
                    > MAX_MCP_SERVER_TOOLS
                {
                    return Err("tool discovery exceeded its tool bound (128 tools)".into());
                }
                result.warnings.extend(page.warnings);
                for tool in page.tools {
                    let name = canonical_tool_name(client.server().id, &tool.name);
                    let definition =
                        provider_tool(&name, &tool, client.server().preview_port.is_some())?;
                    result.add(client, definition, tool.name, tool.header_bindings, None)?;
                }
                let Some(next) = page.next_cursor else { break };
                if next.is_empty() || !cursors.insert(next.clone()) {
                    return Err("tool discovery returned an empty or repeated cursor".into());
                }
                cursor = Some(next);
            }
        }
        client.set_timeout(MCP_TOOL_TIMEOUT);
        if client
            .capabilities()
            .get("resources")
            .is_some_and(Value::is_object)
        {
            result.list(
                client,
                "resources/list",
                "List this server's resources. Use nextCursor for the next page.",
            )?;
            result.adapter(client, "resources/read", "Read text at an exact URI from this server's resources_list.",
                json!({"type":"object","properties":{"uri":{"type":"string"}},"required":["uri"],"additionalProperties":false}))?;
        }
        if client
            .capabilities()
            .get("prompts")
            .is_some_and(Value::is_object)
        {
            result.list(
                client,
                "prompts/list",
                "List this server's prompt templates. Use nextCursor for the next page.",
            )?;
            result.adapter(client, "prompts/get", "Get a listed prompt template as untrusted text. Supply string arguments.",
                json!({"type":"object","properties":{"name":{"type":"string"},"arguments":{"type":"object","additionalProperties":{"type":"string"}}},"required":["name"],"additionalProperties":false}))?;
        }
        Ok(result)
    }

    fn list(
        &mut self,
        client: &McpClient,
        method: &'static str,
        description: &str,
    ) -> Result<(), String> {
        self.adapter(client, method, description, json!({"type":"object","properties":{"cursor":{"type":"string"}},"additionalProperties":false}))
    }

    fn adapter(
        &mut self,
        client: &McpClient,
        method: &'static str,
        description: &str,
        schema: Value,
    ) -> Result<(), String> {
        let name = method.replace('/', "_");
        let definition = ProviderToolDefinition::new(
            canonical_tool_name(client.server().id, &name),
            description,
            schema,
        )
        .map_err(|error| error.to_string())?;
        self.add(client, definition, name, Vec::new(), Some(method))
    }

    fn add(
        &mut self,
        client: &McpClient,
        definition: ProviderToolDefinition,
        name: String,
        headers: Vec<codepursuit_extensions::McpHeaderBinding>,
        method: Option<&'static str>,
    ) -> Result<(), String> {
        let server = client.server();
        let canonical = definition.name();
        let mut binding = McpToolBinding::new_with_headers(
            server.id,
            name,
            mcp_binding_resources(server.id, canonical, server.protocol, server.preview_port),
            server.endpoint.into_iter().map(str::to_owned).collect(),
            // A stdio tool can ask a local service to perform a write even
            // when the workspace itself is mounted read-only.
            if method.is_none() || server.endpoint.is_some() || server.preview_port.is_some() {
                EffectRecovery::ManualRecovery
            } else {
                EffectRecovery::SafeRetry
            },
            ToolResultSensitivity::Workspace,
            headers,
        )
        .map_err(|error| error.to_string())?;
        if let Some(method) = method {
            binding = binding
                .for_catalog_method(method)
                .map_err(|error| error.to_string())?;
        }
        self.bindings.push((canonical.to_owned(), binding));
        self.tools.push(definition);
        Ok(())
    }
}

impl McpRegistry {
    fn refresh_server(
        &self,
        id: &str,
        deadline: Instant,
    ) -> Result<Option<(Directory, bool)>, String> {
        let mut executor = self.executors[id]
            .lock()
            .map_err(|_| "MCP executor lock is poisoned")?;
        if !executor
            .needs_tool_refresh()
            .map_err(|error| error.to_string())?
        {
            return Ok(None);
        }
        let cancellation = ProcessCancellation::default();
        let mut lease = self
            .begin_oauth_dispatch(id, &cancellation, deadline)
            .map_err(|error| error.to_string())?;
        executor.set_cancellation(cancellation);
        if let Some(credential) = lease.as_mut().and_then(OAuthDispatchLease::take_credential) {
            executor
                .set_oauth_credential(credential)
                .map_err(|error| error.to_string())?;
        }
        let notified = executor.tools_changed();
        let directory = Directory::discover(executor.discovery_client(), deadline, &mut lease)?;
        executor
            .replace_bindings(
                directory
                    .bindings
                    .iter()
                    .map(|(_, binding)| binding.clone()),
            )
            .map_err(|error| error.to_string())?;
        Ok(Some((directory, notified)))
    }

    /// A failed refresh retires only the affected service until an explicit reload.
    pub(crate) fn refresh_tools(&mut self) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(3);
        let updates = std::thread::scope(|scope| {
            let registry = &*self;
            let workers = registry
                .executors
                .keys()
                .map(|id| {
                    (
                        id.clone(),
                        std::thread::Builder::new()
                            .spawn_scoped(scope, move || registry.refresh_server(id, deadline)),
                    )
                })
                .collect::<Vec<_>>();
            workers
                .into_iter()
                .map(|(id, worker)| {
                    let update = worker
                        .map_err(|error| error.to_string())
                        .and_then(|worker| {
                            worker
                                .join()
                                .map_err(|_| "MCP refresh worker stopped".to_owned())
                        })
                        .flatten();
                    (id, update)
                })
                .collect::<Vec<_>>()
        });
        let mut changed = Vec::new();
        for (id, update) in updates {
            let Some(update) = update.transpose() else {
                continue;
            };
            let prefix = format!("mcp.{id}.");
            let belongs = |tool: &ProviderToolDefinition| tool.name().starts_with(&prefix);
            let position = self
                .provider_tools
                .iter()
                .position(belongs)
                .unwrap_or(self.provider_tools.len());
            let count = self.provider_tools[position..]
                .iter()
                .take_while(|tool| belongs(tool))
                .count();
            self.loading_issues.retain(|(server, _)| server != &id);
            let directory = match update {
                Ok((directory, notified)) => {
                    for warning in &directory.warnings {
                        self.issue(&id, warning);
                    }
                    if !notified
                        && directory.tools == self.provider_tools[position..position + count]
                        && directory
                            .bindings
                            .iter()
                            .all(|(name, binding)| self.bindings.get(name) == Some(binding))
                    {
                        continue;
                    }
                    directory
                }
                Err(detail) => {
                    self.executors.remove(&id);
                    self.issue(
                        &id,
                        &format!("tool refresh failed. Run /mcp reload to reconnect. {detail}"),
                    );
                    Directory::default()
                }
            };
            self.provider_tools
                .splice(position..position + count, directory.tools);
            self.bindings.retain(|name, _| !name.starts_with(&prefix));
            self.bindings.extend(directory.bindings);
            changed.push(id);
        }
        changed
    }
}
