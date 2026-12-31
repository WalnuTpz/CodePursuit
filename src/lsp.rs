use codepursuit_core::{
    FinalizedToolCall, RuntimePortError, RuntimePortErrorKind, ToolIntent, WorkspaceRelativePathV1,
};
use codepursuit_extensions::{
    LSP_OUTPUT_MAX_BYTES, LspDocument, LspEffectExecutor, LspPosition, LspQuery, LspQueryKind,
    LspReadiness, LspServer, WorkspaceTrust,
};
use codepursuit_platform::{ManagedWorkspace, ProcessCancellation, ProcessSandboxLevel};
use codepursuit_protocol::{EffectId, ToolCallId};
use codepursuit_providers::ProviderToolDefinition;
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const LSP_TIMEOUT: Duration = Duration::from_secs(30);

struct LoadedServer {
    server: Arc<LspServer>,
    language_id: String,
    startup_status: Option<String>,
    executor: Arc<Mutex<LspEffectExecutor>>,
}

pub(crate) struct LspRegistry {
    workspace: Arc<ManagedWorkspace>,
    servers: BTreeMap<String, LoadedServer>,
    bindings: BTreeMap<String, (String, LspQueryKind)>,
    loading_issues: Vec<(String, String)>,
    parents: Vec<crate::product::ServiceParent>,
}

impl LspRegistry {
    pub(crate) fn load(
        workspace: Arc<ManagedWorkspace>,
        servers: impl IntoIterator<Item = (String, Vec<String>, String, LspReadiness)>,
        cancellation: ProcessCancellation,
        deadline: Instant,
        mut loading: impl FnMut(&str),
    ) -> Self {
        let mut registry = Self::empty(workspace);
        for (id, command, language_id, readiness) in servers {
            if cancellation.is_cancelled() {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                registry
                    .loading_issues
                    .push((id, "not started: LSP startup deadline elapsed".to_owned()));
                continue;
            }
            loading(&id);
            let server = Arc::new(
                LspServer::new(
                    id.clone(),
                    command,
                    ProcessSandboxLevel::Strong,
                    LSP_TIMEOUT,
                    LSP_OUTPUT_MAX_BYTES,
                )
                .expect("product validates configured LSP commands and fixed execution limits")
                .with_readiness(readiness),
            );
            let mut executor = LspEffectExecutor::new(
                registry.workspace.clone(),
                server.clone(),
                WorkspaceTrust::Trusted,
            );
            executor.set_cancellation(cancellation.clone());
            let capabilities = match executor.initialize(remaining) {
                Ok(capabilities) => capabilities,
                Err(error) => {
                    let detail = match executor.startup_status() {
                        Some(status) => format!("{error}; startup status: {status}"),
                        None => error.to_string(),
                    };
                    registry
                        .loading_issues
                        .push((id, crate::mcp::concise_issue(&detail)));
                    continue;
                }
            };
            let startup_status = executor.startup_status().map(str::to_owned);
            for (enabled, kind) in [
                (capabilities.definition, LspQueryKind::Definition),
                (capabilities.references, LspQueryKind::References),
                (capabilities.hover, LspQueryKind::Hover),
                (capabilities.diagnostics, LspQueryKind::Diagnostics),
                (capabilities.wait_diagnostics, LspQueryKind::WaitDiagnostics),
                (capabilities.rename, LspQueryKind::Rename),
            ] {
                if enabled {
                    registry
                        .bindings
                        .insert(format!("lsp.{id}.{}", query_name(kind)), (id.clone(), kind));
                }
            }
            registry.servers.insert(
                id,
                LoadedServer {
                    server,
                    language_id,
                    startup_status,
                    executor: Arc::new(Mutex::new(executor)),
                },
            );
        }
        registry
    }

    fn empty(workspace: Arc<ManagedWorkspace>) -> Self {
        Self {
            workspace,
            servers: BTreeMap::new(),
            bindings: BTreeMap::new(),
            loading_issues: Vec::new(),
            parents: Vec::new(),
        }
    }

    pub(crate) fn started(
        workspace: Arc<ManagedWorkspace>,
        id: String,
        result: Result<(Self, crate::product::ServiceParent), String>,
    ) -> Self {
        match result {
            Ok((mut registry, parent)) => {
                if !registry.servers.is_empty() {
                    registry.parents.push(parent);
                }
                registry
            }
            Err(detail) => {
                let mut registry = Self::empty(workspace);
                registry.loading_issues.push((id, detail));
                registry
            }
        }
    }

    pub(crate) fn merge(mut self, other: Self) -> Self {
        self.parents.extend(other.parents);
        self.servers.extend(other.servers);
        self.bindings.extend(other.bindings);
        self.loading_issues.extend(other.loading_issues);
        self
    }

    pub(crate) fn plan(
        &self,
        call: &FinalizedToolCall,
    ) -> Option<Result<ToolIntent, RuntimePortError>> {
        let (id, kind) = self.bindings.get(call.name())?;
        Some(
            self.plan_query(
                call.arguments(),
                call.tool_call_id(),
                &self.servers[id],
                *kind,
            )
            .map_err(|detail| {
                RuntimePortError::with_kind(RuntimePortErrorKind::ToolPlanningRejected, detail)
            }),
        )
    }

    fn plan_query(
        &self,
        arguments: &str,
        tool_call_id: &ToolCallId,
        server: &LoadedServer,
        kind: LspQueryKind,
    ) -> Result<ToolIntent, String> {
        let arguments: LspArguments =
            serde_json::from_str(arguments).map_err(|error| error.to_string())?;
        let path =
            WorkspaceRelativePathV1::new(arguments.path).map_err(|error| error.to_string())?;
        let document = LspDocument::capture(&self.workspace, path, &server.language_id, 1)
            .map_err(|error| error.to_string())?;
        let position = match (
            kind,
            arguments.line,
            arguments.character,
            arguments.read_version.as_deref(),
        ) {
            (LspQueryKind::Diagnostics | LspQueryKind::WaitDiagnostics, None, None, None) => None,
            (
                LspQueryKind::Definition
                | LspQueryKind::References
                | LspQueryKind::Hover
                | LspQueryKind::Rename,
                Some(line),
                Some(character),
                Some(read_version),
            ) => {
                if document.read_version() != read_version {
                    return Err("read_version does not match the current file; reread it with workspace.read and confirm the UTF-16 position".to_owned());
                }
                Some(LspPosition::new(line, character))
            }
            _ => {
                return Err(
                    "definition, references, hover and rename require line, character and read_version. Diagnostic tools take only path."
                        .to_owned(),
                );
            }
        };
        if kind != LspQueryKind::Rename && arguments.new_name.is_some() {
            return Err("Only rename accepts new_name".to_owned());
        }
        let query = match kind {
            LspQueryKind::WaitDiagnostics => LspQuery::wait_diagnostics(document),
            LspQueryKind::Rename => LspQuery::rename(
                document,
                position.expect("position required above"),
                arguments.new_name.ok_or("rename requires new_name")?,
            ),
            LspQueryKind::Diagnostics => LspQuery::diagnostics(document),
            LspQueryKind::Definition => {
                LspQuery::definition(document, position.expect("position required above"))
            }
            LspQueryKind::References => {
                LspQuery::references(document, position.expect("position required above"))
            }
            LspQueryKind::Hover => {
                LspQuery::hover(document, position.expect("position required above"))
            }
        };
        let effect_id = EffectId::new(format!("lsp-effect:{}", tool_call_id.as_str()))
            .map_err(|error| error.to_string())?;
        server
            .server
            .plan(
                &self.workspace,
                WorkspaceTrust::Trusted,
                tool_call_id.clone(),
                effect_id,
                &query,
            )
            .map_err(|error| error.to_string())
    }

    pub(crate) fn authorizes(&self, intent: &ToolIntent) -> bool {
        self.servers
            .get(intent.principal().id())
            .is_some_and(|server| {
                self.bindings.values().any(|(id, kind)| {
                    id == intent.principal().id()
                        && intent.normalized_operation() == format!("lsp.{}.v1", query_name(*kind))
                }) && server
                    .server
                    .validate_intent(&self.workspace, WorkspaceTrust::Trusted, intent)
                    .is_ok()
            })
    }

    pub(crate) fn executor_for(&self, id: &str) -> Option<Arc<Mutex<LspEffectExecutor>>> {
        self.servers.get(id).map(|server| server.executor.clone())
    }

    pub(crate) fn provider_tools(&self) -> Vec<ProviderToolDefinition> {
        self.bindings.iter().map(|(name, (_, kind))| {
            let mut schema = json!({"type":"object", "additionalProperties":false, "properties":{"path":{"type":"string", "description":"Workspace-relative UTF-8 source file"}}, "required":["path"]});
            if !matches!(kind, LspQueryKind::Diagnostics | LspQueryKind::WaitDiagnostics) {
                schema["properties"]["line"] = json!({"type":"integer","minimum":0,"maximum":u32::MAX,"description":"Zero-based line"});
                schema["properties"]["character"] = json!({"type":"integer","minimum":0,"maximum":u32::MAX,"description":"Zero-based UTF-16 code-unit offset at a character boundary, not UTF-8 bytes"});
                schema["properties"]["read_version"] = json!({"type":"string","description":"read_version from workspace.read of the file used to determine the position"});
                schema["required"] = json!(["path", "line", "character", "read_version"]);
            }
            let description = match kind {
                LspQueryKind::WaitDiagnostics => "Open a saved file read-only and wait up to 3 seconds for this version's diagnostics. The server may publish nothing. If unavailable, run the project check. Recheck after edits and formatting.".to_owned(),
                LspQueryKind::Diagnostics => "Pull read-only diagnostics for the current saved file. Recheck after edits and formatting. Results identify the observed file version and use zero-based UTF-16 positions.".to_owned(),
                LspQueryKind::Rename => {
                    schema["properties"]["new_name"] = json!({"type":"string","minLength":1,"description":"Proposed symbol name"});
                    schema["required"] = json!(["path", "line", "character", "read_version", "new_name"]);
                    "Preview a symbol rename at a workspace.read position. No files change. Read each affected file to confirm the proposed UTF-16 ranges before making managed edits in Build. Recheck diagnostics and project checks after formatting.".to_owned()
                }
                _ => format!("Read-only language-server {} for a saved Workspace file. Read the queried file with workspace.read to obtain its read_version and determine the zero-based line and UTF-16 character position. If the file changes, reread it and confirm the position. The result identifies the queried file version; locations in other files are language-server observations. The file must fit the LSP message limit. No edits are applied.", query_name(*kind)),
            };
            ProviderToolDefinition::new(name, description, schema).expect("fixed LSP schema and validated configured IDs")
        }).collect()
    }

    pub(crate) fn loading_issues(&self) -> Vec<String> {
        self.loading_issues
            .iter()
            .map(|(id, detail)| format!("LSP server {id:?} could not load: {detail}"))
            .collect()
    }

    pub(crate) fn loading_context(&self) -> Option<String> {
        (!self.loading_issues.is_empty()).then(|| format!("Configured LSP servers unavailable for this Session: {}. Their tools are not available.", self.loading_issues.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>().join(", ")))
    }

    pub(crate) fn status(&self) -> Vec<String> {
        let mut lines = vec![
            "Language servers · read-only Workspace · network denied".to_owned(),
            "Capabilities discovered at Session open; this list does not probe live connections."
                .to_owned(),
            "Positions use zero-based lines and UTF-16 characters. Rename previews never edit files."
                .to_owned(),
        ];
        for (id, server) in &self.servers {
            let names = self
                .bindings
                .iter()
                .filter(|(_, (server_id, _))| server_id == id)
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>();
            lines.push(format!(
                "{id} ({}): {} available tools",
                server.language_id,
                names.len()
            ));
            if names.iter().any(|name| name.ends_with(".wait_diagnostics")) {
                lines.push("  Can wait up to 3 seconds for versioned diagnostics. The server may publish nothing.".to_owned());
            }
            if let Some(status) = &server.startup_status {
                lines.push(format!("  startup status: {status}"));
            }
            lines.extend(names.into_iter().map(|name| format!("  {name}")));
        }
        lines.extend(self.loading_issues());
        lines
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LspArguments {
    path: String,
    line: Option<u32>,
    character: Option<u32>,
    read_version: Option<String>,
    new_name: Option<String>,
}

fn query_name(kind: LspQueryKind) -> &'static str {
    match kind {
        LspQueryKind::Diagnostics => "diagnostics",
        LspQueryKind::WaitDiagnostics => "wait_diagnostics",
        LspQueryKind::Rename => "rename",
        LspQueryKind::Definition => "definition",
        LspQueryKind::References => "references",
        LspQueryKind::Hover => "hover",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_protocol::WorkspaceId;

    #[test]
    fn catalog_requires_source_version_only_for_position_queries() {
        let root = tempfile::tempdir().unwrap();
        let workspace = Arc::new(
            ManagedWorkspace::open(root.path(), WorkspaceId::new("lsp-catalog-test").unwrap())
                .unwrap(),
        );
        let server = Arc::new(
            LspServer::new(
                "python",
                vec!["python3".to_owned()],
                ProcessSandboxLevel::Strong,
                LSP_TIMEOUT,
                LSP_OUTPUT_MAX_BYTES,
            )
            .unwrap(),
        );
        let executor = LspEffectExecutor::new(
            Arc::clone(&workspace),
            Arc::clone(&server),
            WorkspaceTrust::Trusted,
        );
        let bindings = [
            LspQueryKind::Definition,
            LspQueryKind::References,
            LspQueryKind::Hover,
            LspQueryKind::Diagnostics,
            LspQueryKind::Rename,
        ]
        .into_iter()
        .map(|kind| {
            (
                format!("lsp.python.{}", query_name(kind)),
                ("python".to_owned(), kind),
            )
        })
        .collect();
        let registry = LspRegistry {
            workspace,
            servers: BTreeMap::from([(
                "python".to_owned(),
                LoadedServer {
                    server,
                    language_id: "python".to_owned(),
                    startup_status: None,
                    executor: Arc::new(Mutex::new(executor)),
                },
            )]),
            bindings,
            loading_issues: Vec::new(),
            parents: Vec::new(),
        };

        let tools = registry.provider_tools();
        assert_eq!(tools.len(), 5);
        for tool in tools {
            let schema = tool.input_schema();
            assert_eq!(schema["additionalProperties"], false);
            if tool.name().ends_with(".diagnostics") {
                assert_eq!(schema["required"], json!(["path"]));
                assert_eq!(schema["properties"].as_object().unwrap().len(), 1);
            } else if tool.name().ends_with(".rename") {
                assert_eq!(
                    schema["required"],
                    json!(["path", "line", "character", "read_version", "new_name"])
                );
            } else {
                assert_eq!(
                    schema["required"],
                    json!(["path", "line", "character", "read_version"])
                );
                assert_eq!(schema["properties"]["read_version"]["type"], "string");
            }
        }

        let file = root.path().join("main.py");
        std::fs::write(&file, "a😀b\n").unwrap();
        let document = LspDocument::capture(
            &registry.workspace,
            WorkspaceRelativePathV1::new("main.py".to_owned()).unwrap(),
            "python",
            1,
        )
        .unwrap();
        let version = document.read_version().to_owned();
        let call_id = ToolCallId::new("lsp-hover-call").unwrap();
        let plan = |arguments: serde_json::Value| {
            registry.plan_query(
                &arguments.to_string(),
                &call_id,
                &registry.servers["python"],
                LspQueryKind::Hover,
            )
        };
        let at = |character| json!({"path":"main.py", "line":0, "character":character, "read_version":version});
        let rename = |name: &str| {
            let mut args = at(3);
            args["new_name"] = json!(name);
            registry.plan_query(
                &args.to_string(),
                &call_id,
                &registry.servers["python"],
                LspQueryKind::Rename,
            )
        };
        assert!(rename(" ").is_err());
        let preview = rename("pear").unwrap();
        assert!(registry.authorizes(&preview));
        assert_eq!(preview.normalized_operation(), "lsp.rename.v1");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(preview.normalized_arguments()).unwrap()["new_name"],
            "pear"
        );
        for character in [1, 3] {
            let intent = plan(at(character)).unwrap();
            assert_eq!(intent.normalized_operation(), "lsp.hover.v1");
            let arguments: serde_json::Value =
                serde_json::from_str(intent.normalized_arguments()).unwrap();
            assert_eq!(arguments["query"], "hover");
            assert_eq!(arguments["document"]["read_version"], version);
            assert_eq!(
                arguments["position"],
                json!({"line":0, "character":character})
            );
            assert!(registry.authorizes(&intent));
        }
        assert!(plan(at(2)).unwrap_err().contains("UTF-16 surrogate pair"));
        assert!(
            plan(json!({"path":"main.py", "line":0, "character":1}))
                .unwrap_err()
                .contains("read_version")
        );
        std::fs::write(&file, "changed\n").unwrap();
        assert!(plan(at(1)).unwrap_err().contains("read_version"));
    }

    #[test]
    fn startup_timeout_displays_the_observed_server_status() {
        const SERVER: &str = r#"
import json
import sys

def read():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            raise EOFError()
        if line == b'\r\n':
            break
        name, value = line.decode('ascii').split(':', 1)
        headers[name.lower()] = value.strip()
    return json.loads(sys.stdin.buffer.read(int(headers['content-length'])))

def send(message):
    body = json.dumps(message).encode()
    sys.stdout.buffer.write(f'Content-Length: {len(body)}\r\n\r\n'.encode() + body)
    sys.stdout.buffer.flush()

initialize = read()
assert initialize['method'] == 'initialize'
assert initialize['params']['capabilities']['experimental']['serverStatusNotification'] is True
send({'jsonrpc':'2.0', 'id':initialize['id'], 'result':{'capabilities':{'definitionProvider':True}}})
assert read()['method'] == 'initialized'
send({'jsonrpc':'2.0', 'method':'experimental/serverStatus',
      'params':{'health':'error', 'quiescent':False, 'message':'metadata unavailable'}})
read()
"#;
        let root = tempfile::tempdir().unwrap();
        let workspace = Arc::new(
            ManagedWorkspace::open(root.path(), WorkspaceId::new("lsp-status-test").unwrap())
                .unwrap(),
        );
        let registry = LspRegistry::load(
            workspace,
            [(
                "status-test".to_owned(),
                vec![
                    "python3".to_owned(),
                    "-u".to_owned(),
                    "-c".to_owned(),
                    SERVER.to_owned(),
                ],
                "rust".to_owned(),
                LspReadiness::ServerStatus,
            )],
            ProcessCancellation::default(),
            Instant::now() + Duration::from_secs(5),
            |_| {},
        );
        let issues = registry.loading_issues();
        if issues
            .iter()
            .any(|issue| issue.contains("Strong bubblewrap enforcement is unavailable"))
            && std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none()
        {
            eprintln!("SKIP: Strong bubblewrap enforcement is unavailable");
            return;
        }
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(issues[0].contains("timed out"), "{issues:?}");
        assert!(
            issues[0].contains("startup status: health: error, message: metadata unavailable"),
            "{issues:?}"
        );
        assert!(registry.provider_tools().is_empty());
        assert!(registry.status().iter().any(|line| line == &issues[0]));
    }
}
