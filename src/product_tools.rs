use crate::background::BackgroundProcessRegistry;
use crate::coding_child::{
    CODING_CHANGES_OPERATION, CODING_CHECK_READ_OPERATION, CODING_INTEGRATE_OPERATION,
    CODING_OPERATION, CODING_OUTPUT_READ_OPERATION, CODING_RELEASE_OPERATION,
    CODING_STATUS_OPERATION, CODING_STEER_OPERATION, CODING_STOP_OPERATION, CODING_WAIT_OPERATION,
    CodingChildAuthorization, CodingChildBridge, CodingChildRegistry,
};
use crate::hooks::{AFTER_EDIT_FEEDBACK_FAILURE_LIMIT, HookRegistry};
use crate::lsp::LspRegistry;
use crate::mcp::{McpRegistry, concise_issue};
use crate::mcp_auth::McpOAuthError;
use crate::research::{
    RESEARCH_OPERATION, RESEARCH_RESULT_READ_OPERATION, RESEARCH_STATUS_OPERATION,
    RESEARCH_STOP_OPERATION, RESEARCH_WAIT_OPERATION, ResearchRegistry,
};
use crate::tools::{
    BuiltinToolExecutor, BuiltinToolPlanner, GitReadCache, MCP_RESULT_READ_OPERATION,
    SKILL_READ_OPERATION, WEB_FETCH_OPERATION, WEB_READ_OPERATION, WORKSPACE_GLOB_OPERATION,
    WORKSPACE_LIST_OPERATION, WORKSPACE_READ_OPERATION, WORKSPACE_SEARCH_OPERATION,
    skill_read_arguments,
};
use codepursuit_core::{
    BUILTIN_TOOL_PRINCIPAL_ID_V1, EffectCancellationRequest, EffectDispatch, EffectExecutor,
    FinalizedToolCall, GOAL_REPORT_OPERATION, RuntimePortError, RuntimePortErrorKind,
    ToolHandlerReturn, ToolIntent, ToolPlanner, ToolPrincipalKind, TurnState,
};
use codepursuit_extensions::{
    CompleteMcpResult, ExtensionLoadError, LspEffectExecutor, LspError, McpCompletion,
    McpEffectExecutor, McpError,
};
use codepursuit_platform::{
    ManagedWorkspace, ProcessCancellation, ProcessOutputChunk, ProcessTermination,
    ReferenceDirectory,
};
use codepursuit_protocol::{
    EffectId, EffectOutcome, MAX_TOOL_IMAGE_REFERENCES, MAX_TOOL_RESULT_BYTES, ModelAttemptId,
    SessionId, ToolImageReference, ToolResult, ToolResultContent, ToolResultInjectionBoundary,
    ToolResultSensitivity, TurnFailureReason, WorkspaceId,
};
use codepursuit_storage::ToolOutputStore;
use codepursuit_storage::{GoalReportResult, GoalRequestContext, GoalStatus, SessionGoalStore};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

pub(crate) struct ProductToolPlanner<'a> {
    builtin: BuiltinToolPlanner<'a>,
    mcp: Option<&'a McpRegistry>,
    lsp: Option<&'a LspRegistry>,
    research: Option<&'a ResearchRegistry>,
    coding_child: Option<&'a CodingChildRegistry>,
    hooks: Option<&'a HookRegistry>,
    workspace_id: WorkspaceId,
    goal_store: &'a SessionGoalStore,
    session_id: SessionId,
}

impl<'a> ProductToolPlanner<'a> {
    pub(crate) fn new(
        workspace: &'a ManagedWorkspace,
        mcp: Option<&'a McpRegistry>,
        lsp: Option<&'a LspRegistry>,
        research: Option<&'a ResearchRegistry>,
        hooks: Option<&'a HookRegistry>,
        goal_store: &'a SessionGoalStore,
        session_id: SessionId,
    ) -> Self {
        Self {
            builtin: BuiltinToolPlanner::new(workspace),
            mcp,
            lsp,
            research,
            coding_child: None,
            hooks,
            workspace_id: workspace.binding().workspace_id().clone(),
            goal_store,
            session_id,
        }
    }

    pub(crate) fn with_full_access(mut self, full_access: bool) -> Self {
        self.builtin = self.builtin.with_full_access(full_access);
        self
    }

    pub(crate) fn with_isolated_coding_child(mut self, isolated: bool) -> Self {
        self.builtin = self.builtin.with_isolated_coding_child(isolated);
        self
    }

    pub(crate) fn with_references(mut self, references: &'a [ReferenceDirectory]) -> Self {
        self.builtin = self.builtin.with_references(references);
        self
    }

    pub(crate) fn with_linked_workspace(mut self, workspace: Option<&'a ManagedWorkspace>) -> Self {
        self.builtin = self.builtin.with_linked_workspace(workspace);
        self
    }

    pub(crate) fn with_coding_child(
        mut self,
        coding_child: Option<&'a CodingChildRegistry>,
    ) -> Self {
        self.coding_child = coding_child;
        self
    }
}

pub(crate) fn skill_read_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "name": {
                "type": "string",
                "minLength": 1,
                "maxLength": 64,
                "pattern": "^[a-z0-9]+(-[a-z0-9]+)*$",
                "description": "The exact Skill name from the current Session's available Skills."
            },
            "relative_path": {
                "type": "string",
                "minLength": 1,
                "description": "Optional path relative to that Skill directory. Omit to read SKILL.md."
            },
            "offset": {
                "type": "integer",
                "minimum": 0,
                "maximum": codepursuit_core::MAX_MANAGED_BLOB_BYTES,
                "description": "Byte offset returned as next_offset by the previous page. Omit to start or restart at byte 0."
            },
            "read_version": {
                "type": "string",
                "pattern": "^sha256:[0-9a-f]{64}$",
                "description": "Required with a nonzero offset; pass the version returned by the preceding page. Omit it when restarting at byte 0."
            }
        },
        "required": ["name"]
    })
}

impl ToolPlanner for ProductToolPlanner<'_> {
    fn is_independent_read(&self, intent: &ToolIntent) -> bool {
        intent.principal().kind() == ToolPrincipalKind::Builtin
            && intent.principal().id() == BUILTIN_TOOL_PRINCIPAL_ID_V1
            && matches!(
                intent.normalized_operation(),
                WORKSPACE_READ_OPERATION
                    | WORKSPACE_LIST_OPERATION
                    | WORKSPACE_GLOB_OPERATION
                    | WORKSPACE_SEARCH_OPERATION
                    | WEB_FETCH_OPERATION
                    | WEB_READ_OPERATION
                    | MCP_RESULT_READ_OPERATION
            )
    }

    fn continuation_stop_reason(&mut self, turn: &TurnState) -> Option<TurnFailureReason> {
        let hooks = self.hooks?;
        (hooks.latest_batch_has_configured_check(turn) && hooks.feedback_limit_reached(turn))
            .then_some(TurnFailureReason::ToolFeedbackLimit {
                limit: AFTER_EDIT_FEEDBACK_FAILURE_LIMIT as u16,
            })
    }

    fn after_tool_batch(
        &mut self,
        session_id: &codepursuit_protocol::SessionId,
        turn_id: &codepursuit_protocol::TurnId,
        attempt: &codepursuit_core::ModelAttemptState,
    ) -> Result<Vec<ToolIntent>, RuntimePortError> {
        self.hooks.map_or_else(
            || Ok(Vec::new()),
            |hooks| hooks.plan(session_id, turn_id, attempt),
        )
    }

    fn plan(&mut self, call: &FinalizedToolCall) -> Result<ToolIntent, RuntimePortError> {
        if crate::history::is_history_operation(call.name()) {
            return crate::history::plan(call, &self.workspace_id);
        }
        if call.name() == GOAL_REPORT_OPERATION {
            let status = self
                .goal_store
                .get(&self.session_id)
                .map_err(|error| RuntimePortError::new(error.to_string()))?
                .map(|goal| goal.status);
            require_active_goal_report(status)?;
        }
        if matches!(
            call.name(),
            RESEARCH_OPERATION
                | RESEARCH_RESULT_READ_OPERATION
                | RESEARCH_STATUS_OPERATION
                | RESEARCH_WAIT_OPERATION
                | RESEARCH_STOP_OPERATION
        ) && let Some(research) = self.research
        {
            return research.plan(call);
        }
        if matches!(
            call.name(),
            CODING_OPERATION
                | CODING_OUTPUT_READ_OPERATION
                | CODING_CHECK_READ_OPERATION
                | CODING_STATUS_OPERATION
                | CODING_STEER_OPERATION
                | CODING_WAIT_OPERATION
                | CODING_STOP_OPERATION
                | CODING_RELEASE_OPERATION
                | CODING_CHANGES_OPERATION
                | CODING_INTEGRATE_OPERATION
        ) && let Some(coding_child) = self.coding_child
        {
            return coding_child.plan(call);
        }
        if let Some(binding) = self.mcp.and_then(|mcp| mcp.binding(call.name())) {
            let arguments = serde_json::from_str::<Value>(call.arguments())
                .expect("Runtime only plans finalized JSON object arguments");
            let effect_id = EffectId::new(format!("mcp-effect:{}", call.tool_call_id().as_str()))
                .map_err(|error| RuntimePortError::new(error.to_string()))?;
            return binding
                .intent(
                    self.workspace_id.clone(),
                    call.tool_call_id().clone(),
                    effect_id,
                    arguments,
                )
                .map_err(|error| {
                    RuntimePortError::with_kind(
                        RuntimePortErrorKind::ToolPlanningRejected,
                        error.to_string(),
                    )
                });
        }
        if self.mcp.is_some() && call.name().starts_with("mcp.") {
            return Err(RuntimePortError::with_kind(
                RuntimePortErrorKind::ToolPlanningRejected,
                "This MCP tool is unavailable. Choose a tool from the current directory.",
            ));
        }
        if let Some(result) = self.lsp.and_then(|lsp| lsp.plan(call)) {
            return result;
        }
        self.builtin.plan(call)
    }
}

fn require_active_goal_report(status: Option<GoalStatus>) -> Result<(), RuntimePortError> {
    if status == Some(GoalStatus::Active) {
        return Ok(());
    }
    let detail = match status {
        Some(GoalStatus::Complete) => "Session Goal report rejected: the prior Goal is complete and cannot be resumed. Do not repeat the report; finish the current response to the current request. Only /goal set, when explicitly requested by the user, starts a new Goal.".to_owned(),
        Some(status) => format!(
            "Session Goal report rejected: the current Goal is {}. This report is available only during an active Goal Turn. Do not repeat it; continue with the current User request. A paused, blocked, or limited Goal changes only after the user explicitly invokes /goal resume or /goal set.",
            status.as_str()
        ),
        None => "Session Goal report rejected: no active Session Goal is set. Do not repeat the report; continue with the current request. Only /goal set, when explicitly requested by the user, starts a Goal.".to_owned(),
    };
    Err(RuntimePortError::with_kind(
        RuntimePortErrorKind::ToolPlanningRejected,
        detail,
    ))
}

pub(crate) struct ProductEffectExecutor<'a> {
    builtin: BuiltinToolExecutor<'a>,
    mcp: Option<Arc<McpRegistry>>,
    workspace_id: WorkspaceId,
    lsp: Option<Arc<LspRegistry>>,
    research: Option<Arc<ResearchRegistry>>,
    coding_child: Option<Arc<CodingChildRegistry>>,
    coding_authorization: Option<CodingChildAuthorization>,
    coding_bridge: Option<CodingChildBridge>,
    hooks: Option<Arc<HookRegistry>>,
    cancellation: ProcessCancellation,
    process_output: Arc<dyn Fn(ProcessOutputChunk) + Send + Sync>,
    background_registry: Option<Arc<BackgroundProcessRegistry>>,
    background_task_id: Option<String>,
    goal_report: Option<crate::session::GoalReportBinding>,
    goal_meter: Option<(
        SessionGoalStore,
        codepursuit_protocol::SessionId,
        GoalRequestContext,
    )>,
    image_store: Option<ToolOutputStore>,
    skill_read_scope: Result<Option<crate::session::SkillReadScope>, ExtensionLoadError>,
    history_result: Option<Result<ToolHandlerReturn, RuntimePortError>>,
}

impl<'a> ProductEffectExecutor<'a> {
    // Keep the two process environments explicit at this composition boundary:
    // Strong and Guarded execution must not be conflated by a configuration wrapper.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        workspace: &'a ManagedWorkspace,
        mcp: Option<Arc<McpRegistry>>,
        lsp: Option<Arc<LspRegistry>>,
        research: Option<Arc<ResearchRegistry>>,
        hooks: Option<Arc<HookRegistry>>,
        cancellation: ProcessCancellation,
        process_output: Arc<dyn Fn(ProcessOutputChunk) + Send + Sync>,
        process_environment: BTreeMap<String, String>,
        host_process_environment: BTreeMap<String, String>,
        tool_output_store: Option<ToolOutputStore>,
        git_read_cache: Arc<GitReadCache>,
    ) -> Self {
        let image_store = tool_output_store.clone();
        Self {
            builtin: BuiltinToolExecutor::with_cancellation(
                workspace,
                cancellation.clone(),
                process_output.clone(),
                process_environment,
                host_process_environment,
                tool_output_store,
                git_read_cache,
            ),
            mcp,
            workspace_id: workspace.binding().workspace_id().clone(),
            lsp,
            research,
            coding_child: None,
            coding_authorization: None,
            coding_bridge: None,
            hooks,
            cancellation,
            process_output,
            background_registry: None,
            background_task_id: None,
            goal_report: None,
            goal_meter: None,
            image_store,
            skill_read_scope: Ok(None),
            history_result: None,
        }
    }

    pub(crate) fn with_workspace_images(mut self, mode: crate::tools::WorkspaceImages) -> Self {
        self.builtin = self.builtin.with_workspace_images(mode);
        self
    }

    pub(crate) fn with_history_result(
        mut self,
        result: Option<Result<ToolHandlerReturn, RuntimePortError>>,
    ) -> Self {
        self.history_result = result;
        self
    }

    pub(crate) fn with_skill_read_scope(
        mut self,
        scope: Result<Option<crate::session::SkillReadScope>, ExtensionLoadError>,
    ) -> Self {
        self.skill_read_scope = scope;
        self
    }

    pub(crate) fn with_references(mut self, references: &'a [ReferenceDirectory]) -> Self {
        self.builtin = self.builtin.with_references(references);
        self
    }

    pub(crate) fn with_linked_workspace(mut self, workspace: Option<&'a ManagedWorkspace>) -> Self {
        self.builtin = self.builtin.with_linked_workspace(workspace);
        self
    }

    pub(crate) fn with_isolated_coding_child(mut self, isolated: bool) -> Self {
        self.builtin = self.builtin.with_isolated_coding_child(isolated);
        self
    }

    pub(crate) fn with_gitlink_diff_workspace(
        mut self,
        workspace: Option<&'a WorkspaceId>,
    ) -> Self {
        self.builtin = self.builtin.with_gitlink_diff_workspace(workspace);
        self
    }

    fn execute_skill_read(
        &self,
        dispatch: EffectDispatch,
    ) -> Result<ToolHandlerReturn, RuntimePortError> {
        let request = dispatch.request();
        let effect_id = request.effect().effect_id().clone();
        let arguments = skill_read_arguments(request.intent())
            .map_err(|error| RuntimePortError::new(error.to_string()))?;
        let scope = match &self.skill_read_scope {
            Ok(Some(scope)) if scope.name == arguments.name() => scope,
            Err(error) => {
                return Ok(Self::failed_skill_read_result(
                    effect_id,
                    arguments.name(),
                    &error.to_string(),
                ));
            }
            Ok(_) => {
                return Ok(Self::failed_skill_read_result(
                    effect_id,
                    arguments.name(),
                    "Skill source is unavailable under the current Session policy",
                ));
            }
        };
        let loaded = match scope.read_resource(
            arguments.relative_path(),
            arguments.offset(),
            arguments.read_version(),
        ) {
            Ok(loaded) => loaded,
            Err(error) => {
                return Ok(Self::failed_skill_read_result(
                    effect_id,
                    arguments.name(),
                    &error.to_string(),
                ));
            }
        };
        let content = skill_read_result_content(
            match scope.source {
                codepursuit_extensions::SkillSource::Personal => "personal",
                codepursuit_extensions::SkillSource::Workspace => "workspace",
            },
            &loaded.relative_path,
            &loaded.text,
            loaded.truncated,
            loaded.offset,
            &loaded.read_version,
            loaded.next_offset,
        );
        let result = ToolResult::text(
            content,
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .map_err(|error| RuntimePortError::new(error.to_string()))?;
        Ok(ToolHandlerReturn::new(
            effect_id,
            EffectOutcome::Applied,
            result,
        ))
    }

    fn failed_skill_read_result(
        effect_id: EffectId,
        name: &str,
        detail: &str,
    ) -> ToolHandlerReturn {
        let text = format!("skill.read failed for {name:?}: {detail}");
        let text = if text.len() > MAX_TOOL_RESULT_BYTES {
            append_bounded_notice("", &text)
        } else {
            text
        };
        let result = ToolResult::text(
            text,
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .expect("bounded Skill read diagnostic fits the Tool result limit");
        ToolHandlerReturn::new(effect_id, EffectOutcome::Failed, result)
    }

    pub(crate) fn with_background_task(
        mut self,
        registry: Arc<BackgroundProcessRegistry>,
        task_id: Option<String>,
    ) -> Self {
        self.builtin = self
            .builtin
            .with_background_registry(Arc::clone(&registry), task_id.clone());
        self.background_registry = Some(registry);
        self.background_task_id = task_id;
        self
    }

    pub(crate) fn with_goal_report(mut self, binding: crate::session::GoalReportBinding) -> Self {
        self.goal_report = Some(binding);
        self
    }

    pub(crate) fn with_coding_child(
        mut self,
        registry: Arc<CodingChildRegistry>,
        authorization: CodingChildAuthorization,
        bridge: CodingChildBridge,
    ) -> Self {
        self.coding_child = Some(registry);
        self.coding_authorization = Some(authorization);
        self.coding_bridge = Some(bridge);
        self
    }

    pub(crate) fn with_coding_output_reader(
        mut self,
        registry: Option<Arc<CodingChildRegistry>>,
    ) -> Self {
        self.coding_child = registry;
        self
    }

    pub(crate) fn with_goal_meter(
        mut self,
        store: SessionGoalStore,
        session_id: codepursuit_protocol::SessionId,
        context: GoalRequestContext,
    ) -> Self {
        self.goal_meter = Some((store, session_id, context));
        self
    }

    fn execute_goal_report(
        &self,
        dispatch: EffectDispatch,
    ) -> Result<ToolHandlerReturn, RuntimePortError> {
        let request = dispatch.request();
        let intent = request.intent();
        if intent.principal().kind() != codepursuit_core::ToolPrincipalKind::Builtin
            || intent.principal().id() != codepursuit_core::BUILTIN_TOOL_PRINCIPAL_ID_V1
            || intent.normalized_operation() != GOAL_REPORT_OPERATION
        {
            return Err(RuntimePortError::new(
                "Session Goal report did not use its canonical builtin identity",
            ));
        }
        let binding = self.goal_report.as_ref().ok_or_else(|| {
            RuntimePortError::new("Session Goal report is unavailable outside an active Goal Turn")
        })?;
        let arguments: serde_json::Value = serde_json::from_str(intent.normalized_arguments())
            .map_err(|error| RuntimePortError::new(error.to_string()))?;
        let status = match arguments.get("status").and_then(serde_json::Value::as_str) {
            Some("complete") => GoalStatus::Complete,
            Some("blocked") => GoalStatus::Blocked,
            _ => return Err(RuntimePortError::new("invalid Session Goal report status")),
        };
        let reason = arguments
            .get("reason")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| RuntimePortError::new("Session Goal report omitted its reason"))?;
        let turn_id = binding.context.accepted_turn_id.as_ref().ok_or_else(|| {
            RuntimePortError::new("Session Goal report is not bound to an accepted Turn")
        })?;
        let report = if status == GoalStatus::Complete {
            match binding.completion() {
                Err(issue) => {
                    let result = ToolResult::text(
                        issue,
                        ToolResultSensitivity::Workspace,
                        ToolResultInjectionBoundary::ToolOutput,
                    )
                    .map_err(|error| RuntimePortError::new(error.to_string()))?;
                    return Ok(ToolHandlerReturn::new(
                        request.effect().effect_id().clone(),
                        EffectOutcome::Failed,
                        result,
                    ));
                }
                Ok(checks) => format!(
                    "{}\n{checks}\n\nAgent reason: {reason}",
                    crate::tool_output::GOAL_COMPLETION_NOTICE
                ),
            }
        } else {
            format!("Session Goal reported blocked: {reason}")
        };
        let result = binding
            .store
            .report(
                &binding.session_id,
                &binding.context,
                turn_id,
                status,
                reason,
            )
            .map_err(|error| RuntimePortError::new(error.to_string()))?;
        let (outcome, text) = match result {
            GoalReportResult::Recorded(goal) => (
                EffectOutcome::Applied,
                format!(
                    "{report}\nCurrent usage is {} known tokens and {} requests with unknown usage. When complete, cite the actual checks and identify any unverified requirements in the final response.",
                    goal.known_tokens, goal.unknown_requests,
                ),
            ),
            GoalReportResult::RefusedBackground { live, unknown } => (
                EffectOutcome::Failed,
                format!(
                    "Session Goal completion was refused because {live} background task(s) are live and {unknown} have unknown outcomes. Settle or inspect them before reporting complete."
                ),
            ),
            GoalReportResult::RefusedBackgroundCodingRoot {
                child_session_id,
                lifetime,
            } => (
                EffectOutcome::Failed,
                format!(
                    "Session Goal completion was refused because coding child {child_session_id} has an unresolved workspace root ({}). Inspect or resolve that root before reporting complete.",
                    lifetime.as_str(),
                ),
            ),
        };
        let result = codepursuit_protocol::ToolResult::text(
            text,
            codepursuit_protocol::ToolResultSensitivity::Workspace,
            codepursuit_protocol::ToolResultInjectionBoundary::ToolOutput,
        )
        .map_err(|error| RuntimePortError::new(error.to_string()))?;
        Ok(ToolHandlerReturn::new(
            request.effect().effect_id().clone(),
            outcome,
            result,
        ))
    }

    fn mcp_executor(
        &self,
        server_id: &str,
    ) -> Result<Arc<Mutex<McpEffectExecutor>>, RuntimePortError> {
        self.mcp
            .as_ref()
            .and_then(|registry| registry.executor_for(server_id))
            .ok_or_else(|| RuntimePortError::new("MCP server is not loaded"))
    }

    fn lsp_executor(
        &self,
        server_id: &str,
    ) -> Result<Arc<Mutex<LspEffectExecutor>>, RuntimePortError> {
        self.lsp
            .as_ref()
            .and_then(|registry| registry.executor_for(server_id))
            .ok_or_else(|| RuntimePortError::new("LSP server is not loaded"))
    }

    fn failed_lsp_result(
        effect_id: EffectId,
        error: LspError,
    ) -> Result<ToolHandlerReturn, RuntimePortError> {
        let outcome = match &error {
            LspError::Cancelled => EffectOutcome::Cancelled,
            LspError::TimedOut => EffectOutcome::TimedOut,
            _ => EffectOutcome::Failed,
        };
        let result = ToolResult::text(
            format!(
                "LSP query did not complete: {}",
                concise_issue(&error.to_string())
            ),
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::UntrustedExternal,
        )
        .map_err(|error| RuntimePortError::new(error.to_string()))?;
        Ok(ToolHandlerReturn::new(effect_id, outcome, result))
    }

    fn failed_mcp_result(
        effect_id: EffectId,
        error: McpError,
    ) -> Result<ToolHandlerReturn, RuntimePortError> {
        let outcome = match &error {
            McpError::RemoteOutcomeUnknown { .. }
            | McpError::PreviewOutcomeUnknown
            | McpError::StdioOutcomeUnknown(_)
            | McpError::RemoteUnauthorizedOutcomeUnknown => EffectOutcome::OutcomeUnknown,
            McpError::RemoteCancelled
            | McpError::ProcessTerminated(ProcessTermination::Cancelled)
            | McpError::Process(
                codepursuit_platform::ProcessExecutionError::CancelledBeforeStart,
            ) => EffectOutcome::Cancelled,
            McpError::ProcessTerminated(ProcessTermination::TimedOut) => EffectOutcome::TimedOut,
            _ => EffectOutcome::Failed,
        };
        let detail = concise_issue(&error.to_string());
        let result = ToolResult::text(
            format!("MCP tool execution did not complete: {detail}"),
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::UntrustedExternal,
        )
        .map_err(|result_error| RuntimePortError::new(result_error.to_string()))?;
        Ok(ToolHandlerReturn::new(effect_id, outcome, result))
    }

    fn failed_mcp_auth_result(
        effect_id: EffectId,
        error: McpOAuthError,
    ) -> Result<ToolHandlerReturn, RuntimePortError> {
        let outcome = match &error {
            McpOAuthError::Cancelled => EffectOutcome::Cancelled,
            McpOAuthError::TimedOut => EffectOutcome::TimedOut,
            _ => EffectOutcome::Failed,
        };
        let result = ToolResult::text(
            format!(
                "MCP tool execution did not start: {}",
                concise_issue(&error.to_string())
            ),
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::UntrustedExternal,
        )
        .map_err(|result_error| RuntimePortError::new(result_error.to_string()))?;
        Ok(ToolHandlerReturn::new(effect_id, outcome, result))
    }
}

impl EffectExecutor for ProductEffectExecutor<'_> {
    fn execute(&mut self, dispatch: EffectDispatch) -> Result<ToolHandlerReturn, RuntimePortError> {
        if crate::history::is_history_operation(dispatch.request().intent().normalized_operation())
        {
            return self.history_result.take().ok_or_else(|| {
                RuntimePortError::new("History result was not captured by the Session owner")
            })?;
        }
        if dispatch.request().intent().principal().kind()
            == codepursuit_core::ToolPrincipalKind::Builtin
            && dispatch.request().intent().normalized_operation() == SKILL_READ_OPERATION
        {
            return self.execute_skill_read(dispatch);
        }
        if dispatch.request().intent().principal().kind() == ToolPrincipalKind::Builtin
            && dispatch.request().intent().normalized_operation() == CODING_OUTPUT_READ_OPERATION
        {
            return self
                .coding_child
                .as_ref()
                .ok_or_else(|| RuntimePortError::new("Coding child service is not loaded"))?
                .execute_output_read(dispatch.request().intent());
        }
        if dispatch.request().intent().principal().kind() == ToolPrincipalKind::Builtin
            && dispatch.request().intent().normalized_operation() == CODING_CHECK_READ_OPERATION
        {
            return self
                .coding_child
                .as_ref()
                .ok_or_else(|| RuntimePortError::new("Coding child service is not loaded"))?
                .execute_check_read(dispatch.request().intent());
        }
        let principal = dispatch.request().intent().principal();
        if principal.kind() == codepursuit_core::ToolPrincipalKind::Hook {
            return self
                .hooks
                .as_ref()
                .ok_or_else(|| RuntimePortError::new("Configured checks are not loaded"))?
                .execute(
                    dispatch.request().intent(),
                    self.cancellation.clone(),
                    self.process_output.clone(),
                );
        }
        if principal.kind() == codepursuit_core::ToolPrincipalKind::RuntimeSubagent {
            if dispatch.request().intent().normalized_operation() == CODING_STEER_OPERATION {
                return self
                    .coding_child
                    .as_ref()
                    .ok_or_else(|| RuntimePortError::new("Coding child service is not loaded"))?
                    .execute_guidance(
                        dispatch.request().intent(),
                        dispatch.request().attempt_id(),
                        self.cancellation.clone(),
                    );
            }
            if dispatch.request().intent().normalized_operation() == CODING_CHANGES_OPERATION {
                return self
                    .coding_child
                    .as_ref()
                    .ok_or_else(|| RuntimePortError::new("Coding child service is not loaded"))?
                    .execute_changes(dispatch.request().intent(), self.cancellation.clone());
            }
            if matches!(
                dispatch.request().intent().normalized_operation(),
                CODING_STATUS_OPERATION | CODING_WAIT_OPERATION | CODING_STOP_OPERATION
            ) {
                return self
                    .coding_child
                    .as_ref()
                    .ok_or_else(|| RuntimePortError::new("Coding child service is not loaded"))?
                    .execute_control(dispatch.request().intent(), self.cancellation.clone());
            }
            if dispatch.request().intent().normalized_operation() == CODING_OPERATION {
                let registry = self
                    .coding_child
                    .as_ref()
                    .ok_or_else(|| RuntimePortError::new("Coding child service is not loaded"))?;
                let authorization = self.coding_authorization.take().ok_or_else(|| {
                    RuntimePortError::new("Coding child launch was not authorized")
                })?;
                let bridge = self.coding_bridge.take().ok_or_else(|| {
                    RuntimePortError::new("Coding child interaction channel is unavailable")
                })?;
                return registry.execute(
                    dispatch.request().intent(),
                    dispatch.request().attempt_id(),
                    self.cancellation.clone(),
                    self.process_output.clone(),
                    authorization,
                    bridge,
                );
            }
            let research = self
                .research
                .as_ref()
                .ok_or_else(|| RuntimePortError::new("Research service is not loaded"))?;
            if dispatch.request().intent().normalized_operation() == RESEARCH_OPERATION {
                return research.execute(
                    dispatch.request().intent(),
                    dispatch.request().attempt_id(),
                    self.cancellation.clone(),
                    self.process_output.clone(),
                    self.goal_meter.clone(),
                );
            }
            if dispatch.request().intent().normalized_operation() == RESEARCH_RESULT_READ_OPERATION
            {
                return research.execute_result_read(dispatch.request().intent());
            }
            return research
                .execute_control(dispatch.request().intent(), self.cancellation.clone());
        }
        if principal.kind() == codepursuit_core::ToolPrincipalKind::Mcp {
            let effect_id = dispatch.request().effect().effect_id().clone();
            let attempt_id = dispatch.request().attempt_id().clone();
            let intent = dispatch.request().intent();
            let registry = self
                .mcp
                .as_ref()
                .ok_or_else(|| RuntimePortError::new("MCP server is not loaded"))?;
            if !registry.authorizes(intent, &self.workspace_id) {
                return Self::failed_mcp_result(effect_id, McpError::IntentMismatch);
            }
            let mut oauth_lease = match registry.begin_oauth_dispatch(
                principal.id(),
                &self.cancellation,
                std::time::Instant::now() + std::time::Duration::from_secs(30),
            ) {
                Ok(lease) => lease,
                Err(error) => return Self::failed_mcp_auth_result(effect_id, error),
            };
            let executor = self.mcp_executor(principal.id())?;
            let preview_channel = registry.preview_channel_for_server(principal.id());
            let artifact_before = preview_channel
                .as_ref()
                .map(|channel| channel.snapshot_artifacts());
            let mut executor = executor
                .lock()
                .map_err(|_| RuntimePortError::new("MCP executor lock is poisoned"))?;
            executor.set_cancellation(self.cancellation.clone());
            if let Some(credential) = oauth_lease
                .as_mut()
                .and_then(|lease| lease.take_credential())
                && let Err(error) = executor.set_oauth_credential(credential)
            {
                return Self::failed_mcp_result(effect_id, error);
            }
            let result = McpEffectExecutor::execute_with_completion(&mut executor, dispatch);
            if matches!(
                &result,
                Err(McpError::RemoteUnauthorized | McpError::RemoteUnauthorizedOutcomeUnknown)
            ) && let Some(lease) = oauth_lease.as_mut()
            {
                let _ = lease.mark_reauthentication_required();
            }
            return match result {
                Ok(completion) => {
                    let long_result = completion.complete_result.is_some();
                    let result =
                        finish_mcp_completion(completion, self.image_store.as_ref(), &attempt_id)?;
                    match preview_channel.as_ref() {
                        Some(channel) => append_preview_result(
                            result,
                            channel,
                            artifact_before
                                .expect("preview channel scan is captured before dispatch"),
                            self.image_store.as_ref(),
                            long_result,
                        ),
                        None => Ok(result),
                    }
                }
                Err(error) => Self::failed_mcp_result(effect_id, error),
            };
        }
        if principal.kind() == codepursuit_core::ToolPrincipalKind::Lsp {
            let effect_id = dispatch.request().effect().effect_id().clone();
            let executor = self.lsp_executor(principal.id())?;
            let mut executor = executor
                .lock()
                .map_err(|_| RuntimePortError::new("LSP executor lock is poisoned"))?;
            executor.set_cancellation(self.cancellation.clone());
            return match executor.execute_intent(dispatch.request().intent()) {
                Ok(execution) => Ok(ToolHandlerReturn::new(
                    effect_id,
                    EffectOutcome::Applied,
                    execution,
                )),
                Err(error) => Self::failed_lsp_result(effect_id, error),
            };
        }
        if dispatch.request().intent().normalized_operation() == GOAL_REPORT_OPERATION {
            return self.execute_goal_report(dispatch);
        }
        self.builtin.execute(dispatch)
    }

    fn cancel(
        &mut self,
        request: EffectCancellationRequest,
    ) -> Result<EffectOutcome, RuntimePortError> {
        if request.intent().principal().kind() == codepursuit_core::ToolPrincipalKind::Hook {
            self.cancellation.cancel();
            return Ok(EffectOutcome::OutcomeUnknown);
        }
        if request.intent().principal().kind()
            == codepursuit_core::ToolPrincipalKind::RuntimeSubagent
        {
            self.cancellation.cancel();
            // A recovered owner has no live child handle; it cannot certify its outcome.
            return Ok(EffectOutcome::OutcomeUnknown);
        }
        if request.intent().principal().kind() == codepursuit_core::ToolPrincipalKind::Mcp {
            let executor = self.mcp_executor(request.intent().principal().id())?;
            let mut executor = executor
                .lock()
                .map_err(|_| RuntimePortError::new("MCP executor lock is poisoned"))?;
            executor.set_cancellation(self.cancellation.clone());
            return executor.cancel(request);
        }
        if request.intent().principal().kind() == codepursuit_core::ToolPrincipalKind::Lsp {
            let executor = self.lsp_executor(request.intent().principal().id())?;
            let mut executor = executor
                .lock()
                .map_err(|_| RuntimePortError::new("LSP executor lock is poisoned"))?;
            executor.set_cancellation(self.cancellation.clone());
            return executor.cancel(request);
        }
        self.builtin.cancel(request)
    }
}

const MCP_PREVIEW_SEPARATOR: &str = "\n\n--- original untrusted MCP preview ---\n";

fn finish_mcp_completion(
    completion: McpCompletion,
    store: Option<&ToolOutputStore>,
    attempt_id: &ModelAttemptId,
) -> Result<ToolHandlerReturn, RuntimePortError> {
    let McpCompletion {
        returned,
        complete_result,
    } = completion;
    let Some(CompleteMcpResult { text, source }) = complete_result else {
        return Ok(returned);
    };
    let result = returned.result();
    let retained = store
        .ok_or_else(|| "retained MCP results are unavailable in this runtime".to_owned())
        .and_then(|store| {
            store
                .publish_mcp_result(&text, source.clone(), result.sensitivity())
                .map_err(|error| error.to_string())
        });
    let (header, mut reference) = match retained {
        Ok(reference) => (
            json!({
                "source_available": true,
                "source_attempt_id": attempt_id.as_str(),
                "source_effect_id": returned.effect_id().as_str(),
                "representation": source.representation,
                "content_version": format!("sha256:{}", reference.digest),
                "size_bytes": text.len(),
                "source_read": "Use mcp_result.read with source_attempt_id and source_effect_id as attempt_id and effect_id; continue with next_byte until eof."
            }),
            Some(reference),
        ),
        Err(error) => (
            mcp_preview_failure_header(&text, source.representation, &error),
            None,
        ),
    };
    let content = match render_mcp_preview(header, &text, "") {
        Some(content) => content,
        None => {
            reference = None;
            render_mcp_preview(
                mcp_preview_failure_header(
                    &text,
                    source.representation,
                    "MCP result identity exceeds the tool result budget",
                ),
                &text,
                "",
            )
            .expect("bounded MCP failure metadata fits the result budget")
        }
    };
    let build = |content| {
        ToolResult::text(content, result.sensitivity(), result.injection_boundary())
            .expect("MCP preview is kept within the result budget")
            .with_output_references(result.output_references().to_vec())
            .expect("the original output references satisfy the result contract")
            .with_image_references(result.image_references().to_vec())
            .expect("the original image references satisfy the result contract")
            .with_approval_rejection_feedback(result.approval_rejection_feedback().to_vec())
            .expect("the original feedback satisfies the result contract")
    };
    let result = match build(content).with_mcp_result(reference) {
        Ok(result) => result,
        Err(error) => {
            let header =
                mcp_preview_failure_header(&text, source.representation, &error.to_string());
            let content = render_mcp_preview(header, &text, "")
                .expect("bounded MCP failure metadata fits the result budget");
            build(content)
        }
    };
    Ok(ToolHandlerReturn::new(
        returned.effect_id().clone(),
        returned.outcome(),
        result,
    ))
}

fn mcp_preview_failure_header(
    text: &str,
    representation: codepursuit_protocol::McpResultRepresentation,
    error: &str,
) -> Value {
    let mut end = error.len().min(4096);
    while !error.is_char_boundary(end) {
        end -= 1;
    }
    json!({
        "source_available": false,
        "source_error": &error[..end],
        "representation": representation,
        "size_bytes": text.len(),
    })
}

// The text argument may itself be a previously rendered prefix. Its total size is
// always the original size recorded in the header, including after preview notices.
fn render_mcp_preview(mut header: Value, text: &str, suffix: &str) -> Option<String> {
    let original_bytes = usize::try_from(header.get("size_bytes")?.as_u64()?).ok()?;
    let label = if header.get("representation")?.as_str()? == "structured_json" {
        "MCP structuredContent JSON text preview incomplete (not complete JSON)"
    } else {
        "MCP text result preview incomplete"
    };
    let minimum_body = text.chars().next().map_or(0, char::len_utf8);
    let mut end = text.len();
    loop {
        let omitted = original_bytes.checked_sub(end)?;
        header["returned_bytes"] = json!(end);
        header["omitted_bytes"] = json!(omitted);
        let encoded = header.to_string();
        let marker = format!(
            "\n[{label}: original_bytes={original_bytes}, returned_bytes={end}, omitted_bytes={omitted}]\n"
        );
        let available = MAX_TOOL_RESULT_BYTES
            .checked_sub(encoded.len() + MCP_PREVIEW_SEPARATOR.len() + marker.len())?;
        let suffix_limit = available.checked_sub(minimum_body)?;
        let suffix_end = floor_utf8_boundary(suffix, suffix.len().min(suffix_limit));
        let suffix = &suffix[..suffix_end];
        let body_limit = available - suffix.len();
        if end <= body_limit {
            return Some(format!(
                "{encoded}{MCP_PREVIEW_SEPARATOR}{}{marker}{suffix}",
                &text[..end]
            ));
        }
        end = floor_utf8_boundary(text, body_limit);
    }
}

fn floor_utf8_boundary(text: &str, mut end: usize) -> usize {
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn append_preview_result(
    returned: ToolHandlerReturn,
    channel: &crate::preview::PreviewOwnerChannel,
    before: Result<crate::preview::PreviewArtifactSnapshot, String>,
    image_store: Option<&ToolOutputStore>,
    long_result: bool,
) -> Result<ToolHandlerReturn, RuntimePortError> {
    let mut artifacts = Vec::new();
    let mut capture_notices = Vec::new();
    let mut image_references = Vec::new();
    let result_sensitivity = preview_image_sensitivity(returned.result().sensitivity());
    let image_slots =
        MAX_TOOL_IMAGE_REFERENCES.saturating_sub(returned.result().image_references().len());
    let scan_status = if returned.outcome() != EffectOutcome::Applied {
        PreviewArtifactScanStatus::NotRun
    } else {
        match before.and_then(|before| channel.changed_artifacts(&before)) {
            Ok(changes) if !changes.complete => PreviewArtifactScanStatus::Incomplete,
            Ok(changes) => {
                for artifact in changes.artifacts {
                    let path = artifact.host_path.display().to_string();
                    match channel.read_screenshot(&artifact) {
                        Ok(screenshot) => {
                            artifacts.push(path);
                            if image_references.len() >= image_slots {
                                capture_notices.push(
                                    "The preview image reference limit was reached; remaining screenshot bytes were not attached.",
                                );
                                continue;
                            }
                            match image_store {
                                Some(store) => match store.publish_image(
                                    &screenshot.bytes,
                                    screenshot.media_type,
                                    result_sensitivity,
                                ) {
                                    Ok(reference) => image_references.push(ToolImageReference {
                                        digest: reference.digest().to_lower_hex(),
                                        size_bytes: reference.size_bytes(),
                                        media_type: reference.media_type().to_owned(),
                                    }),
                                    Err(_) => capture_notices.push(
                                        "A preview screenshot could not be published to the session image store; its bytes were not attached.",
                                    ),
                                },
                                None => capture_notices.push(
                                    "The session image store is unavailable; preview screenshot bytes were not attached.",
                                ),
                            }
                        }
                        Err(error) => {
                            capture_notices.push(error.notice());
                            if error.confirms_owner_file() {
                                artifacts.push(path);
                            }
                        }
                    }
                }
                PreviewArtifactScanStatus::Complete
            }
            Err(_) => PreviewArtifactScanStatus::Failed,
        }
    };
    capture_notices.sort_unstable();
    capture_notices.dedup();
    if long_result {
        append_preview_notice_inner(
            returned,
            &artifacts,
            scan_status,
            &capture_notices,
            image_references,
            true,
        )
    } else {
        append_preview_notice(
            returned,
            &artifacts,
            scan_status,
            &capture_notices,
            image_references,
        )
    }
}

fn preview_image_sensitivity(sensitivity: ToolResultSensitivity) -> ToolResultSensitivity {
    match sensitivity {
        ToolResultSensitivity::Public | ToolResultSensitivity::Workspace => {
            ToolResultSensitivity::Workspace
        }
        ToolResultSensitivity::Sensitive => ToolResultSensitivity::Sensitive,
    }
}

#[derive(Clone, Copy)]
enum PreviewArtifactScanStatus {
    Complete,
    Incomplete,
    Failed,
    NotRun,
}

impl PreviewArtifactScanStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Incomplete => "incomplete",
            Self::Failed => "failed",
            Self::NotRun => "not_run",
        }
    }

    fn notice(self) -> Option<&'static str> {
        match self {
            Self::Incomplete => Some(
                "Artifact inspection was incomplete; no complete list of changed preview files is available.",
            ),
            Self::Failed => {
                Some("Artifact inspection failed; no preview file path is confirmed by this call.")
            }
            Self::Complete | Self::NotRun => None,
        }
    }
}

fn append_preview_notice(
    returned: ToolHandlerReturn,
    artifacts: &[String],
    scan_status: PreviewArtifactScanStatus,
    capture_notices: &[&'static str],
    image_references: Vec<ToolImageReference>,
) -> Result<ToolHandlerReturn, RuntimePortError> {
    append_preview_notice_inner(
        returned,
        artifacts,
        scan_status,
        capture_notices,
        image_references,
        false,
    )
}

fn append_preview_notice_inner(
    returned: ToolHandlerReturn,
    artifacts: &[String],
    scan_status: PreviewArtifactScanStatus,
    capture_notices: &[&'static str],
    image_references: Vec<ToolImageReference>,
    long_result: bool,
) -> Result<ToolHandlerReturn, RuntimePortError> {
    let result = returned.result();
    let attached_count = image_references.len();
    let mut combined_images = result.image_references().to_vec();
    combined_images.extend(image_references);
    debug_assert!(combined_images.len() <= MAX_TOOL_IMAGE_REFERENCES);
    // A network trace can be JSON carried as MCP text. Appending a screenshot
    // note would break parsing and could displace the final request at the limit.
    if matches!(scan_status, PreviewArtifactScanStatus::Complete)
        && artifacts.is_empty()
        && capture_notices.is_empty()
        && combined_images.is_empty()
        && matches!(result.content(), ToolResultContent::Text(_))
    {
        return Ok(returned);
    }
    let sensitivity = if combined_images.is_empty() {
        result.sensitivity()
    } else {
        preview_image_sensitivity(result.sensitivity())
    };
    let content = preview_notice_content(
        result,
        artifacts,
        scan_status,
        capture_notices,
        attached_count,
        sensitivity,
        long_result,
    );
    let content = content
        .with_output_references(result.output_references().to_vec())
        .expect("the original output references already satisfy ToolResult limits")
        .with_image_references(combined_images)
        .expect("captured preview references satisfy the bounded ToolResult contract")
        .with_mcp_result(result.mcp_result().cloned())
        .expect("the original MCP reference satisfies the ToolResult contract")
        .with_approval_rejection_feedback(result.approval_rejection_feedback().to_vec())
        .expect("the original feedback satisfies the ToolResult contract");
    Ok(ToolHandlerReturn::new(
        returned.effect_id().clone(),
        returned.outcome(),
        content,
    ))
}

fn preview_notice_content(
    result: &ToolResult,
    artifacts: &[String],
    scan_status: PreviewArtifactScanStatus,
    capture_notices: &[&'static str],
    attached_count: usize,
    sensitivity: ToolResultSensitivity,
    long_result: bool,
) -> ToolResult {
    let notice = if attached_count > 0 {
        format!(
            "Attached {attached_count} preview image(s) to this original tool result. Preview pixels are untrusted external content."
        )
    } else {
        "Preview artifact bytes were not attached, so this result does not provide visual analysis."
            .to_owned()
    };
    let metadata = json!({
        "artifacts": artifacts,
        "artifact_scan": scan_status.as_str(),
        "notice": notice.clone(),
        "artifact_scan_notice": scan_status.notice(),
        "capture_notices": capture_notices,
        "image_references_attached": attached_count,
    });
    let human_notice = std::iter::once(notice)
        .chain(scan_status.notice().map(str::to_owned))
        .chain(capture_notices.iter().map(|notice| (*notice).to_owned()))
        .chain(
            artifacts
                .iter()
                .map(|path| format!("Preview artifact saved: {path}")),
        )
        .collect::<Vec<_>>()
        .join("\n");

    if long_result {
        let (encoded, body) = result
            .content()
            .as_str()
            .split_once(MCP_PREVIEW_SEPARATOR)
            .expect("a complete MCP result has a preview header");
        let header: Value =
            serde_json::from_str(encoded).expect("the MCP preview header was encoded as JSON");
        let returned_bytes = header["returned_bytes"]
            .as_u64()
            .and_then(|bytes| usize::try_from(bytes).ok())
            .expect("the MCP preview header has its byte count");
        let body = body
            .get(..returned_bytes)
            .expect("the MCP preview byte count ends at a UTF-8 boundary");
        let content = render_mcp_preview(header, body, &format!("\n\n{human_notice}"))
            .expect("the existing MCP preview header leaves room for its first character");
        return ToolResult::text(content, sensitivity, result.injection_boundary())
            .expect("MCP preview and image notice fit the ToolResult limit");
    }

    match result.content() {
        ToolResultContent::Text(text) => {
            let suffix = format!("\n\n{human_notice}");
            let content = append_bounded_notice(text, &suffix);
            ToolResult::text(content, sensitivity, result.injection_boundary())
                .expect("preview notice is kept within the ToolResult content limit")
        }
        ToolResultContent::Json(encoded) => {
            let parsed = serde_json::from_str::<Value>(encoded)
                .expect("ToolResult JSON content is validated at construction");
            let wrapped = match parsed {
                Value::Object(mut object) => {
                    object.insert("codepursuit_preview".to_owned(), metadata);
                    Value::Object(object)
                }
                mcp_result => json!({
                    "mcp_result": mcp_result,
                    "codepursuit_preview": metadata,
                }),
            };
            let serialized =
                serde_json::to_string(&wrapped).expect("serializing a JSON value cannot fail");
            match ToolResult::json(serialized, sensitivity, result.injection_boundary()) {
                Ok(content) => content,
                Err(codepursuit_protocol::InvalidToolResult::TooLarge { .. }) => {
                    let suffix = format!(
                        "\n\n[original structured tool result was truncated to retain preview status]\n{human_notice}"
                    );
                    let content = append_bounded_notice(encoded, &suffix);
                    ToolResult::text(content, sensitivity, result.injection_boundary())
                        .expect("preview fallback is kept within the ToolResult content limit")
                }
                Err(error) => panic!("validated ToolResult JSON became invalid: {error}"),
            }
        }
    }
}

fn skill_read_result_content(
    source: &str,
    relative_path: &str,
    text: &str,
    truncated: bool,
    offset: u64,
    read_version: &str,
    next_offset: Option<u64>,
) -> String {
    let header = format!("source: {source}\npath: {relative_path}\ntruncated: {truncated}");
    if offset == 0 && next_offset.is_none() {
        format!("{header}\n\n{text}")
    } else {
        let continuation = next_offset.map_or_else(|| "eof".to_owned(), |next| next.to_string());
        format!(
            "{header}\noffset: {offset}\nread_version: {read_version}\nnext_offset: {continuation}\n\n{text}"
        )
    }
}

fn append_bounded_notice(original: &str, suffix: &str) -> String {
    const TRUNCATION: &str = "\n[original tool content truncated to retain preview status]";
    let mut bounded_suffix = suffix.to_owned();
    if TRUNCATION.len() + bounded_suffix.len() > MAX_TOOL_RESULT_BYTES {
        let suffix_limit = MAX_TOOL_RESULT_BYTES - TRUNCATION.len() - '…'.len_utf8();
        let mut boundary = suffix_limit.min(bounded_suffix.len());
        while !bounded_suffix.is_char_boundary(boundary) {
            boundary -= 1;
        }
        bounded_suffix = format!("{}…", &bounded_suffix[..boundary]);
    }
    if original.len() + bounded_suffix.len() <= MAX_TOOL_RESULT_BYTES {
        return format!("{original}{bounded_suffix}");
    }
    let keep = MAX_TOOL_RESULT_BYTES - TRUNCATION.len() - bounded_suffix.len();
    let mut boundary = keep.min(original.len());
    while !original.is_char_boundary(boundary) {
        boundary -= 1;
    }
    format!("{}{TRUNCATION}{bounded_suffix}", &original[..boundary])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mcp_completion(outcome: EffectOutcome, text: String) -> McpCompletion {
        McpCompletion {
            returned: ToolHandlerReturn::new(
                EffectId::new("effect\"one").unwrap(),
                outcome,
                ToolResult::text(
                    "previous bounded preview",
                    ToolResultSensitivity::Sensitive,
                    ToolResultInjectionBoundary::UntrustedExternal,
                )
                .unwrap(),
            ),
            complete_result: Some(CompleteMcpResult {
                text,
                source: codepursuit_protocol::McpResultMetadata {
                    server_id: "server".to_owned(),
                    tool_name: "tool".to_owned(),
                    resources: vec!["stdio:server".to_owned()],
                    egress_destinations: vec![],
                    representation: codepursuit_protocol::McpResultRepresentation::Utf8Text,
                },
            }),
        }
    }

    fn mcp_store(
        directory: &tempfile::TempDir,
    ) -> (codepursuit_storage::SqliteRuntimeJournal, ToolOutputStore) {
        let mut journal = codepursuit_storage::SqliteRuntimeJournal::create(
            directory.path().join("session.db"),
            SessionId::new("mcp-preview-test").unwrap(),
        )
        .unwrap();
        let cas = directory.path().join("cas");
        journal.bind_cas_root(&cas).unwrap();
        let store = journal.tool_output_store(&cas).unwrap();
        (journal, store)
    }

    #[test]
    fn mcp_cas_failure_keeps_the_original_outcome_and_diagnostic_preview() {
        let directory = tempfile::TempDir::new().unwrap();
        let (_journal, store) = mcp_store(&directory);
        std::fs::remove_dir_all(directory.path().join("cas")).unwrap();
        let text = "界🙂".repeat(12_000);
        for outcome in [EffectOutcome::Applied, EffectOutcome::Failed] {
            let finished = finish_mcp_completion(
                mcp_completion(outcome, text.clone()),
                Some(&store),
                &ModelAttemptId::new("attempt").unwrap(),
            )
            .unwrap();
            assert_eq!(finished.outcome(), outcome);
            assert!(finished.result().mcp_result().is_none());
            assert_eq!(
                finished.result().sensitivity(),
                ToolResultSensitivity::Sensitive
            );
            let (header, body) = finished
                .result()
                .content()
                .as_str()
                .split_once(MCP_PREVIEW_SEPARATOR)
                .unwrap();
            let header: Value = serde_json::from_str(header).unwrap();
            assert_eq!(header["source_available"], false);
            assert!(!header["source_error"].as_str().unwrap().is_empty());
            assert!(header.get("source_read").is_none());
            let returned = header["returned_bytes"].as_u64().unwrap() as usize;
            assert!(text.starts_with(&body[..returned]));
            assert_eq!(
                returned + header["omitted_bytes"].as_u64().unwrap() as usize,
                text.len()
            );
            assert!(finished.result().len() <= MAX_TOOL_RESULT_BYTES);
        }
    }

    #[test]
    fn mcp_preview_and_image_notice_share_the_budget_and_keep_the_reference() {
        let directory = tempfile::TempDir::new().unwrap();
        let (_journal, store) = mcp_store(&directory);
        let text = "界🙂".repeat(20_000);
        let attempt = ModelAttemptId::new(format!("attempt{}", "\u{1}".repeat(5_000))).unwrap();
        let finished = finish_mcp_completion(
            mcp_completion(EffectOutcome::Applied, text.clone()),
            Some(&store),
            &attempt,
        )
        .unwrap();
        let reference = finished.result().mcp_result().unwrap().clone();
        let image = ToolImageReference {
            digest: "b".repeat(64),
            size_bytes: 128,
            media_type: "image/png".to_owned(),
        };
        let augmented = append_preview_notice_inner(
            finished,
            &["/private/preview.png".to_owned()],
            PreviewArtifactScanStatus::Complete,
            &[],
            vec![image.clone()],
            true,
        )
        .unwrap();
        assert_eq!(augmented.outcome(), EffectOutcome::Applied);
        assert_eq!(augmented.result().mcp_result(), Some(&reference));
        assert_eq!(augmented.result().image_references(), &[image]);
        assert_eq!(
            augmented.result().sensitivity(),
            ToolResultSensitivity::Sensitive
        );
        assert!(augmented.result().len() <= MAX_TOOL_RESULT_BYTES);
        let (header, body) = augmented
            .result()
            .content()
            .as_str()
            .split_once(MCP_PREVIEW_SEPARATOR)
            .unwrap();
        let header: Value = serde_json::from_str(header).unwrap();
        assert_eq!(header["source_available"], true);
        assert_eq!(header["source_attempt_id"], attempt.as_str());
        assert_eq!(header["source_effect_id"], "effect\"one");
        assert!(
            header["source_read"]
                .as_str()
                .unwrap()
                .contains("mcp_result.read")
        );
        let returned = header["returned_bytes"].as_u64().unwrap() as usize;
        assert!(text.starts_with(&body[..returned]));
        assert_eq!(
            returned + header["omitted_bytes"].as_u64().unwrap() as usize,
            text.len()
        );
        assert!(body[returned..].contains("MCP text result preview incomplete"));
        assert!(body[returned..].contains("Attached 1 preview image"));
    }

    #[test]
    fn mcp_preview_reports_an_identity_that_exceeds_the_result_budget() {
        let directory = tempfile::TempDir::new().unwrap();
        let (_journal, store) = mcp_store(&directory);
        let text = "x".repeat(MAX_TOOL_RESULT_BYTES + 100);
        let attempt = ModelAttemptId::new("a".repeat(MAX_TOOL_RESULT_BYTES)).unwrap();
        let finished = finish_mcp_completion(
            mcp_completion(EffectOutcome::Failed, text),
            Some(&store),
            &attempt,
        )
        .unwrap();
        assert_eq!(finished.outcome(), EffectOutcome::Failed);
        assert!(finished.result().mcp_result().is_none());
        let (header, _) = finished
            .result()
            .content()
            .as_str()
            .split_once(MCP_PREVIEW_SEPARATOR)
            .unwrap();
        let header: Value = serde_json::from_str(header).unwrap();
        assert_eq!(header["source_available"], false);
        assert!(
            header["source_error"]
                .as_str()
                .unwrap()
                .contains("identity")
        );
        assert!(header.get("source_attempt_id").is_none());
    }

    #[test]
    fn maximum_skill_read_resource_and_path_fit_the_tool_result_limit() {
        let path = vec!["p".repeat(255); 16].join("/");
        let text = "x".repeat(codepursuit_extensions::SKILL_RESOURCE_MAX_BYTES);
        let content = skill_read_result_content(
            "personal",
            &path,
            &text,
            true,
            0,
            "sha256:0000000000000000000000000000000000000000000000000000000000000000",
            Some(codepursuit_extensions::SKILL_RESOURCE_MAX_BYTES as u64),
        );
        let result = ToolResult::text(
            content,
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .expect("reader's maximum resource and canonical path fit the result bound");

        assert!(result.content().as_str().len() <= MAX_TOOL_RESULT_BYTES);
    }

    #[test]
    fn text_only_browser_trace_keeps_its_final_request_and_json_encoding() {
        let trace = r#"{"events":[["POST","/api/orders",500]]}"#;
        for text in [
            trace.to_owned(),
            format!("{}{trace}", " ".repeat(MAX_TOOL_RESULT_BYTES - trace.len())),
        ] {
            let result = ToolResult::text(
                text.clone(),
                ToolResultSensitivity::Workspace,
                ToolResultInjectionBoundary::UntrustedExternal,
            )
            .unwrap();
            let returned = ToolHandlerReturn::new(
                EffectId::new("preview-network").unwrap(),
                EffectOutcome::Applied,
                result,
            );
            let kept = append_preview_notice(
                returned,
                &[],
                PreviewArtifactScanStatus::Complete,
                &[],
                Vec::new(),
            )
            .unwrap();
            assert_eq!(kept.result().content().as_str(), text);
        }
    }

    #[test]
    fn failed_artifact_scan_notice_keeps_the_applied_mcp_result() {
        let effect_id = EffectId::new("preview-artifact-scan").unwrap();
        let result = ToolResult::text(
            "browser action result",
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::UntrustedExternal,
        )
        .unwrap();
        let returned = ToolHandlerReturn::new(effect_id, EffectOutcome::Applied, result);

        let augmented = append_preview_notice(
            returned,
            &[],
            PreviewArtifactScanStatus::Failed,
            &[],
            Vec::new(),
        )
        .unwrap();

        assert_eq!(augmented.outcome(), EffectOutcome::Applied);
        assert!(
            augmented
                .result()
                .content()
                .as_str()
                .contains("browser action result")
        );
        assert!(
            augmented
                .result()
                .content()
                .as_str()
                .contains("Artifact inspection failed")
        );
    }

    #[test]
    fn preview_image_notice_preserves_tool_identity_and_result_boundaries() {
        assert_eq!(
            preview_image_sensitivity(ToolResultSensitivity::Public),
            ToolResultSensitivity::Workspace
        );
        assert_eq!(
            preview_image_sensitivity(ToolResultSensitivity::Sensitive),
            ToolResultSensitivity::Sensitive
        );
        let effect_id = EffectId::new("preview-image-result").unwrap();
        let mut result = ToolResult::text(
            "browser action result",
            ToolResultSensitivity::Sensitive,
            ToolResultInjectionBoundary::UntrustedExternal,
        )
        .unwrap();
        let output = codepursuit_protocol::ToolOutputReference {
            stream: codepursuit_protocol::ToolOutputStream::Stdout,
            digest: "0".repeat(64),
            stored_bytes: 4,
            head_bytes: 4,
            unavailable_bytes: 0,
        };
        result = result.with_output_references(vec![output.clone()]).unwrap();
        let returned = ToolHandlerReturn::new(effect_id.clone(), EffectOutcome::Applied, result);
        let image = ToolImageReference {
            digest: "a".repeat(64),
            size_bytes: 128,
            media_type: "image/png".to_owned(),
        };

        let augmented = append_preview_notice(
            returned,
            &["/private/previews/screen.png".to_owned()],
            PreviewArtifactScanStatus::Complete,
            &[],
            vec![image.clone()],
        )
        .unwrap();

        assert_eq!(augmented.effect_id(), &effect_id);
        assert_eq!(augmented.outcome(), EffectOutcome::Applied);
        assert_eq!(
            augmented.result().sensitivity(),
            ToolResultSensitivity::Sensitive
        );
        assert_eq!(
            augmented.result().injection_boundary(),
            ToolResultInjectionBoundary::UntrustedExternal
        );
        assert_eq!(augmented.result().output_references(), &[output]);
        assert_eq!(augmented.result().image_references(), &[image]);
        assert!(
            augmented
                .result()
                .content()
                .as_str()
                .contains("Attached 1 preview image")
        );
    }

    #[test]
    fn preview_notice_survives_a_full_original_text_result() {
        let effect_id = EffectId::new("preview-image-notice-limit").unwrap();
        let result = ToolResult::text(
            "x".repeat(MAX_TOOL_RESULT_BYTES),
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::UntrustedExternal,
        )
        .unwrap();
        let returned = ToolHandlerReturn::new(effect_id, EffectOutcome::Applied, result);

        let augmented = append_preview_notice(
            returned,
            &[],
            PreviewArtifactScanStatus::Complete,
            &["A preview screenshot changed during capture; its bytes were not attached."],
            Vec::new(),
        )
        .unwrap();

        assert!(augmented.result().len() <= MAX_TOOL_RESULT_BYTES);
        assert!(
            augmented
                .result()
                .content()
                .as_str()
                .contains("truncated to retain preview status")
        );
        assert!(
            augmented
                .result()
                .content()
                .as_str()
                .contains("changed during capture")
        );
        assert!(augmented.result().image_references().is_empty());
    }

    #[test]
    fn remote_mcp_outcome_uncertainty_is_preserved_after_dispatch() {
        let effect_id = EffectId::new("mcp-effect").unwrap();
        let reason = "response exceeded the local 1 MiB receive limit";
        let unknown = ProductEffectExecutor::failed_mcp_result(
            effect_id.clone(),
            McpError::RemoteOutcomeUnknown { detail: reason },
        )
        .unwrap();
        assert_eq!(unknown.outcome(), EffectOutcome::OutcomeUnknown);
        let saved_result = unknown.result().content().as_str();
        assert!(saved_result.contains(reason), "{saved_result}");
        assert!(
            saved_result.contains("manual recovery is required"),
            "{saved_result}"
        );

        let unauthorized = ProductEffectExecutor::failed_mcp_result(
            effect_id.clone(),
            McpError::RemoteUnauthorizedOutcomeUnknown,
        )
        .unwrap();
        assert_eq!(unauthorized.outcome(), EffectOutcome::OutcomeUnknown);

        let stdio_timeout = ProductEffectExecutor::failed_mcp_result(
            effect_id.clone(),
            McpError::StdioTimeoutBeforeDispatch,
        )
        .unwrap();
        assert_eq!(stdio_timeout.outcome(), EffectOutcome::Failed);
        assert!(
            stdio_timeout
                .result()
                .content()
                .as_str()
                .contains("before dispatch")
        );

        let preview_unknown = ProductEffectExecutor::failed_mcp_result(
            effect_id.clone(),
            McpError::PreviewOutcomeUnknown,
        )
        .unwrap();
        assert_eq!(preview_unknown.outcome(), EffectOutcome::OutcomeUnknown);

        let not_dispatched = ProductEffectExecutor::failed_mcp_auth_result(
            effect_id.clone(),
            McpOAuthError::RefreshUncertain,
        )
        .unwrap();
        assert_eq!(not_dispatched.outcome(), EffectOutcome::Failed);

        let cancelled =
            ProductEffectExecutor::failed_mcp_result(effect_id.clone(), McpError::RemoteCancelled)
                .unwrap();
        assert_eq!(cancelled.outcome(), EffectOutcome::Cancelled);

        let preview_cancelled = ProductEffectExecutor::failed_mcp_result(
            effect_id.clone(),
            McpError::ProcessTerminated(ProcessTermination::Cancelled),
        )
        .unwrap();
        assert_eq!(preview_cancelled.outcome(), EffectOutcome::Cancelled);

        let expired = ProductEffectExecutor::failed_mcp_result(
            effect_id,
            McpError::RemoteEgressExpired {
                expires_at_unix_ms: 1,
            },
        )
        .unwrap();
        assert_eq!(expired.outcome(), EffectOutcome::Failed);
    }
}
