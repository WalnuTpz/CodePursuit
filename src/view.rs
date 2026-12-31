use crate::{
    BUILTIN_TOOL_SCHEMA_VERSION, PROCESS_RUN_OPERATION, RuntimeSnapshot,
    UNMANAGED_PROCESS_MUTATION_COVERAGE, VERIFICATION_RUN_OPERATION, runtime_snapshot,
};
use codepursuit_core::{
    BUILTIN_TOOL_PRINCIPAL_ID_V1, EffectRecovery, ManagedMutationConflictReason,
    ManagedMutationRecoveryReason, ManagedMutationSettlement, ManagedMutationStatus,
    ModelAttemptOutcome, ModelAttemptState, ProviderDiagnostic, ProviderDiagnosticDisposition,
    ProviderFailureClass, ProviderTerminalCause, ProviderUsage, ResponseRejection,
    SemanticLedgerEntry, SessionState, TASK_PLAN_OPERATION, ToolEffectPhase, ToolPrincipalKind,
    TurnInputSource, USER_ASK_OPERATION, UsageFinality, UsageSource,
};
use codepursuit_protocol::{
    ApprovalDecision, ApprovalId, AssistantItemId, CanonicalToolOutcome, ContextEpoch,
    EffectDisposition, EffectId, EffectNotExecutedReason, EffectOutcome, EventSequence,
    LocalShellScope, ModelAttemptId, ReviewBranchTarget, ReviewComparisonMode,
    ReviewOutcomeCommittedPayload, ReviewStartedPayload, SessionId, ToolCallId,
    ToolNotExecutedReason, ToolResult, TurnId, WorkspaceId,
};
use codepursuit_storage::SqliteRuntimeJournal;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

const MAX_PROJECTED_MANAGED_MUTATIONS: usize = 24;

pub const PRODUCT_VIEW_SCHEMA_VERSION: u16 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AssistantItemIndex {
    Visible(usize),
    Empty(usize),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProductView {
    pub schema_version: u16,
    pub session_id: SessionId,
    pub cursor: EventSequence,
    pub runtime: RuntimeSnapshot,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permission_rules: Vec<PermissionRuleView>,
    pub background_tasks: Vec<BackgroundTaskView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_service_tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_anthropic_speed: Option<String>,
    pub current_attempt: Option<AttemptView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub previous_provider_retries: Vec<AttemptView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub previous_provider_continuations: Vec<AttemptView>,
    #[serde(skip)]
    pub(crate) attempt_diagnostics: Vec<(ModelAttemptId, Vec<ProviderDiagnosticView>)>,
    pub last_context: Option<ContextWindowView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_review: Option<PermissionReviewView>,
    pub ledger_entries: usize,
    pub items: Vec<ProductViewItem>,
    pub plan: Option<TaskPlanView>,
    pub(crate) managed_mutation_count: usize,
    pub(crate) managed_mutations: Vec<ManagedMutationView>,
    pub(crate) process_mutation_coverage: Option<ProcessMutationCoverageView>,
    #[serde(skip)]
    tool_indexes: HashMap<ToolKey, usize>,
    #[serde(skip)]
    approval_indexes: HashMap<ApprovalId, usize>,
    #[serde(skip)]
    permission_rule_sources: HashMap<ApprovalId, String>,
    // Only the live approval needs the two fields from the original proposal.
    #[serde(skip)]
    requested_process_scopes: HashMap<ApprovalId, String>,
    #[serde(skip)]
    assistant_indexes: HashMap<(TurnId, AssistantItemId), AssistantItemIndex>,
    #[serde(skip)]
    provider_observation_indexes: HashMap<ModelAttemptId, usize>,
    #[serde(skip)]
    empty_assistant_items: Vec<ProductViewContent>,
    #[serde(skip)]
    review_indexes: HashMap<TurnId, usize>,
    #[serde(skip)]
    local_shell_indexes: HashMap<TurnId, usize>,
}

impl ProductView {
    pub fn from_journal(journal: &SqliteRuntimeJournal) -> Self {
        let mut view = Self::new(
            journal.projection(),
            journal.ledger(),
            journal.last_event_sequence(),
        );
        view.set_requested_service_tier(
            journal
                .session_descriptor()
                .and_then(|descriptor| descriptor.service_tier()),
        );
        view.set_requested_anthropic_speed(
            journal
                .session_descriptor()
                .and_then(|descriptor| descriptor.anthropic_speed()),
        );
        // A journal-only reader can report the plan, but has no Owner timer.
        view.runtime.current_provider_retry = None;
        view.set_background_tasks(
            journal
                .list_background_process_tasks()
                .expect("background task projection is readable with the journal schema"),
        );
        view.set_background_research_tasks(
            journal
                .list_background_research_tasks()
                .expect("background research projection is readable with the journal schema"),
        );
        view.set_background_coding_tasks(
            journal
                .list_background_coding_tasks()
                .expect("background coding projection is readable with the journal schema"),
        );
        view
    }

    pub(crate) fn set_requested_service_tier(
        &mut self,
        tier: Option<&codepursuit_core::ProviderServiceTier>,
    ) {
        self.requested_service_tier = tier.map(|tier| tier.as_str().to_owned());
    }

    pub(crate) fn set_requested_anthropic_speed(
        &mut self,
        speed: Option<&codepursuit_core::ProviderSpeed>,
    ) {
        self.requested_anthropic_speed = speed.map(|speed| speed.as_str().to_owned());
    }

    pub fn current_turn_attempt_diagnostics(
        &self,
    ) -> &[(ModelAttemptId, Vec<ProviderDiagnosticView>)] {
        &self.attempt_diagnostics
    }

    pub(crate) fn assistant_content(
        &self,
        turn_id: &TurnId,
        assistant_item_id: &AssistantItemId,
    ) -> Option<&ProductViewContent> {
        let index = self
            .assistant_indexes
            .get(&(turn_id.clone(), assistant_item_id.clone()))?;
        let content = match index {
            AssistantItemIndex::Visible(index) => &self.items.get(*index)?.content,
            AssistantItemIndex::Empty(index) => self.empty_assistant_items.get(*index)?,
        };
        matches!(content, ProductViewContent::Assistant { .. }).then_some(content)
    }

    fn latest_turn_tool(&self, predicate: impl Fn(&ToolView) -> bool) -> Option<&ToolView> {
        let turn = self.runtime.turn.as_ref()?;
        for item in self.items.iter().rev() {
            match &item.content {
                ProductViewContent::Tool(tool)
                    if tool.turn_id == turn.turn_id && predicate(tool) =>
                {
                    return Some(tool);
                }
                ProductViewContent::User { turn_id, .. } if turn_id != &turn.turn_id => break,
                _ => {}
            }
        }
        None
    }

    pub(crate) fn unresolved_tool_guidance(&self) -> Option<String> {
        let tool = self.latest_turn_tool(|tool| tool.state == ToolViewState::OutcomeUnknown)?;
        let id = tool.tool_call_id.as_str();
        if crate::input::chinese_ui() {
            return Some(if tool.principal_kind == ToolPrincipalKindView::Mcp {
                format!(
                    "请先向 MCP 服务 {} 核对本地调用 {id} 的实际结果，再决定是否重试。",
                    tool.principal_id
                )
            } else {
                format!(
                    "请先核对 {} 的实际结果（本地调用 {id}），再决定是否重试。",
                    tool.operation
                )
            });
        }
        Some(if tool.principal_kind == ToolPrincipalKindView::Mcp {
            format!(
                "Verify local call {id} with MCP server {} before repeating it.",
                tool.principal_id
            )
        } else {
            format!(
                "Verify the actual result of {} (local call {id}) before repeating it.",
                tool.operation
            )
        })
    }

    fn confirmed_edit_guidance(&self) -> Option<String> {
        let tool = self.latest_turn_tool(|tool| {
            tool.state == ToolViewState::Succeeded
                && tool.operation == codepursuit_core::MANAGED_MUTATION_OPERATION_NAME_V1
        })?;
        Some(format!(
            "Last confirmed edit was {}. Check the file or /changes before requesting another edit.",
            crate::tool_output::tool_subject(tool)
        ))
    }

    pub(crate) fn current_dispatch_not_started_details(&self) -> Option<(String, &'static str)> {
        let (mut summary, guidance) = self
            .current_attempt
            .as_ref()?
            .dispatch_not_started_details()?;
        if let Some(edit) = self.confirmed_edit_guidance() {
            summary.push(' ');
            summary.push_str(&edit);
        }
        Some((summary, guidance))
    }

    pub(crate) fn provider_guidance(&self, cause: &ProviderTerminalCauseView) -> String {
        if !self.runtime.turn.as_ref().is_some_and(|turn| {
            matches!(
                turn.state,
                crate::SnapshotTurnState::Failed | crate::SnapshotTurnState::Interrupted
            )
        }) {
            return cause.guidance().to_owned();
        }
        let mut guidance = self
            .confirmed_edit_guidance()
            .map(|s| format!("{s} "))
            .unwrap_or_default();
        if matches!(cause, ProviderTerminalCauseView::AbnormalEof) {
            guidance.push_str("No tools ran from the unfinished response. ");
            if let Some(attempt) = &self.current_attempt
                && self.provider_observation(&attempt.attempt_id).is_some()
            {
                guidance.push_str("Use /partial to inspect the saved output. ");
            }
        }
        if let ProviderTerminalCauseView::Incomplete { reason } = cause
            && (reason.contains("output limit") || reason.contains("token limit"))
            && let Some(attempt) = &self.current_attempt
            && let Some(ProductViewContent::ProviderObservation { items, .. }) =
                self.provider_observation(&attempt.attempt_id)
            && items.iter().any(|item| item.retained_bytes > 0)
        {
            let attempt_id = serde_json::to_string(attempt.attempt_id.as_str())
                .expect("a string is always JSON serializable");
            guidance.push_str(&format!(
                "Unfinished tool proposals were not executed. Inspect saved text with /partial. To request the remaining work, use /partial continue {attempt_id} followed by your instructions."
            ));
            return guidance;
        }
        guidance.push_str(cause.guidance());
        guidance
    }

    pub(crate) fn tool_view(
        &self,
        turn_id: &TurnId,
        attempt_id: &ModelAttemptId,
        tool_call_id: &ToolCallId,
    ) -> Option<&ToolView> {
        match self.tool_content(turn_id, attempt_id, tool_call_id)? {
            ProductViewContent::Tool(tool) => Some(tool),
            _ => None,
        }
    }

    pub(crate) fn provider_observation(
        &self,
        attempt_id: &ModelAttemptId,
    ) -> Option<&ProductViewContent> {
        let index = self.provider_observation_indexes.get(attempt_id)?;
        Some(&self.items.get(*index)?.content)
    }

    pub(crate) fn tool_content(
        &self,
        turn_id: &TurnId,
        attempt_id: &ModelAttemptId,
        tool_call_id: &ToolCallId,
    ) -> Option<&ProductViewContent> {
        let index = self.tool_indexes.get(&ToolKey(
            turn_id.clone(),
            attempt_id.clone(),
            tool_call_id.clone(),
        ))?;
        Some(&self.items.get(*index)?.content)
    }

    pub(crate) fn new(
        projection: &SessionState,
        ledger: &[SemanticLedgerEntry],
        cursor: EventSequence,
    ) -> Self {
        let (managed_mutation_count, managed_mutations) = managed_mutation_views(projection);
        let mut view = Self {
            schema_version: PRODUCT_VIEW_SCHEMA_VERSION,
            session_id: projection.session_id().clone(),
            cursor,
            runtime: runtime_snapshot(projection),
            permission_rules: Vec::new(),
            background_tasks: Vec::new(),
            requested_service_tier: None,
            requested_anthropic_speed: None,
            current_attempt: attempt_view(projection),
            previous_provider_retries: previous_provider_retry_views(projection),
            previous_provider_continuations: previous_provider_continuation_views(projection),
            attempt_diagnostics: attempt_diagnostic_views(projection),
            last_context: None,
            permission_review: None,
            ledger_entries: 0,
            items: Vec::new(),
            plan: None,
            managed_mutation_count,
            managed_mutations,
            process_mutation_coverage: None,
            tool_indexes: HashMap::new(),
            approval_indexes: HashMap::new(),
            permission_rule_sources: HashMap::new(),
            requested_process_scopes: HashMap::new(),
            assistant_indexes: HashMap::new(),
            provider_observation_indexes: HashMap::new(),
            empty_assistant_items: Vec::new(),
            review_indexes: HashMap::new(),
            local_shell_indexes: HashMap::new(),
        };
        view.apply_new_entries(ledger);
        view.refresh_current_tools(projection);
        view
    }

    pub(crate) fn update(
        &mut self,
        projection: &SessionState,
        ledger: &[SemanticLedgerEntry],
        cursor: EventSequence,
    ) {
        assert_eq!(
            &self.session_id,
            projection.session_id(),
            "a ProductView belongs to one Session"
        );
        let turn_changed = self.runtime.turn.as_ref().map(|turn| &turn.turn_id)
            != projection.current_turn().map(|turn| turn.id());
        let attempt_changed = self
            .current_attempt
            .as_ref()
            .map(|attempt| &attempt.attempt_id)
            != projection.current_attempt().map(|attempt| attempt.id());
        self.apply_new_entries(ledger);
        self.cursor = cursor;
        self.runtime = runtime_snapshot(projection);
        self.current_attempt = attempt_view(projection);
        if turn_changed || attempt_changed {
            self.previous_provider_retries = previous_provider_retry_views(projection);
            self.previous_provider_continuations = previous_provider_continuation_views(projection);
        }
        self.attempt_diagnostics = attempt_diagnostic_views(projection);
        (self.managed_mutation_count, self.managed_mutations) = managed_mutation_views(projection);
        self.refresh_current_tools(projection);
    }

    pub(crate) fn set_permission_rules(
        &mut self,
        rules: Vec<PermissionRuleView>,
        sources: &[(ApprovalId, String)],
    ) {
        for approval_id in self.permission_rule_sources.keys() {
            if let Some(item_index) = self.approval_indexes.get(approval_id).copied()
                && let ProductViewContent::Tool(tool) = &mut self.items[item_index].content
                && let Some(approval) = &mut tool.approval
            {
                approval.permission_rule_id = None;
            }
        }
        self.permission_rule_sources = sources.iter().cloned().collect();
        for (approval_id, rule_id) in sources {
            let Some(item_index) = self.approval_indexes.get(approval_id).copied() else {
                continue;
            };
            let ProductViewContent::Tool(tool) = &mut self.items[item_index].content else {
                unreachable!("approval index points to a Tool view");
            };
            if let Some(approval) = &mut tool.approval
                && approval.decision == Some(ApprovalDecision::AllowOnce)
            {
                approval.permission_rule_id = Some(rule_id.clone());
            }
        }
        self.permission_rules = rules;
    }

    pub(crate) fn set_last_context(&mut self, context: Option<ContextWindowView>) {
        self.last_context = context;
    }

    pub(crate) fn set_background_tasks(
        &mut self,
        tasks: impl IntoIterator<Item = codepursuit_storage::BackgroundProcessTask>,
    ) {
        self.background_tasks = tasks.into_iter().map(BackgroundTaskView::from).collect();
        self.background_tasks
            .sort_by(|left, right| left.task_id.cmp(&right.task_id));
    }

    pub(crate) fn set_background_research_tasks(
        &mut self,
        tasks: impl IntoIterator<Item = codepursuit_storage::BackgroundResearchTask>,
    ) {
        self.background_tasks
            .extend(tasks.into_iter().map(|task| BackgroundTaskView {
                task_id: task.task_id,
                launch: None,
                state: task.state.as_str().to_owned(),
                ready: true,
                kind: "research".to_owned(),
                program: "read-only research".to_owned(),
                cwd: None,
                timeout_ms: 120_000,
                terminal_json: task.terminal_json,
                objective: Some(task.objective),
                child_session_id: Some(task.child_session_id),
                model: Some(task.model),
                effort: task.effort,
            }));
        self.background_tasks
            .sort_by(|left, right| left.task_id.cmp(&right.task_id));
    }

    pub(crate) fn set_background_coding_tasks(
        &mut self,
        tasks: impl IntoIterator<Item = codepursuit_storage::BackgroundCodingTask>,
    ) {
        self.background_tasks
            .extend(tasks.into_iter().map(|task| BackgroundTaskView {
                task_id: task.spec.task_id,
                launch: Some(BackgroundProcessLaunchView {
                    attempt_id: task.spec.attempt_id,
                    effect_id: task.spec.effect_id,
                }),
                state: task.state.as_str().to_owned(),
                ready: task.start_sequence.is_some(),
                kind: "coding".to_owned(),
                program: "isolated coding".to_owned(),
                cwd: None,
                timeout_ms: 600_000,
                terminal_json: task.terminal_json,
                objective: Some(task.spec.task),
                child_session_id: Some(task.spec.child_session_id),
                model: Some(task.spec.model),
                effort: task.spec.effort,
            }));
        self.background_tasks
            .sort_by(|left, right| left.task_id.cmp(&right.task_id));
    }

    pub(crate) fn set_permission_review(&mut self, review: Option<PermissionReviewView>) {
        self.permission_review = review;
    }

    fn apply_new_entries(&mut self, ledger: &[SemanticLedgerEntry]) {
        assert!(
            ledger.len() >= self.ledger_entries,
            "the durable Semantic Ledger is append-only"
        );
        for (index, entry) in ledger.iter().enumerate().skip(self.ledger_entries) {
            self.apply_entry(index, entry);
        }
        self.ledger_entries = ledger.len();
    }

    fn apply_entry(&mut self, index: usize, entry: &SemanticLedgerEntry) {
        let ledger_index = index as u64;
        match entry {
            SemanticLedgerEntry::UserInputAccepted {
                turn_id,
                source,
                input,
                attachments,
            } => {
                if *source == TurnInputSource::Goal {
                    return;
                }
                self.items.push(ProductViewItem {
                    ledger_index,
                    updated_at: ledger_index,
                    content: ProductViewContent::User {
                        turn_id: turn_id.clone(),
                        text: input.clone(),
                        attachments: attachments
                            .iter()
                            .map(|attachment| InputAttachmentView {
                                path: attachment.path().as_str().to_owned(),
                                media_type: attachment.blob().media_type().to_owned(),
                                size_bytes: attachment.blob().size_bytes(),
                                digest_sha256: attachment.blob().digest().to_lower_hex(),
                                line_start: attachment.line_range().map(|range| range.start()),
                                line_end: attachment.line_range().map(|range| range.end()),
                                image_origin: attachment.image_origin().map(Into::into),
                            })
                            .collect(),
                    },
                });
            }
            // The rejection is a Runtime observation, not a committed
            // conversation item. The current attempt projects it separately.
            SemanticLedgerEntry::ProviderResponseRejectionRecorded { .. } => {}
            SemanticLedgerEntry::ProviderOutputObserved {
                turn_id,
                attempt_id,
                observation,
            } => {
                self.provider_observation_indexes
                    .insert(attempt_id.clone(), self.items.len());
                self.items.push(ProductViewItem {
                    ledger_index,
                    updated_at: ledger_index,
                    content: ProductViewContent::ProviderObservation {
                        turn_id: turn_id.clone(),
                        attempt_id: attempt_id.clone(),
                        items: observation
                            .items()
                            .iter()
                            .map(|item| ProviderObservationItemView {
                                assistant_item_id: item.assistant_item_id().clone(),
                                observed_bytes: item.observed_bytes(),
                                retained_bytes: item.retained_bytes(),
                                truncated: item.truncated(),
                            })
                            .collect(),
                        omitted_items: observation.omitted_items(),
                        omitted_bytes: observation.omitted_bytes(),
                    },
                });
            }
            SemanticLedgerEntry::FinalAssistantItemCommitted {
                turn_id,
                attempt_id,
                assistant_item_id,
                text,
                ..
            } => {
                let content = ProductViewContent::Assistant {
                    turn_id: turn_id.clone(),
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: assistant_item_id.clone(),
                    text: text.clone(),
                };
                let key = (turn_id.clone(), assistant_item_id.clone());
                if text.is_empty() {
                    let index = self.empty_assistant_items.len();
                    self.empty_assistant_items.push(content);
                    self.assistant_indexes
                        .insert(key, AssistantItemIndex::Empty(index));
                } else {
                    let index = self.items.len();
                    self.items.push(ProductViewItem {
                        ledger_index,
                        updated_at: ledger_index,
                        content,
                    });
                    self.assistant_indexes
                        .insert(key, AssistantItemIndex::Visible(index));
                }
            }
            SemanticLedgerEntry::CanonicalToolIntentRecorded {
                turn_id,
                attempt_id,
                tool_call_id,
                intent,
                ..
            } => {
                if intent.principal().kind() == ToolPrincipalKind::Builtin
                    && intent.principal().id() == BUILTIN_TOOL_PRINCIPAL_ID_V1
                    && matches!(
                        intent.normalized_operation(),
                        PROCESS_RUN_OPERATION | VERIFICATION_RUN_OPERATION
                    )
                {
                    self.record_unmanaged_process_mutation();
                }
                let key = ToolKey(turn_id.clone(), attempt_id.clone(), tool_call_id.clone());
                let item_index = self.items.len();
                self.items.push(ProductViewItem {
                    ledger_index,
                    updated_at: ledger_index,
                    content: ProductViewContent::Tool(Box::new(ToolView {
                        turn_id: turn_id.clone(),
                        attempt_id: attempt_id.clone(),
                        tool_call_id: tool_call_id.clone(),
                        intent_digest: intent.digest().as_str().to_owned(),
                        principal_kind: principal_kind_view(intent.principal().kind()),
                        principal_id: intent.principal().id().to_owned(),
                        operation: intent.normalized_operation().to_owned(),
                        arguments: intent.normalized_arguments().to_owned(),
                        resources: intent.resources().to_vec(),
                        egress_destinations: intent.egress_destinations().to_vec(),
                        effects: intent
                            .effects()
                            .iter()
                            .map(|effect| ToolEffectView {
                                effect_id: effect.effect_id().clone(),
                                recovery: recovery_view(effect.recovery()),
                            })
                            .collect(),
                        approval: None,
                        state: ToolViewState::Pending,
                        outcome: None,
                    })),
                });
                self.tool_indexes.insert(key, item_index);
            }
            SemanticLedgerEntry::ToolProposalRejected {
                turn_id,
                attempt_id,
                tool_call_id,
                proposal,
                message,
            } => {
                self.items.push(ProductViewItem {
                    ledger_index,
                    updated_at: ledger_index,
                    content: ProductViewContent::ToolRejected {
                        turn_id: turn_id.clone(),
                        attempt_id: attempt_id.clone(),
                        tool_call_id: tool_call_id.clone(),
                        operation: proposal.name().to_owned(),
                        arguments: proposal.finalized_arguments().to_owned(),
                        message: message.clone(),
                    },
                });
            }
            SemanticLedgerEntry::ApprovalResolved {
                turn_id,
                attempt_id,
                tool_call_id,
                approval_id,
                decision,
                rejection_note,
                ..
            } => {
                let key = ToolKey(turn_id.clone(), attempt_id.clone(), tool_call_id.clone());
                let permission_rule_id = if *decision == ApprovalDecision::AllowOnce {
                    self.permission_rule_sources.get(approval_id).cloned()
                } else {
                    None
                };
                let tool = self.tool_mut(turn_id, attempt_id, tool_call_id, ledger_index);
                tool.approval = Some(ApprovalView {
                    approval_id: approval_id.clone(),
                    decision: Some(*decision),
                    rejection_note: rejection_note.clone(),
                    permission_rule_id,
                });
                let item_index = self
                    .tool_indexes
                    .get(&key)
                    .copied()
                    .expect("a resolved approval follows its Tool intent");
                self.approval_indexes
                    .insert(approval_id.clone(), item_index);
            }
            SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                turn_id,
                attempt_id,
                tool_call_id,
                outcome,
                ..
            } => {
                let plan_arguments = {
                    let tool = self.tool_mut(turn_id, attempt_id, tool_call_id, ledger_index);
                    tool.state = outcome_state(outcome);
                    tool.outcome = Some(outcome.clone());
                    (tool.state == ToolViewState::Succeeded
                        && tool.operation == TASK_PLAN_OPERATION
                        && tool_is_builtin(tool))
                    .then(|| tool.arguments.clone())
                };
                if let Some(arguments) = plan_arguments {
                    self.plan = Some(parse_task_plan(
                        &arguments,
                        turn_id,
                        attempt_id,
                        tool_call_id,
                    ));
                }
            }
            SemanticLedgerEntry::ContextSummaryCommitted { summary } => {
                self.items.push(ProductViewItem {
                    ledger_index,
                    updated_at: ledger_index,
                    content: ProductViewContent::ContextSummary {
                        context_epoch: summary.context_epoch(),
                        covered_ledger_entries: summary.covered_ledger_entries(),
                        text: summary.text().to_owned(),
                        usage: provider_usage_views(summary.usage()),
                        elapsed_millis: summary.elapsed_millis(),
                        diagnostics: provider_diagnostic_views(summary.diagnostics()),
                    },
                });
            }
            SemanticLedgerEntry::ReviewStarted { review } => {
                let item_index = self.items.len();
                self.items.push(ProductViewItem {
                    ledger_index,
                    updated_at: ledger_index,
                    content: ProductViewContent::Review(Box::new(review_view_started(review))),
                });
                self.review_indexes
                    .insert(review.turn_id.clone(), item_index);
            }
            SemanticLedgerEntry::ReviewOutcomeCommitted { review } => {
                let item_index = self
                    .review_indexes
                    .get(&review.turn_id)
                    .copied()
                    .expect("replayed review outcome has a durable review start");
                let item = &mut self.items[item_index];
                item.updated_at = ledger_index;
                let ProductViewContent::Review(review_view) = &mut item.content else {
                    unreachable!("review index points to a review item")
                };
                apply_review_outcome(review_view, review);
            }
            SemanticLedgerEntry::LocalShellStarted { shell } => {
                self.record_unmanaged_process_mutation();
                let item_index = self.items.len();
                self.items.push(ProductViewItem {
                    ledger_index,
                    updated_at: ledger_index,
                    content: ProductViewContent::LocalShell(Box::new(LocalShellView {
                        turn_id: shell.turn_id.clone(),
                        command: shell.command.clone(),
                        scope: shell.scope,
                        outcome: None,
                        result: None,
                    })),
                });
                self.local_shell_indexes
                    .insert(shell.turn_id.clone(), item_index);
            }
            SemanticLedgerEntry::LocalShellOutcomeCommitted { shell } => {
                let item_index = self
                    .local_shell_indexes
                    .get(&shell.turn_id)
                    .copied()
                    .expect("a local shell outcome follows its durable start");
                let item = &mut self.items[item_index];
                item.updated_at = ledger_index;
                let ProductViewContent::LocalShell(view) = &mut item.content else {
                    unreachable!("local shell index points to a local shell item")
                };
                view.outcome = Some(shell.outcome);
                view.result = shell.result.clone();
            }
        }
    }

    fn record_unmanaged_process_mutation(&mut self) {
        match self.process_mutation_coverage.as_mut() {
            Some(coverage) => coverage.durable_intents += 1,
            None => {
                self.process_mutation_coverage = Some(ProcessMutationCoverageView {
                    durable_intents: 1,
                    coverage: UNMANAGED_PROCESS_MUTATION_COVERAGE.to_owned(),
                });
            }
        }
    }

    fn tool_mut(
        &mut self,
        turn_id: &TurnId,
        attempt_id: &ModelAttemptId,
        tool_call_id: &ToolCallId,
        updated_at: u64,
    ) -> &mut ToolView {
        let item_index = self
            .tool_indexes
            .get(&ToolKey(
                turn_id.clone(),
                attempt_id.clone(),
                tool_call_id.clone(),
            ))
            .copied()
            .expect("a Tool outcome or approval follows its canonical intent");
        let item = &mut self.items[item_index];
        item.updated_at = updated_at;
        let ProductViewContent::Tool(tool) = &mut item.content else {
            unreachable!("the Tool index points to a Tool view")
        };
        tool
    }

    pub(crate) fn requested_process_scope(&self, id: &ApprovalId) -> Option<&str> {
        self.requested_process_scopes.get(id).map(String::as_str)
    }

    fn refresh_current_tools(&mut self, projection: &SessionState) {
        self.requested_process_scopes.clear();
        let Some(turn) = projection.current_turn() else {
            return;
        };
        let Some(attempt) = projection.current_attempt() else {
            return;
        };
        for state in attempt.tool_calls() {
            let Some(item_index) = self
                .tool_indexes
                .get(&ToolKey(
                    turn.id().clone(),
                    attempt.id().clone(),
                    state.tool_call_id().clone(),
                ))
                .copied()
            else {
                continue;
            };
            let permission_rule_id = state.approval().and_then(|approval| {
                (approval.decision() == Some(ApprovalDecision::AllowOnce))
                    .then(|| {
                        self.permission_rule_sources
                            .get(approval.approval_id())
                            .cloned()
                    })
                    .flatten()
            });
            let ProductViewContent::Tool(tool) = &mut self.items[item_index].content else {
                unreachable!("the Tool index points to a Tool view")
            };
            if let Some(approval) = state.approval() {
                tool.approval = Some(ApprovalView {
                    approval_id: approval.approval_id().clone(),
                    decision: approval.decision(),
                    rejection_note: approval.rejection_note().map(str::to_owned),
                    permission_rule_id,
                });
                self.approval_indexes
                    .insert(approval.approval_id().clone(), item_index);
            }
            if let Some(outcome) = state.committed_outcome() {
                tool.state = outcome_state(outcome);
                tool.outcome = Some(outcome.clone());
            } else if let Some(pending) = state.approval().filter(|a| a.decision().is_none()) {
                tool.state = ToolViewState::ApprovalPending;
                if crate::tool_output::is_process(tool) {
                    let arguments: serde_json::Value =
                        serde_json::from_str(state.proposal().finalized_arguments())
                            .expect("a planned process has valid JSON arguments");
                    let files = arguments["filesystem_scope"].as_str().unwrap_or("omitted");
                    let network = arguments["network_scope"].as_str().unwrap_or("omitted");
                    self.requested_process_scopes.insert(
                        pending.approval_id().clone(),
                        format!("Requested · Files: {files} · Network: {network}"),
                    );
                }
            } else if tool.operation == USER_ASK_OPERATION
                && state.effect().is_some_and(|effect| {
                    matches!(
                        effect.phase(),
                        ToolEffectPhase::Prepared
                            | ToolEffectPhase::OutcomeRecorded(EffectOutcome::Applied)
                    )
                })
            {
                tool.state = ToolViewState::UserInputPending;
            } else if state
                .effects()
                .iter()
                .any(|effect| effect.phase() == ToolEffectPhase::Started)
            {
                tool.state = ToolViewState::Running;
            } else if !state.effects().is_empty() {
                tool.state = ToolViewState::Prepared;
            }
        }
    }
}

/// Identifies the launch effect within the task's Session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackgroundProcessLaunchView {
    pub attempt_id: String,
    pub effect_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackgroundTaskView {
    pub task_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launch: Option<BackgroundProcessLaunchView>,
    pub state: String,
    pub ready: bool,
    pub kind: String,
    pub program: String,
    pub cwd: Option<String>,
    pub timeout_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal_json: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub objective: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub child_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

impl From<codepursuit_storage::BackgroundProcessTask> for BackgroundTaskView {
    fn from(task: codepursuit_storage::BackgroundProcessTask) -> Self {
        Self {
            task_id: task.task_id,
            launch: Some(BackgroundProcessLaunchView {
                attempt_id: task.attempt_id,
                effect_id: task.effect_id,
            }),
            state: task.state.as_str().to_owned(),
            ready: task.ready,
            kind: "process".to_owned(),
            program: task.program,
            cwd: task.cwd,
            timeout_ms: task.timeout_ms,
            terminal_json: task.terminal_json,
            objective: None,
            child_session_id: None,
            model: None,
            effort: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProductViewItem {
    pub ledger_index: u64,
    pub updated_at: u64,
    pub content: ProductViewContent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum ProductViewContent {
    User {
        turn_id: TurnId,
        text: String,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<InputAttachmentView>,
    },
    Assistant {
        turn_id: TurnId,
        attempt_id: ModelAttemptId,
        assistant_item_id: codepursuit_protocol::AssistantItemId,
        text: String,
    },
    ProviderObservation {
        turn_id: TurnId,
        attempt_id: ModelAttemptId,
        items: Vec<ProviderObservationItemView>,
        omitted_items: usize,
        omitted_bytes: usize,
    },
    Tool(Box<ToolView>),
    ToolRejected {
        turn_id: TurnId,
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        operation: String,
        arguments: String,
        message: String,
    },
    LocalShell(Box<LocalShellView>),
    ContextSummary {
        context_epoch: ContextEpoch,
        covered_ledger_entries: u64,
        text: String,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        usage: Vec<ProviderUsageView>,
        #[serde(skip_serializing_if = "Option::is_none")]
        elapsed_millis: Option<u64>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        diagnostics: Vec<ProviderDiagnosticView>,
    },
    Review(Box<ReviewView>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderObservationItemView {
    pub assistant_item_id: AssistantItemId,
    pub observed_bytes: usize,
    pub retained_bytes: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LocalShellView {
    pub turn_id: TurnId,
    pub command: String,
    pub scope: LocalShellScope,
    pub outcome: Option<EffectOutcome>,
    pub result: Option<ToolResult>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewView {
    pub turn_id: TurnId,
    pub workspace_id: WorkspaceId,
    pub target: String,
    pub task: String,
    pub scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_base: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<ReviewBranchTarget>,
    pub selected_paths: Vec<String>,
    pub child_session_id: SessionId,
    pub provider: String,
    pub model: String,
    pub state: ReviewStateView,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<ToolResult>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewStateView {
    Running,
    Completed,
    Cancelled,
    TimedOut,
    Failed,
    OutcomeUnknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InputAttachmentView {
    pub path: String,
    pub media_type: String,
    pub size_bytes: u64,
    pub digest_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_start: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_end: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_origin: Option<InputImageOriginView>,
}

/// Original PNG metadata and the recipe for the attached result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InputImageOriginView {
    pub original_digest_sha256: String,
    pub original_size_bytes: u64,
    pub original_media_type: String,
    pub original_width: u32,
    pub original_height: u32,
    pub transform: Option<InputImageTransformView>,
    pub result_width: u32,
    pub result_height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "version")]
pub enum InputImageTransformView {
    #[serde(rename = "v1")]
    V1 {
        crop: Option<InputImageCropView>,
        fit: Option<InputImageFitView>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct InputImageCropView {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct InputImageFitView {
    pub max_width: u32,
    pub max_height: u32,
}

impl From<&codepursuit_core::InputImageOrigin> for InputImageOriginView {
    fn from(origin: &codepursuit_core::InputImageOrigin) -> Self {
        Self {
            original_digest_sha256: origin.original_blob.digest().to_lower_hex(),
            original_size_bytes: origin.original_blob.size_bytes(),
            original_media_type: origin.original_blob.media_type().to_owned(),
            original_width: origin.original_width,
            original_height: origin.original_height,
            transform: origin
                .transform
                .map(|transform| InputImageTransformView::V1 {
                    crop: transform.crop.map(|crop| InputImageCropView {
                        x: crop.x,
                        y: crop.y,
                        width: crop.width,
                        height: crop.height,
                    }),
                    fit: transform.fit.map(|fit| InputImageFitView {
                        max_width: fit.max_width,
                        max_height: fit.max_height,
                    }),
                }),
            result_width: origin.result_width,
            result_height: origin.result_height,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolView {
    pub turn_id: TurnId,
    pub attempt_id: ModelAttemptId,
    pub tool_call_id: ToolCallId,
    pub intent_digest: String,
    pub principal_kind: ToolPrincipalKindView,
    pub principal_id: String,
    pub operation: String,
    pub arguments: String,
    pub resources: Vec<String>,
    pub egress_destinations: Vec<String>,
    pub effects: Vec<ToolEffectView>,
    pub approval: Option<ApprovalView>,
    pub state: ToolViewState,
    pub outcome: Option<CanonicalToolOutcome>,
}

#[derive(Deserialize)]
pub(crate) struct ResearchApprovalScope {
    #[serde(default)]
    pub(crate) web_urls: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) mcp_search_sources: Vec<ResearchMcpApprovalSource>,
}

#[derive(Deserialize)]
pub(crate) struct ResearchMcpApprovalSource {
    server: String,
    tool: String,
    authentication: String,
    endpoint: String,
}

impl ResearchMcpApprovalSource {
    pub(crate) fn disclosure(&self) -> String {
        format!(
            "server: {}; native tool: {}; authentication: {}; endpoint: {}",
            self.server, self.tool, self.authentication, self.endpoint
        )
    }
}

pub(crate) fn research_approval_scope(tool: &ToolView) -> ResearchApprovalScope {
    serde_json::from_str(&tool.arguments).expect("canonical research arguments remain valid JSON")
}

// A process has no list of remote endpoints. Its canonical resource records
// both effective scopes, with the ordinary Strong default left implicit.
pub(crate) fn process_scope(resources: &[String]) -> (&str, &str) {
    resources
        .iter()
        .find_map(|resource| {
            resource
                .strip_prefix("process_scope:filesystem=")?
                .split_once(":network=")
        })
        .unwrap_or(("workspace", "denied"))
}

pub(crate) fn process_scope_label(resources: &[String]) -> String {
    let (files, network) = process_scope(resources);
    let executor = if files == "host" {
        "Guarded Host"
    } else {
        "Strong"
    };
    format!("Effective · {executor} · Files: {files} · Network: {network}")
}

pub(crate) fn tool_risk_summary(tool: &ToolView) -> String {
    if crate::tool_output::is_terminal_input(tool) {
        return crate::input::ui_text(
            "Writing to this terminal may run commands, confirm prompts or change files. Input cannot be recalled.",
            "向该终端写入可能执行命令、确认提示或更改文件。输入发出后无法撤回。",
        )
        .to_owned();
    }
    if crate::tool_output::is_process(tool) && process_scope(&tool.resources).0 == "host" {
        let mut risk = "The command can access your host files, including readable credentials, and use your network. File changes are unmanaged.".to_owned();
        if tool.state == ToolViewState::ApprovalPending {
            risk.push_str(
                " For offline work, deny and request a separate Strong Workspace command.",
            );
        }
        return risk;
    }
    if tool.principal_kind == ToolPrincipalKindView::RuntimeSubagent
        && tool.operation == crate::coding_child::CODING_OPERATION
    {
        let arguments: serde_json::Value = serde_json::from_str(&tool.arguments)
            .expect("canonical coding arguments remain valid JSON");
        if arguments
            .get("background")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
        {
            let commit = arguments
                .get("base_commit")
                .and_then(serde_json::Value::as_str)
                .expect("background coding has a canonical base commit");
            return format!(
                "background coding in an isolated Workspace from commit {commit}; parent dirty and untracked files are excluded; commands use Strong Workspace scope with network denied; up to {} task model requests and {} minutes including preparation and approval waits; partial child changes remain if stopped",
                crate::coding_child::MAX_CODING_CHILD_REQUESTS,
                crate::coding_child::CODING_CHILD_TIMEOUT.as_secs() / 60,
            );
        }
        return format!(
            "coding child in the shared Workspace; managed edits, deletions, moves, and foreground commands use the current permission mode; up to {} task model requests including compaction, plus permission-review requests in Auto mode; {} minutes including waits; partial changes remain if stopped",
            crate::coding_child::MAX_CODING_CHILD_REQUESTS,
            crate::coding_child::CODING_CHILD_TIMEOUT.as_secs() / 60,
        );
    }
    if tool.principal_kind == ToolPrincipalKindView::RuntimeSubagent
        && tool.operation == crate::research::RESEARCH_OPERATION
    {
        let scope = research_approval_scope(tool);
        let mut summary = "read-only Workspace research; ".to_owned();
        if let Some(web_urls) = scope.web_urls.as_ref().filter(|urls| !urls.is_empty()) {
            summary.push_str(&format!(
                "{} selected web URLs may each be fetched repeatedly; ",
                web_urls.len()
            ));
        }
        if !scope.mcp_search_sources.is_empty() {
            summary.push_str("this task authorizes calls to each selected remote MCP tool with any values for all of its existing parameters; the child generates queries and other parameters and may call the tool multiple times; remote calls may change external service state; direct web fetches require separately selected web URLs; ");
        }
        if scope.mcp_search_sources.is_empty() {
            summary.push_str("up to 8 additional model requests to the configured Provider, 120 seconds; no editing or commands");
        } else {
            summary.push_str("up to 8 additional model requests to the configured Provider, 120 seconds total including connection setup; no Workspace editing or commands");
        }
        return summary;
    }
    if tool.principal_kind == ToolPrincipalKindView::Mcp && !tool.egress_destinations.is_empty() {
        return "remote MCP call; may change external service state".to_owned();
    }
    if tool.principal_kind == ToolPrincipalKindView::Mcp {
        return "local MCP call; may have side effects within the declared scope".to_owned();
    }
    let command = tool
        .resources
        .iter()
        .any(|resource| resource.starts_with("process:"));
    let managed_delete = tool
        .resources
        .iter()
        .any(|resource| resource.ends_with(":managed-delete"));
    let managed_move = tool
        .resources
        .iter()
        .any(|resource| resource.ends_with(":managed-move-source"));
    let managed_write = tool.resources.iter().any(|resource| {
        resource.ends_with(":managed-write")
            || (tool.operation == codepursuit_core::MANAGED_MUTATION_OPERATION_NAME_V1
                && !managed_delete)
    });
    let workspace_write = tool
        .resources
        .iter()
        .any(|resource| resource.ends_with(":write") || resource.ends_with(":read-write"));
    let mut summary = if command {
        "command execution; any Workspace mutations are unmanaged"
    } else if managed_delete {
        "managed Workspace file deletion"
    } else if managed_move {
        "managed Workspace file move"
    } else if managed_write {
        "managed Workspace modification"
    } else if workspace_write {
        "Workspace modification"
    } else {
        "read/data access within declared resources"
    }
    .to_owned();
    if !tool.egress_destinations.is_empty() {
        summary.push_str(" plus declared network egress");
    }
    summary
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ManagedMutationView {
    pub(crate) path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) destination: Option<String>,
    pub(crate) operation: String,
    pub(crate) status: String,
    pub(crate) settlement: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ProcessMutationCoverageView {
    pub(crate) durable_intents: usize,
    pub(crate) coverage: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolPrincipalKindView {
    Builtin,
    Skill,
    Hook,
    Mcp,
    Lsp,
    RuntimeSubagent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PermissionRuleView {
    pub id: String,
    pub source_approval_id: ApprovalId,
    pub source_turn_id: TurnId,
    pub principal_kind: ToolPrincipalKindView,
    pub principal_id: String,
    pub workspace_id: WorkspaceId,
    pub operation: String,
    pub arguments: String,
    pub resources: Vec<String>,
    pub egress_destinations: Vec<String>,
    pub effect_recovery: Vec<String>,
    pub lifetime: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolEffectView {
    pub effect_id: EffectId,
    pub recovery: EffectRecoveryView,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectRecoveryView {
    SafeRetry,
    RetryWithIdempotencyKey,
    ReconcileBeforeRetry,
    ManualRecovery,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ApprovalView {
    pub approval_id: ApprovalId,
    pub decision: Option<ApprovalDecision>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rejection_note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_rule_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolViewState {
    Pending,
    ApprovalPending,
    UserInputPending,
    Prepared,
    Running,
    Succeeded,
    Cancelled,
    TimedOut,
    Failed,
    OutcomeUnknown,
    Denied,
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AttemptView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_service_tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_speed: Option<String>,
    pub attempt_id: ModelAttemptId,
    pub outcome: Option<ModelAttemptOutcomeView>,
    pub terminal_cause: Option<ProviderTerminalCauseView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_at_unix_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_not_before_unix_ms: Option<u64>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_response_rejection"
    )]
    pub response_rejection: Option<ResponseRejection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dispatch_not_started: Option<DispatchNotStartedView>,
    pub usage: Vec<ProviderUsageView>,
    pub diagnostics: Vec<ProviderDiagnosticView>,
}

impl AttemptView {
    pub fn service_tier_status(&self) -> &str {
        self.processing_metadata_status(self.actual_service_tier.as_deref())
    }

    pub fn speed_status(&self) -> &str {
        self.processing_metadata_status(self.actual_speed.as_deref())
    }

    fn processing_metadata_status<'a>(&self, value: Option<&'a str>) -> &'a str {
        if self.dispatch_not_started.is_some()
            || matches!(
                self.terminal_cause,
                Some(ProviderTerminalCauseView::NotDispatched)
            )
        {
            "not sent"
        } else {
            value.unwrap_or("not reported")
        }
    }

    pub fn retry_plan_summary(&self) -> Option<String> {
        self.retry_at_unix_ms.map(|retry_at| {
            format!(
                "Retry 1/1 was planned no earlier than {}",
                retry_time_utc(retry_at)
            )
        })
    }

    pub fn response_rejection_details(&self) -> Option<(String, &'static str)> {
        self.response_rejection.map(|rejection| {
            (
                response_rejection_summary(rejection),
                response_rejection_guidance(rejection),
            )
        })
    }

    pub fn dispatch_not_started_details(&self) -> Option<(String, &'static str)> {
        self.dispatch_not_started
            .as_ref()
            .map(|fact| fact.details())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "DispatchNotStartedWire")]
pub struct DispatchNotStartedView {
    pub reason: String,
    pub truncated: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DispatchNotStartedWire {
    reason: String,
    truncated: bool,
}

impl TryFrom<DispatchNotStartedWire> for DispatchNotStartedView {
    type Error = &'static str;

    fn try_from(wire: DispatchNotStartedWire) -> Result<Self, Self::Error> {
        if wire.reason.len() > codepursuit_core::MAX_PROVIDER_DISPATCH_NOT_STARTED_REASON_BYTES {
            return Err("Provider dispatch-not-started reason exceeds 1024 bytes");
        }
        Ok(Self {
            reason: wire.reason,
            truncated: wire.truncated,
        })
    }
}

impl DispatchNotStartedView {
    pub fn details(&self) -> (String, &'static str) {
        let mut summary = "Not sent".to_owned();
        if !self.reason.is_empty() {
            summary.push_str(": ");
            summary.push_str(&self.reason);
        }
        if self.truncated {
            summary.push_str(" (reason truncated)");
        }
        (summary, "Correct the cause, then send a new message.")
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum ResponseRejectionWire {
    #[serde(rename = "replay_capacity_exceeded")]
    Replay {
        actual_bytes: usize,
        limit_bytes: usize,
    },
    #[serde(rename = "assistant_text_capacity_exceeded")]
    AssistantText {
        actual_bytes: usize,
        limit_bytes: usize,
    },
    #[serde(rename = "tool_arguments_capacity_exceeded")]
    ToolArguments {
        actual_bytes: usize,
        limit_bytes: usize,
    },
}

impl From<ResponseRejection> for ResponseRejectionWire {
    fn from(rejection: ResponseRejection) -> Self {
        match rejection {
            ResponseRejection::ReplayCapacityExceeded {
                actual_bytes,
                limit_bytes,
            } => Self::Replay {
                actual_bytes,
                limit_bytes,
            },
            ResponseRejection::AssistantTextCapacityExceeded {
                actual_bytes,
                limit_bytes,
            } => Self::AssistantText {
                actual_bytes,
                limit_bytes,
            },
            ResponseRejection::ToolArgumentsCapacityExceeded {
                actual_bytes,
                limit_bytes,
            } => Self::ToolArguments {
                actual_bytes,
                limit_bytes,
            },
        }
    }
}

impl From<ResponseRejectionWire> for ResponseRejection {
    fn from(rejection: ResponseRejectionWire) -> Self {
        match rejection {
            ResponseRejectionWire::Replay {
                actual_bytes,
                limit_bytes,
            } => Self::ReplayCapacityExceeded {
                actual_bytes,
                limit_bytes,
            },
            ResponseRejectionWire::AssistantText {
                actual_bytes,
                limit_bytes,
            } => Self::AssistantTextCapacityExceeded {
                actual_bytes,
                limit_bytes,
            },
            ResponseRejectionWire::ToolArguments {
                actual_bytes,
                limit_bytes,
            } => Self::ToolArgumentsCapacityExceeded {
                actual_bytes,
                limit_bytes,
            },
        }
    }
}

pub(crate) mod response_rejection_serde {
    use super::{Deserialize, ResponseRejection, ResponseRejectionWire};

    pub fn deserialize_optional<'de, D>(
        deserializer: D,
    ) -> Result<Option<ResponseRejection>, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        ResponseRejectionWire::deserialize(deserializer).map(|rejection| Some(rejection.into()))
    }
}

pub(crate) fn serialize_response_rejection<S>(
    rejection: &Option<ResponseRejection>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    rejection
        .map(ResponseRejectionWire::from)
        .serialize(serializer)
}

pub(crate) fn response_rejection_summary(rejection: ResponseRejection) -> String {
    match rejection {
        ResponseRejection::ReplayCapacityExceeded {
            actual_bytes,
            limit_bytes,
        } => format!(
            "Local response replay capacity exceeded: {actual_bytes} bytes (limit {limit_bytes} bytes; public response text plus native carrier, counted as UTF-8)"
        ),
        ResponseRejection::AssistantTextCapacityExceeded {
            actual_bytes,
            limit_bytes,
        } => format!(
            "Local assistant text item capacity exceeded: {actual_bytes} bytes (limit {limit_bytes} bytes; one public assistant text item, counted as UTF-8)"
        ),
        ResponseRejection::ToolArgumentsCapacityExceeded {
            actual_bytes,
            limit_bytes,
        } => format!(
            "Local tool argument capacity exceeded for one call. The JSON arguments used {actual_bytes} bytes (limit {limit_bytes} bytes in UTF-8)"
        ),
    }
}

pub(crate) fn response_rejection_guidance(rejection: ResponseRejection) -> &'static str {
    match rejection {
        ResponseRejection::ReplayCapacityExceeded { .. } => {
            "Ask for a shorter response or split the task, then send a new message. Tool proposals in the rejected response were not executed."
        }
        ResponseRejection::AssistantTextCapacityExceeded { .. } => {
            "Ask for a shorter response or split the task so each assistant text item stays within the limit, then send a new message. Tool proposals in the rejected response were not executed."
        }
        ResponseRejection::ToolArgumentsCapacityExceeded { .. } => {
            "Tool proposals in the rejected response were not executed. Send a new message asking for smaller arguments or separate tool calls."
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContextWindowView {
    pub attempt_id: ModelAttemptId,
    pub kind: ContextDispatchKindView,
    pub active: bool,
    pub compiled_bytes: usize,
    pub image_bytes: usize,
    pub budget_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_assessment: Option<ContextBudgetAssessmentView>,
    pub usage: Vec<ProviderUsageView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContextBudgetAssessmentView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport_limit_bytes: Option<usize>,
    pub image_limit_bytes: usize,
    pub text_item_limit_bytes: usize,
    pub replay_limit_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assistant_text_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replay_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_estimate_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub measured_prefix_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comparable_input_tokens: Option<u64>,
    pub estimated_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimate_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_ceiling: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_threshold: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_reserve: Option<u64>,
    pub reserve_source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_source: Option<String>,
    pub opaque_proxy_tokens: u64,
    pub images_unestimated: bool,
}

impl ContextBudgetAssessmentView {
    pub(crate) fn estimate_label(&self) -> &str {
        match self.estimate_source.as_deref() {
            Some("local_request_heuristic") => "Local request heuristic",
            Some("provider_input_plus_delta") => "Measured input + estimated additions",
            source => source.unwrap_or("unknown"),
        }
    }

    pub(crate) fn estimate_error(&self) -> String {
        if let Some(actual) = self.comparable_input_tokens.filter(|actual| *actual > 0) {
            let difference = i128::from(self.estimated_tokens) - i128::from(actual);
            return format!(
                "{difference:+} tokens ({:+.1}%)",
                difference as f64 * 100.0 / actual as f64
            );
        }
        if self.estimate_source.as_deref() == Some("local_request_heuristic")
            && !self.images_unestimated
            && self.opaque_proxy_tokens == 0
        {
            "uncalibrated".to_owned()
        } else {
            "unknown".to_owned()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PermissionReviewView {
    pub status: PermissionReviewStatusView,
    pub intent_digest: String,
    pub operation: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub usage: Vec<ProviderUsageView>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionReviewStatusView {
    Pending,
    Allowed,
    Denied,
    Uncertain,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextDispatchKindView {
    Turn,
    Compaction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelAttemptOutcomeView {
    Completed,
    Incomplete,
    Refused,
    Failed,
    Cancelled,
    OutcomeUnknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProviderTerminalCauseView {
    Incomplete {
        reason: String,
    },
    Refusal {
        reason: String,
    },
    Failure {
        class: ProviderFailureClassView,
        code: String,
        message: String,
    },
    NotDispatched,
    ProviderConfirmedCancellation,
    AbnormalEof,
    LocalTransportAbort,
    UnconfirmedCancellation,
    UnknownLifecycle {
        reason: String,
    },
}

impl ProviderTerminalCauseView {
    pub fn summary(&self) -> String {
        match self {
            Self::Incomplete { reason } => format!("incomplete: {reason}"),
            Self::Refusal { reason } => format!("refusal: {reason}"),
            Self::Failure {
                class,
                code,
                message,
            } => {
                let class = match class {
                    ProviderFailureClassView::Transport => "transport",
                    ProviderFailureClassView::Authentication => "authentication",
                    ProviderFailureClassView::RateLimit => "rate_limit",
                    ProviderFailureClassView::QuotaOrBilling => "quota_or_billing",
                    ProviderFailureClassView::Overload => "overload",
                    ProviderFailureClassView::InvalidRequest => "invalid_request",
                    ProviderFailureClassView::ContentOrSafetyFilter => "content_or_safety_filter",
                    ProviderFailureClassView::UnsupportedCapability => "unsupported_capability",
                    ProviderFailureClassView::ProviderError => "provider_error",
                };
                if code == class {
                    format!("{class}: {message}")
                } else {
                    format!("{class} {code}: {message}")
                }
            }
            Self::NotDispatched => "The Provider request was not sent.".to_owned(),
            Self::ProviderConfirmedCancellation => "provider_confirmed_cancellation".to_owned(),
            Self::AbnormalEof => {
                "The Provider connection ended before a complete response arrived.".to_owned()
            }
            Self::LocalTransportAbort => {
                "The local request was interrupted; the Provider's outcome is unconfirmed."
                    .to_owned()
            }
            Self::UnconfirmedCancellation => {
                "The request was interrupted without Provider confirmation.".to_owned()
            }
            Self::UnknownLifecycle { reason } => format!("Request stopped: {reason}"),
        }
    }

    pub(crate) fn guidance(&self) -> &'static str {
        match self {
            Self::Failure {
                class: ProviderFailureClassView::InvalidRequest,
                code,
                ..
            } if code == "context_length_exceeded" => {
                "Shorten the input or use /compact to summarize earlier turns, then send a new message."
            }
            Self::Failure {
                class: ProviderFailureClassView::InvalidRequest,
                code,
                ..
            } if code == "request_too_large" => {
                "Reduce large attachments or pasted content before sending again. Start a new Session if the earlier history is too large."
            }
            Self::Incomplete { reason } if reason.ends_with("context window was exceeded") => {
                "Unfinished tool proposals were not executed. Shorten the input or use /compact to summarize earlier turns, then ask for the remaining work."
            }
            Self::Failure {
                class: ProviderFailureClassView::Authentication,
                code,
                ..
            } if code == "loopback_access_denied" => {
                "Check that the local service allows unauthenticated access. If it requires a credential, configure an HTTPS connection in a new Session."
            }
            Self::Failure { class, .. } => match class {
                ProviderFailureClassView::Authentication => {
                    "Check the configured API credential and model access, then restart and resume this saved Session."
                }
                ProviderFailureClassView::RateLimit => {
                    "Wait for the Provider limit to reset before sending another message. Check the retry time if the service supplied one."
                }
                ProviderFailureClassView::QuotaOrBilling => {
                    "Check the Provider account's quota and billing before sending another message."
                }
                ProviderFailureClassView::Transport => {
                    "Check your connection and Provider endpoint, then send another message when ready."
                }
                ProviderFailureClassView::Overload | ProviderFailureClassView::ProviderError => {
                    "Check the Provider's service status before sending again."
                }
                ProviderFailureClassView::InvalidRequest => {
                    "Check the model ID and Provider API endpoint, then use /model to review available models. Also check the model's tool and attachment support before sending again."
                }
                ProviderFailureClassView::UnsupportedCapability => {
                    "Check the configured model's tool and attachment support; correct the request or configuration before sending again."
                }
                ProviderFailureClassView::ContentOrSafetyFilter => {
                    "Review the request and send a revised message if appropriate."
                }
            },
            Self::Incomplete { .. } => {
                "The response stopped before completion. Unfinished tool proposals were not executed. Send a follow-up describing what remains."
            }
            Self::Refusal { .. } => "Review the refusal and send a revised request if appropriate.",
            Self::NotDispatched => "Completed work remains saved; send a new message when ready.",
            Self::ProviderConfirmedCancellation => {
                "The Provider confirmed cancellation. Completed work remains saved; send a new message when ready."
            }
            Self::AbnormalEof
            | Self::LocalTransportAbort
            | Self::UnconfirmedCancellation
            | Self::UnknownLifecycle { .. } => {
                "The unconfirmed request is not retried automatically and may still be billed. Send a follow-up to continue in this Session."
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderFailureClassView {
    Transport,
    Authentication,
    RateLimit,
    QuotaOrBilling,
    Overload,
    InvalidRequest,
    ContentOrSafetyFilter,
    UnsupportedCapability,
    ProviderError,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderUsageView {
    pub source: UsageSourceView,
    pub finality: UsageFinalityView,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageSourceView {
    ProviderReported,
    LocalEstimate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageFinalityView {
    Provisional,
    Final,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderDiagnosticView {
    pub event_type: String,
    pub disposition: ProviderDiagnosticDispositionView,
}

impl ProviderDiagnosticView {
    pub fn human_summary(&self) -> String {
        if self.disposition == ProviderDiagnosticDispositionView::Informational {
            let summary = match self.event_type.as_str() {
                "anthropic.input_transformations.prefix_binding_mismatch" => Some(
                    "Anthropic service dropped preserved thinking blocks (prefix_binding_mismatch)",
                ),
                "anthropic.input_transformations.model_binding_mismatch" => Some(
                    "Anthropic service dropped preserved thinking blocks (model_binding_mismatch)",
                ),
                "https_transport.dns_resolution_failed" => Some(
                    "The Provider address could not be resolved. Check DNS and the configured endpoint, then inspect this attempt before resending.",
                ),
                "https_transport.dns_resolution_timeout" => Some(
                    "Provider DNS resolution timed out. Check network/DNS and the configured endpoint, then inspect this attempt before resending.",
                ),
                "https_transport.connection_timeout" => Some(
                    "The Provider connection timed out. Check connectivity and the configured endpoint, then inspect this attempt before resending.",
                ),
                "https_transport.request_timeout" => Some(
                    "The Provider request timed out. Check connectivity, then inspect this attempt before deciding whether to resend.",
                ),
                "https_transport.tls_failed" => Some(
                    "The Provider TLS handshake or certificate check failed. Check the endpoint, system clock, and trusted certificates, then inspect this attempt before deciding whether to resend.",
                ),
                "https_transport.connection_failed" => Some(
                    "The Provider connection failed. Check connectivity and the configured endpoint, then inspect this attempt before resending.",
                ),
                "https_transport.response_read_timeout" => Some(
                    "Reading the Provider response timed out. Check connectivity, then inspect this attempt before deciding whether to resend.",
                ),
                "https_transport.response_read_failed" => Some(
                    "The Provider response could not be read completely. Check connectivity, then inspect this attempt before deciding whether to resend.",
                ),
                "https_transport.failed" => Some(
                    "The Provider request could not be completed. Check the configured endpoint and connectivity, then inspect this attempt before deciding whether to resend.",
                ),
                _ => None,
            };
            if let Some(summary) = summary {
                return summary.to_owned();
            }
        }
        format!("Provider diagnostic observed ({})", self.event_type)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderDiagnosticDispositionView {
    Informational,
    IgnoredOptional,
    RejectedUnsafe,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaskPlanView {
    pub turn_id: TurnId,
    pub attempt_id: ModelAttemptId,
    pub tool_call_id: ToolCallId,
    pub explanation: Option<String>,
    pub steps: Vec<TaskPlanStepView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TaskPlanStepView {
    pub description: String,
    pub status: TaskPlanStepStatusView,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskPlanStepStatusView {
    Pending,
    InProgress,
    Completed,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskPlanWire {
    schema_version: u16,
    explanation: Option<String>,
    steps: Vec<TaskPlanStepView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ToolKey(TurnId, ModelAttemptId, ToolCallId);

pub(crate) fn review_commit_summary(head: &str, base: Option<&str>) -> String {
    let short_head: String = head.chars().take(12).collect();
    match base {
        Some(base) => {
            let short_base: String = base.chars().take(12).collect();
            format!("commit {short_head} · first parent {short_base}")
        }
        None => format!("commit {short_head} · root"),
    }
}

pub(crate) fn review_pinned_summary(
    branch: Option<&ReviewBranchTarget>,
    head: Option<&str>,
    base: Option<&str>,
) -> Option<String> {
    let head = if branch.is_some() {
        head.expect("branch review has a resolved head")
    } else {
        head?
    };
    Some(match branch {
        Some(branch) => {
            let short = |value: &str| value.chars().take(12).collect::<String>();
            match branch.comparison {
                ReviewComparisonMode::Exact => format!(
                    "branch exact · head {} {} · base {} {}",
                    branch.head_ref,
                    short(head),
                    branch.base_ref,
                    short(&branch.base_ref_commit),
                ),
                ReviewComparisonMode::MergeBase => format!(
                    "branch merge-base · head {} {} · base {} {} · ancestor {}",
                    branch.head_ref,
                    short(head),
                    branch.base_ref,
                    short(&branch.base_ref_commit),
                    short(base.expect("branch review has a resolved baseline")),
                ),
            }
        }
        None => review_commit_summary(head, base),
    })
}

fn review_view_started(review: &ReviewStartedPayload) -> ReviewView {
    ReviewView {
        turn_id: review.turn_id.clone(),
        workspace_id: review.workspace_id.clone(),
        target: review.target.clone(),
        task: review.task.clone(),
        scope: review.scope.clone(),
        resolved_base: review.resolved_base.clone(),
        resolved_head: review.resolved_head.clone(),
        branch: review.branch.clone(),
        selected_paths: review.selected_paths.clone(),
        child_session_id: review.child_session_id.clone(),
        provider: review.provider.clone(),
        model: review.model.clone(),
        state: ReviewStateView::Running,
        result: None,
    }
}

fn apply_review_outcome(view: &mut ReviewView, review: &ReviewOutcomeCommittedPayload) {
    view.state = review_state(review.outcome);
    view.result = review.result.clone();
}

fn review_state(outcome: EffectOutcome) -> ReviewStateView {
    match outcome {
        EffectOutcome::Applied => ReviewStateView::Completed,
        EffectOutcome::Cancelled => ReviewStateView::Cancelled,
        EffectOutcome::TimedOut => ReviewStateView::TimedOut,
        EffectOutcome::Failed => ReviewStateView::Failed,
        EffectOutcome::OutcomeUnknown => ReviewStateView::OutcomeUnknown,
    }
}

fn recovery_view(recovery: &EffectRecovery) -> EffectRecoveryView {
    match recovery {
        EffectRecovery::SafeRetry => EffectRecoveryView::SafeRetry,
        EffectRecovery::RetryWithIdempotencyKey(_) => EffectRecoveryView::RetryWithIdempotencyKey,
        EffectRecovery::ReconcileBeforeRetry => EffectRecoveryView::ReconcileBeforeRetry,
        EffectRecovery::ManualRecovery => EffectRecoveryView::ManualRecovery,
    }
}

fn managed_mutation_views(projection: &SessionState) -> (usize, Vec<ManagedMutationView>) {
    let total = projection.managed_mutations().len();
    let mut views = projection
        .managed_mutation_states()
        .rev()
        .take(MAX_PROJECTED_MANAGED_MUTATIONS)
        .map(|(record, status, settlement)| ManagedMutationView {
            path: record.relative_target().as_str().to_owned(),
            destination: record
                .move_destination()
                .map(|path| path.as_str().to_owned()),
            operation: record.operation().as_str().to_owned(),
            status: managed_mutation_status_label(status).to_owned(),
            settlement: settlement
                .map(managed_mutation_settlement_label)
                .map(str::to_owned),
        })
        .collect::<Vec<_>>();
    views.reverse();
    (total, views)
}

pub(crate) fn managed_mutation_status_label(status: ManagedMutationStatus) -> &'static str {
    match status {
        ManagedMutationStatus::Prepared => "prepared",
        ManagedMutationStatus::Applied => "applied",
        ManagedMutationStatus::Finalized => "finalized",
        ManagedMutationStatus::Conflict => "conflict",
        ManagedMutationStatus::RecoveryRequired => "recovery_required",
    }
}

pub(crate) fn managed_mutation_settlement_label(
    settlement: ManagedMutationSettlement,
) -> &'static str {
    match settlement {
        ManagedMutationSettlement::Conflict(ManagedMutationConflictReason::ExpectedBaseChanged) => {
            "expected_base_changed"
        }
        ManagedMutationSettlement::RecoveryRequired(
            ManagedMutationRecoveryReason::AtomicPublicationOutcomeUnknown,
        ) => "atomic_publication_outcome_unknown",
        ManagedMutationSettlement::RecoveryRequired(
            ManagedMutationRecoveryReason::DirectoryDurabilityUnknown,
        ) => "directory_durability_unknown",
        ManagedMutationSettlement::RecoveryRequired(
            ManagedMutationRecoveryReason::NamespaceChanged,
        ) => "namespace_changed",
        ManagedMutationSettlement::RecoveryRequired(
            ManagedMutationRecoveryReason::FilesystemOutcomeUnknown,
        ) => "filesystem_outcome_unknown",
    }
}

fn attempt_view(projection: &SessionState) -> Option<AttemptView> {
    projection.current_attempt().map(attempt_view_from_state)
}

fn attempt_view_from_state(attempt: &ModelAttemptState) -> AttemptView {
    AttemptView {
        actual_speed: attempt
            .terminal_detail()
            .and_then(|terminal| terminal.speed())
            .map(|speed| speed.as_str().to_owned()),
        actual_service_tier: attempt
            .terminal_detail()
            .and_then(|terminal| terminal.service_tier())
            .map(|tier| tier.as_str().to_owned()),
        attempt_id: attempt.id().clone(),
        outcome: attempt.outcome().map(model_attempt_outcome_view),
        terminal_cause: attempt
            .terminal_detail()
            .and_then(|terminal| terminal.cause())
            .map(terminal_cause_view),
        retry_at_unix_ms: attempt.retry_at_unix_ms(),
        retry_not_before_unix_ms: attempt
            .terminal_detail()
            .and_then(|terminal| terminal.cause())
            .and_then(|cause| match cause {
                ProviderTerminalCause::Failure(error) => error
                    .retry_advice()
                    .and_then(|advice| advice.not_before_unix_ms()),
                _ => None,
            }),
        response_rejection: attempt.response_rejection(),
        dispatch_not_started: attempt
            .dispatch_not_started()
            .map(|fact| DispatchNotStartedView {
                reason: fact.reason().to_owned(),
                truncated: fact.truncated(),
            }),
        usage: provider_usage_views(attempt.usage()),
        diagnostics: provider_diagnostic_views(attempt.diagnostics()),
    }
}

fn previous_provider_retry_views(projection: &SessionState) -> Vec<AttemptView> {
    projection
        .current_turn()
        .and_then(|turn| turn.attempts().split_last())
        .map(|(_, earlier)| {
            earlier
                .iter()
                .filter(|attempt| attempt.retry_at_unix_ms().is_some())
                .map(attempt_view_from_state)
                .collect()
        })
        .unwrap_or_default()
}

fn previous_provider_continuation_views(projection: &SessionState) -> Vec<AttemptView> {
    projection
        .current_turn()
        .and_then(|turn| turn.attempts().split_last())
        .map(|(_, earlier)| {
            earlier
                .iter()
                .filter(|attempt| {
                    attempt.retry_at_unix_ms().is_none()
                        && (attempt.continuation_offer().is_some()
                            || attempt.selected_checkpoint_attempt_id().is_some())
                })
                .map(|attempt| {
                    let mut view = attempt_view_from_state(attempt);
                    view.retry_not_before_unix_ms = None;
                    view.response_rejection = None;
                    view.dispatch_not_started = None;
                    view.diagnostics.clear();
                    view
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Format a Unix millisecond timestamp as a UTC calendar time.
pub(crate) fn retry_time_utc(unix_ms: u64) -> String {
    let seconds = unix_ms / 1_000;
    let days = seconds / 86_400;
    let shifted_days = days + 719_468;
    let era = shifted_days / 146_097;
    let day_of_era = shifted_days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    year += u64::from(month <= 2);
    let hour = seconds % 86_400 / 3_600;
    let minute = seconds % 3_600 / 60;
    let second = seconds % 60;
    let millisecond = unix_ms % 1_000;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{millisecond:03} UTC")
}

pub(crate) fn model_attempt_outcome_view(outcome: ModelAttemptOutcome) -> ModelAttemptOutcomeView {
    match outcome {
        ModelAttemptOutcome::Completed => ModelAttemptOutcomeView::Completed,
        ModelAttemptOutcome::Incomplete => ModelAttemptOutcomeView::Incomplete,
        ModelAttemptOutcome::Refused => ModelAttemptOutcomeView::Refused,
        ModelAttemptOutcome::Failed => ModelAttemptOutcomeView::Failed,
        ModelAttemptOutcome::Cancelled => ModelAttemptOutcomeView::Cancelled,
        ModelAttemptOutcome::OutcomeUnknown => ModelAttemptOutcomeView::OutcomeUnknown,
    }
}

fn attempt_diagnostic_views(
    projection: &SessionState,
) -> Vec<(ModelAttemptId, Vec<ProviderDiagnosticView>)> {
    projection
        .current_turn()
        .map(|turn| {
            turn.attempts()
                .iter()
                .filter_map(|attempt| {
                    let diagnostics = provider_diagnostic_views(attempt.diagnostics());
                    (!diagnostics.is_empty()).then_some((attempt.id().clone(), diagnostics))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn provider_diagnostic_views(diagnostics: &[ProviderDiagnostic]) -> Vec<ProviderDiagnosticView> {
    diagnostics
        .iter()
        .map(|diagnostic| ProviderDiagnosticView {
            event_type: diagnostic.event_type().to_owned(),
            disposition: match diagnostic.disposition() {
                ProviderDiagnosticDisposition::Informational => {
                    ProviderDiagnosticDispositionView::Informational
                }
                ProviderDiagnosticDisposition::IgnoredOptional => {
                    ProviderDiagnosticDispositionView::IgnoredOptional
                }
                ProviderDiagnosticDisposition::RejectedUnsafe => {
                    ProviderDiagnosticDispositionView::RejectedUnsafe
                }
            },
        })
        .collect()
}

pub(crate) fn provider_usage_views(usage: &[ProviderUsage]) -> Vec<ProviderUsageView> {
    usage
        .iter()
        .map(|usage| ProviderUsageView {
            source: match usage.source() {
                UsageSource::ProviderReported => UsageSourceView::ProviderReported,
                UsageSource::LocalEstimate => UsageSourceView::LocalEstimate,
            },
            finality: match usage.finality() {
                UsageFinality::Provisional => UsageFinalityView::Provisional,
                UsageFinality::Final => UsageFinalityView::Final,
            },
            input_tokens: usage.input_tokens(),
            output_tokens: usage.output_tokens(),
            cache_creation_input_tokens: usage.cache_creation_input_tokens(),
            cached_input_tokens: usage.cached_input_tokens(),
            reasoning_tokens: usage.reasoning_tokens(),
            total_tokens: usage.total_tokens(),
        })
        .collect()
}

pub(crate) fn terminal_cause_view(cause: &ProviderTerminalCause) -> ProviderTerminalCauseView {
    match cause {
        ProviderTerminalCause::Incomplete(reason) => ProviderTerminalCauseView::Incomplete {
            reason: reason.as_str().to_owned(),
        },
        ProviderTerminalCause::Refusal(reason) => ProviderTerminalCauseView::Refusal {
            reason: reason.as_str().to_owned(),
        },
        ProviderTerminalCause::Failure(error) => ProviderTerminalCauseView::Failure {
            class: failure_class_view(error.class()),
            code: error.code().to_owned(),
            message: error.message().to_owned(),
        },
        ProviderTerminalCause::NotDispatched => ProviderTerminalCauseView::NotDispatched,
        ProviderTerminalCause::ProviderConfirmedCancellation => {
            ProviderTerminalCauseView::ProviderConfirmedCancellation
        }
        ProviderTerminalCause::AbnormalEof => ProviderTerminalCauseView::AbnormalEof,
        ProviderTerminalCause::LocalTransportAbort => {
            ProviderTerminalCauseView::LocalTransportAbort
        }
        ProviderTerminalCause::UnconfirmedCancellation => {
            ProviderTerminalCauseView::UnconfirmedCancellation
        }
        ProviderTerminalCause::UnknownLifecycle(reason) => {
            ProviderTerminalCauseView::UnknownLifecycle {
                reason: reason.as_str().to_owned(),
            }
        }
    }
}

fn failure_class_view(class: ProviderFailureClass) -> ProviderFailureClassView {
    match class {
        ProviderFailureClass::Transport => ProviderFailureClassView::Transport,
        ProviderFailureClass::Authentication => ProviderFailureClassView::Authentication,
        ProviderFailureClass::RateLimit => ProviderFailureClassView::RateLimit,
        ProviderFailureClass::QuotaOrBilling => ProviderFailureClassView::QuotaOrBilling,
        ProviderFailureClass::Overload => ProviderFailureClassView::Overload,
        ProviderFailureClass::InvalidRequest => ProviderFailureClassView::InvalidRequest,
        ProviderFailureClass::ContentOrSafetyFilter => {
            ProviderFailureClassView::ContentOrSafetyFilter
        }
        ProviderFailureClass::UnsupportedCapability => {
            ProviderFailureClassView::UnsupportedCapability
        }
        ProviderFailureClass::ProviderError => ProviderFailureClassView::ProviderError,
    }
}

fn principal_kind_view(kind: ToolPrincipalKind) -> ToolPrincipalKindView {
    match kind {
        ToolPrincipalKind::Builtin => ToolPrincipalKindView::Builtin,
        ToolPrincipalKind::Skill => ToolPrincipalKindView::Skill,
        ToolPrincipalKind::Hook => ToolPrincipalKindView::Hook,
        ToolPrincipalKind::Mcp => ToolPrincipalKindView::Mcp,
        ToolPrincipalKind::Lsp => ToolPrincipalKindView::Lsp,
        ToolPrincipalKind::RuntimeSubagent => ToolPrincipalKindView::RuntimeSubagent,
    }
}

fn outcome_state(outcome: &CanonicalToolOutcome) -> ToolViewState {
    match outcome {
        CanonicalToolOutcome::Effect(effect) => effect_outcome_state(effect.outcome),
        CanonicalToolOutcome::Effects(effects) => {
            for effect in effects.effects() {
                match effect {
                    EffectDisposition::Observed(effect)
                        if effect.outcome != EffectOutcome::Applied =>
                    {
                        return effect_outcome_state(effect.outcome);
                    }
                    EffectDisposition::NotExecuted(effect)
                        if effect.reason == EffectNotExecutedReason::InterruptedBeforeStart =>
                    {
                        return ToolViewState::Interrupted;
                    }
                    EffectDisposition::Observed(_) | EffectDisposition::NotExecuted(_) => {}
                }
            }
            if effects
                .effects()
                .iter()
                .all(|effect| matches!(effect, EffectDisposition::Observed(outcome) if outcome.outcome == EffectOutcome::Applied))
            {
                ToolViewState::Succeeded
            } else {
                ToolViewState::Failed
            }
        }
        CanonicalToolOutcome::NotExecuted(outcome) => match &outcome.reason {
            ToolNotExecutedReason::AuthorizationDenied | ToolNotExecutedReason::ApprovalDenied => {
                ToolViewState::Denied
            }
            ToolNotExecutedReason::InterruptedBeforeStart => ToolViewState::Interrupted,
            ToolNotExecutedReason::ProposalRejected { .. } => ToolViewState::Failed,
        },
    }
}

fn effect_outcome_state(outcome: EffectOutcome) -> ToolViewState {
    match outcome {
        EffectOutcome::Applied => ToolViewState::Succeeded,
        EffectOutcome::Cancelled => ToolViewState::Cancelled,
        EffectOutcome::TimedOut => ToolViewState::TimedOut,
        EffectOutcome::Failed => ToolViewState::Failed,
        EffectOutcome::OutcomeUnknown => ToolViewState::OutcomeUnknown,
    }
}

fn tool_is_builtin(tool: &ToolView) -> bool {
    tool.principal_kind == ToolPrincipalKindView::Builtin
        && tool.principal_id == BUILTIN_TOOL_PRINCIPAL_ID_V1
        && tool.resources.is_empty()
        && tool.egress_destinations.is_empty()
}

fn parse_task_plan(
    arguments: &str,
    turn_id: &TurnId,
    attempt_id: &ModelAttemptId,
    tool_call_id: &ToolCallId,
) -> TaskPlanView {
    let wire: TaskPlanWire =
        serde_json::from_str(arguments).expect("a committed builtin task.plan is canonical JSON");
    assert_eq!(
        wire.schema_version, BUILTIN_TOOL_SCHEMA_VERSION,
        "a committed builtin task.plan uses the current schema"
    );
    TaskPlanView {
        turn_id: turn_id.clone(),
        attempt_id: attempt_id.clone(),
        tool_call_id: tool_call_id.clone(),
        explanation: wire.explanation,
        steps: wire.steps,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_core::{IntentDigest, PlannedEffect, ToolIntent, ToolPrincipal};
    use codepursuit_protocol::{
        CanonicalToolOutcome, EffectToolOutcome, ToolResult, ToolResultInjectionBoundary,
        ToolResultSensitivity, WorkspaceId,
    };

    fn id<T>(
        value: &str,
        make: impl FnOnce(String) -> Result<T, codepursuit_protocol::InvalidIdentifier>,
    ) -> T {
        make(value.to_owned()).unwrap()
    }

    #[test]
    fn user_attachment_projection_preserves_fixed_image_metadata() {
        use codepursuit_core::{
            CasBlobReferenceV1, CasSensitivity, InputAttachment, InputAttachmentPath,
            InputImageCropV1, InputImageFitV1, InputImageOrigin, InputImageTransformV1,
            Sha256Digest,
        };

        let blob = |byte, size, media_type| {
            CasBlobReferenceV1::new(
                Sha256Digest::from_bytes([byte; 32]),
                size,
                media_type,
                CasSensitivity::Workspace,
            )
            .unwrap()
        };
        let original = blob(1, 1200, "image/png");
        let result = blob(2, 500, "image/png");
        let origin = InputImageOrigin {
            original_blob: original.clone(),
            original_width: 512,
            original_height: 256,
            transform: Some(InputImageTransformV1 {
                crop: Some(InputImageCropV1 {
                    x: 7,
                    y: 8,
                    width: 300,
                    height: 200,
                }),
                fit: Some(InputImageFitV1 {
                    max_width: 150,
                    max_height: 100,
                }),
            }),
            result_width: 150,
            result_height: 100,
        };
        let fixed = InputAttachment::new_fixed_image(
            InputAttachmentPath::new("photo.png").unwrap(),
            result,
            origin,
        )
        .unwrap();
        let reset = InputAttachment::new_fixed_image(
            InputAttachmentPath::new("reset.png").unwrap(),
            original.clone(),
            InputImageOrigin {
                original_blob: original,
                original_width: 512,
                original_height: 256,
                transform: None,
                result_width: 512,
                result_height: 256,
            },
        )
        .unwrap();
        let ordinary = InputAttachment::new(
            InputAttachmentPath::new("note.txt").unwrap(),
            blob(3, 12, "text/plain"),
        )
        .unwrap();
        let ledger = vec![SemanticLedgerEntry::UserInputAccepted {
            turn_id: TurnId::new("fixed-image-turn").unwrap(),
            source: TurnInputSource::User,
            input: "look at this".to_owned(),
            attachments: vec![fixed, reset, ordinary],
        }];
        let projection = SessionState::new(SessionId::new("fixed-image-view").unwrap());
        let view = ProductView::new(&projection, &ledger, EventSequence(1));
        let json = serde_json::to_value(view).unwrap();
        let attachments = &json["items"][0]["content"]["value"]["attachments"];
        assert_eq!(json["schema_version"], 2);
        assert_eq!(attachments[0]["digest_sha256"], "02".repeat(32));
        assert_eq!(attachments[0]["size_bytes"], 500);
        assert_eq!(
            attachments[0]["image_origin"],
            serde_json::json!({
                "original_digest_sha256": "01".repeat(32),
                "original_size_bytes": 1200,
                "original_media_type": "image/png",
                "original_width": 512,
                "original_height": 256,
                "transform": {
                    "version": "v1",
                    "crop": {"x": 7, "y": 8, "width": 300, "height": 200},
                    "fit": {"max_width": 150, "max_height": 100},
                },
                "result_width": 150,
                "result_height": 100,
            })
        );
        assert!(attachments[1]["image_origin"]["transform"].is_null());
        assert_eq!(attachments[1]["digest_sha256"], "01".repeat(32));
        assert!(attachments[2].get("image_origin").is_none());
        assert_eq!(attachments[2]["media_type"], "text/plain");
    }

    #[test]
    fn usage_view_preserves_cache_creation_unknown_zero_and_reported_values() {
        let usage = ProviderUsage::new(
            UsageSource::ProviderReported,
            UsageFinality::Final,
            Some(23),
            Some(8),
            Some(4),
            None,
            Some(31),
        )
        .unwrap();
        let observations = [
            usage.clone(),
            usage
                .clone()
                .with_cache_creation_input_tokens(Some(0))
                .unwrap(),
            usage.with_cache_creation_input_tokens(Some(2)).unwrap(),
        ];
        let views = provider_usage_views(&observations);
        let json = serde_json::to_value(&views).unwrap();

        assert!(json[0].get("cache_creation_input_tokens").is_none());
        assert_eq!(json[1]["cache_creation_input_tokens"], 0);
        assert_eq!(json[2]["cache_creation_input_tokens"], 2);
        assert_eq!(json[2]["cached_input_tokens"], 4);
        assert_eq!(json[2]["input_tokens"], 23);
        assert_eq!(json[2]["total_tokens"], 31);
    }

    #[test]
    fn scheduled_retry_remains_on_original_attempt_after_next_attempt_and_rebuild() {
        use codepursuit_core::{
            ProviderRetryAdvice, ProviderTerminal, ReducerAction, ReducerCommand,
            SafeProviderError, reduce,
        };

        let apply = |state: &SessionState, action| {
            reduce(
                state,
                ReducerCommand {
                    expected_revision: state.revision(),
                    action,
                },
            )
            .unwrap()
            .into_state()
        };
        let mut state = SessionState::new(SessionId::new("retry-view-session").unwrap());
        let first = ModelAttemptId::new("failed-attempt").unwrap();
        state = apply(
            &state,
            ReducerAction::StartTurn {
                turn_id: TurnId::new("retry-view-turn").unwrap(),
            },
        );
        state = apply(
            &state,
            ReducerAction::StartModelAttempt {
                attempt_id: first.clone(),
            },
        );
        let error = SafeProviderError::new(
            ProviderFailureClass::Overload,
            "service_unavailable",
            "HTTP 503",
        )
        .unwrap()
        .with_retry_advice(ProviderRetryAdvice::new(Some(1_700_000_000_000)));
        state = apply(
            &state,
            ReducerAction::RecordProviderBatch {
                attempt_id: first.clone(),
                continuation_offer: None,
                observation: None,
                assistant_items: Vec::new(),
                proposals: Vec::new(),
                usage: Vec::new(),
                diagnostics: Vec::new(),
                terminal: ProviderTerminal::failed(error),
            },
        );
        state = apply(
            &state,
            ReducerAction::ScheduleProviderRetry {
                attempt_id: first.clone(),
                retry_at_unix_ms: 1_700_000_000_000,
            },
        );
        let mut view = ProductView::new(&state, &[], EventSequence(0));
        let waiting = serde_json::to_value(&view).unwrap();
        assert_eq!(waiting["current_attempt"]["outcome"], "failed");
        assert_eq!(waiting["current_attempt"]["usage"], serde_json::json!([]));
        assert_eq!(
            waiting["runtime"]["current_provider_retry"]["attempt_id"],
            "failed-attempt"
        );
        assert_eq!(
            waiting["runtime"]["current_provider_retry"]["terminal_cause"]["message"],
            "HTTP 503"
        );
        assert!(
            waiting["runtime"]
                .get("current_attempt_observation")
                .is_none()
        );

        let stopped = apply(&state, ReducerAction::FailTurn { reason: None });
        let stopped_view = ProductView::new(&stopped, &[], EventSequence(0));
        assert!(stopped_view.runtime.current_provider_retry.is_none());
        assert_eq!(
            stopped_view.current_attempt.unwrap().retry_at_unix_ms,
            Some(1_700_000_000_000)
        );

        state = apply(
            &state,
            ReducerAction::StartModelAttempt {
                attempt_id: ModelAttemptId::new("next-attempt").unwrap(),
            },
        );
        view.update(&state, &[], EventSequence(0));
        let after = serde_json::to_value(&view).unwrap();
        assert!(after["runtime"].get("current_provider_retry").is_none());
        assert_eq!(after["current_attempt"]["attempt_id"], "next-attempt");
        assert_eq!(
            after["previous_provider_retries"][0]["attempt_id"],
            "failed-attempt"
        );
        assert_eq!(after["previous_provider_retries"][0]["outcome"], "failed");
        assert_eq!(
            after["previous_provider_retries"][0]["retry_at_unix_ms"],
            1_700_000_000_000_u64
        );
        assert_eq!(
            after["previous_provider_retries"][0]["terminal_cause"]["message"],
            "HTTP 503"
        );
        assert_eq!(
            after["previous_provider_retries"][0]["usage"],
            serde_json::json!([])
        );
        let rebuilt = ProductView::new(&state, &[], EventSequence(0));
        assert_eq!(
            view.previous_provider_retries,
            rebuilt.previous_provider_retries
        );
    }

    #[test]
    fn continuation_attempts_survive_sqlite_replay_without_duplicating_retries() {
        use codepursuit_core::{
            CommittedAssistantItem, ProviderContinuationCheckpoint, ProviderContinuationInput,
            ProviderContinuationOffer, ProviderRetryAdvice, ProviderTerminal, ReducerAction,
            ReducerCommand, SafeProviderError, reduce,
        };
        use codepursuit_protocol::CommandId;

        fn commit(
            journal: &mut SqliteRuntimeJournal,
            command: &str,
            action: ReducerAction,
            ledger: Vec<SemanticLedgerEntry>,
        ) {
            let revision = journal.projection().revision();
            let reduction = reduce(
                journal.projection(),
                ReducerCommand {
                    expected_revision: revision,
                    action,
                },
            )
            .unwrap();
            journal
                .commit(
                    CommandId::new(command).unwrap(),
                    revision,
                    reduction,
                    ledger,
                )
                .unwrap();
        }

        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("session.db");
        let session = SessionId::new("native-view-session").unwrap();
        let turn = TurnId::new("native-view-turn").unwrap();
        let first = ModelAttemptId::new("native-view-first").unwrap();
        let retry = ModelAttemptId::new("native-view-retry").unwrap();
        let completed = ModelAttemptId::new("native-view-completed").unwrap();
        let follow_up = ModelAttemptId::new("native-view-follow-up").unwrap();
        let usage = |input, output| {
            ProviderUsage::new(
                UsageSource::ProviderReported,
                UsageFinality::Final,
                Some(input),
                Some(output),
                None,
                None,
                Some(input + output),
            )
            .unwrap()
        };
        let mut journal = SqliteRuntimeJournal::create(&database, session.clone()).unwrap();
        commit(
            &mut journal,
            "native-view-start",
            ReducerAction::StartTurn {
                turn_id: turn.clone(),
            },
            vec![SemanticLedgerEntry::UserInputAccepted {
                turn_id: turn.clone(),
                source: codepursuit_core::TurnInputSource::User,
                input: "read the file".to_owned(),
                attachments: Vec::new(),
            }],
        );
        commit(
            &mut journal,
            "native-view-first-start",
            ReducerAction::StartModelAttempt {
                attempt_id: first.clone(),
            },
            Vec::new(),
        );
        commit(
            &mut journal,
            "native-view-first-end",
            ReducerAction::RecordProviderBatch {
                attempt_id: first.clone(),
                continuation_offer: Some(ProviderContinuationOffer {
                    original_input: Some(
                        ProviderContinuationInput::new("private-request-marker".to_owned())
                            .unwrap(),
                    ),
                    checkpoint: ProviderContinuationCheckpoint::new(
                        "private-checkpoint-marker".to_owned(),
                    )
                    .unwrap(),
                }),
                observation: None,
                assistant_items: Vec::new(),
                proposals: Vec::new(),
                usage: vec![usage(3, 20)],
                diagnostics: Vec::new(),
                terminal: ProviderTerminal::incomplete("continuation").unwrap(),
            },
            Vec::new(),
        );
        commit(
            &mut journal,
            "native-view-retry-start",
            ReducerAction::StartNativeContinuation {
                attempt_id: retry.clone(),
                checkpoint_attempt_id: first.clone(),
            },
            Vec::new(),
        );
        let error = SafeProviderError::new(
            ProviderFailureClass::Overload,
            "service_unavailable",
            "HTTP 503",
        )
        .unwrap()
        .with_retry_advice(ProviderRetryAdvice::new(Some(1_700_000_000_000)));
        commit(
            &mut journal,
            "native-view-retry-end",
            ReducerAction::RecordProviderBatch {
                attempt_id: retry.clone(),
                continuation_offer: None,
                observation: None,
                assistant_items: Vec::new(),
                proposals: Vec::new(),
                usage: Vec::new(),
                diagnostics: Vec::new(),
                terminal: ProviderTerminal::failed(error),
            },
            Vec::new(),
        );
        commit(
            &mut journal,
            "native-view-retry-scheduled",
            ReducerAction::ScheduleProviderRetry {
                attempt_id: retry.clone(),
                retry_at_unix_ms: 1_700_000_000_000,
            },
            Vec::new(),
        );
        commit(
            &mut journal,
            "native-view-completed-start",
            ReducerAction::StartNativeContinuation {
                attempt_id: completed.clone(),
                checkpoint_attempt_id: first,
            },
            Vec::new(),
        );
        let assistant_id = AssistantItemId::new("native-view-assistant").unwrap();
        commit(
            &mut journal,
            "native-view-completed-end",
            ReducerAction::RecordProviderBatch {
                attempt_id: completed.clone(),
                continuation_offer: None,
                observation: None,
                assistant_items: vec![
                    CommittedAssistantItem::new(assistant_id.clone(), "merged result").unwrap(),
                ],
                proposals: Vec::new(),
                usage: vec![usage(4, 5)],
                diagnostics: Vec::new(),
                terminal: ProviderTerminal::completed(),
            },
            vec![SemanticLedgerEntry::FinalAssistantItemCommitted {
                turn_id: turn,
                attempt_id: completed,
                assistant_item_id: assistant_id,
                text: "merged result".to_owned(),
                continuation: None,
            }],
        );
        let mut incremental = ProductView::from_journal(&journal);
        commit(
            &mut journal,
            "native-view-follow-up-start",
            ReducerAction::StartModelAttempt {
                attempt_id: follow_up,
            },
            Vec::new(),
        );
        incremental.update(
            journal.projection(),
            journal.ledger(),
            journal.last_event_sequence(),
        );
        let before = ProductView::from_journal(&journal);
        assert_eq!(
            incremental.previous_provider_continuations,
            before.previous_provider_continuations
        );
        assert_eq!(
            incremental.previous_provider_retries,
            before.previous_provider_retries
        );
        assert_eq!(journal.replay().unwrap().projection, *journal.projection());
        let encoded = serde_json::to_value(&before).unwrap();
        assert_eq!(
            encoded["previous_provider_continuations"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            encoded["previous_provider_continuations"][0]["attempt_id"],
            "native-view-first"
        );
        assert_eq!(
            encoded["previous_provider_continuations"][0]["outcome"],
            "incomplete"
        );
        assert_eq!(
            encoded["previous_provider_continuations"][0]["usage"][0]["output_tokens"],
            20
        );
        assert_eq!(
            encoded["previous_provider_continuations"][1]["attempt_id"],
            "native-view-completed"
        );
        assert_eq!(
            encoded["previous_provider_continuations"][1]["outcome"],
            "completed"
        );
        assert_eq!(
            encoded["previous_provider_retries"][0]["attempt_id"],
            "native-view-retry"
        );
        let serialized = encoded.to_string();
        assert!(!serialized.contains("private-request-marker"));
        assert!(!serialized.contains("private-checkpoint-marker"));
        drop(journal);
        let reopened = SqliteRuntimeJournal::open_read_only(&database, session).unwrap();
        let after = ProductView::from_journal(&reopened);
        assert_eq!(
            after.previous_provider_continuations,
            before.previous_provider_continuations
        );
        assert_eq!(
            after.previous_provider_retries,
            before.previous_provider_retries
        );
        assert_eq!(after.current_attempt, before.current_attempt);
    }

    #[test]
    fn provider_observation_projects_metadata_without_becoming_an_assistant() {
        use codepursuit_core::{ObservedAssistantItemMetadata, ProviderOutputObservationMetadata};
        let state = SessionState::new(SessionId::new("observed-view-session").unwrap());
        let turn_id = TurnId::new("original-turn").unwrap();
        let attempt_id = ModelAttemptId::new("original-attempt").unwrap();
        let item_id = AssistantItemId::new("original-item").unwrap();
        let ledger = vec![SemanticLedgerEntry::ProviderOutputObserved {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            observation: ProviderOutputObservationMetadata::new(
                vec![ObservedAssistantItemMetadata::new(item_id, 60, 40).unwrap()],
                1,
                12,
            )
            .unwrap(),
        }];
        let mut view = ProductView::new(&state, &[], EventSequence(0));
        view.update(&state, &ledger, EventSequence(1));
        let json = serde_json::to_value(&view.items[0].content).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "kind": "provider_observation",
                "value": {
                    "turn_id": "original-turn", "attempt_id": "original-attempt",
                    "items": [{"assistant_item_id": "original-item", "observed_bytes": 60,
                               "retained_bytes": 40, "truncated": true}],
                    "omitted_items": 1, "omitted_bytes": 12
                }
            })
        );
        assert!(
            view.assistant_content(&turn_id, &AssistantItemId::new("original-item").unwrap())
                .is_none()
        );
        assert_eq!(view, ProductView::new(&state, &ledger, EventSequence(1)));
    }

    #[test]
    fn retry_time_displays_utc_calendar_time() {
        assert_eq!(retry_time_utc(0), "1970-01-01 00:00:00.000 UTC");
        assert_eq!(
            retry_time_utc(1_700_000_000_123),
            "2023-11-14 22:13:20.123 UTC"
        );
        assert_eq!(
            retry_time_utc(1_709_164_800_000),
            "2024-02-29 00:00:00.000 UTC"
        );
    }

    #[test]
    fn rejected_response_projects_remote_completion_and_usage_with_the_failed_turn() {
        assert_rejected_response_projects_remote_completion_and_usage_with_the_failed_turn(
            ResponseRejection::ReplayCapacityExceeded {
                actual_bytes: 262_699,
                limit_bytes: 262_144,
            },
            serde_json::json!({
                "kind": "replay_capacity_exceeded",
                "actual_bytes": 262_699,
                "limit_bytes": 262_144,
            }),
        );
    }

    #[test]
    fn tool_argument_capacity_rejection_projects_and_round_trips_wire() {
        let wire = serde_json::json!({
            "kind": "tool_arguments_capacity_exceeded",
            "actual_bytes": 65_537,
            "limit_bytes": 65_536,
        });
        let rejection = ResponseRejection::ToolArgumentsCapacityExceeded {
            actual_bytes: 65_537,
            limit_bytes: 65_536,
        };
        assert_rejected_response_projects_remote_completion_and_usage_with_the_failed_turn(
            rejection,
            wire.clone(),
        );
        let decoded: ResponseRejectionWire = serde_json::from_value(wire).unwrap();
        assert_eq!(ResponseRejection::from(decoded), rejection);
        let summary = response_rejection_summary(rejection);
        assert!(summary.contains("tool argument"));
        assert!(summary.contains("65537 bytes (limit 65536 bytes"));
        assert!(response_rejection_guidance(rejection).contains("not executed"));
    }

    #[test]
    fn assistant_text_capacity_rejection_projects_and_round_trips_wire() {
        let rejection = ResponseRejection::AssistantTextCapacityExceeded {
            actual_bytes: 65_537,
            limit_bytes: 65_536,
        };
        let wire = serde_json::json!({
            "kind": "assistant_text_capacity_exceeded",
            "actual_bytes": 65_537,
            "limit_bytes": 65_536,
        });
        assert_rejected_response_projects_remote_completion_and_usage_with_the_failed_turn(
            rejection,
            wire.clone(),
        );

        let observation = crate::interface::CurrentAttemptObservation {
            attempt_id: id("text-capacity-attempt", ModelAttemptId::new),
            outcome: Some(ModelAttemptOutcomeView::Completed),
            response_rejection: Some(rejection),
            dispatch_not_started: None,
        };
        let encoded = serde_json::to_value(&observation).unwrap();
        assert_eq!(encoded["outcome"], "completed");
        assert_eq!(encoded["response_rejection"], wire);
        assert_eq!(
            serde_json::from_value::<crate::interface::CurrentAttemptObservation>(encoded).unwrap(),
            observation
        );
        let (summary, guidance) = observation.response_rejection_details().unwrap();
        assert!(summary.contains("assistant text item"));
        assert!(summary.contains("65537 bytes"));
        assert!(summary.contains("limit 65536 bytes"));
        assert!(!summary.contains("replay"));
        assert!(!summary.contains("carrier"));
        assert!(guidance.contains("each assistant text item"));
        assert!(guidance.contains("split the task"));
        assert!(guidance.contains("not executed"));
    }

    fn assert_rejected_response_projects_remote_completion_and_usage_with_the_failed_turn(
        rejection: ResponseRejection,
        expected_wire: serde_json::Value,
    ) {
        use codepursuit_core::{ProviderTerminal, ReducerAction, ReducerCommand, reduce};

        let session_id = id("response-capacity-session", SessionId::new);
        let turn_id = id("response-capacity-turn", TurnId::new);
        let attempt_id = id("response-capacity-attempt", ModelAttemptId::new);
        let mut state = SessionState::new(session_id);
        let mut view = ProductView::new(&state, &[], EventSequence(0));

        let apply = |state: &SessionState, action| {
            reduce(
                state,
                ReducerCommand {
                    expected_revision: state.revision(),
                    action,
                },
            )
            .unwrap()
            .into_state()
        };
        state = apply(&state, ReducerAction::StartTurn { turn_id });
        state = apply(
            &state,
            ReducerAction::StartModelAttempt {
                attempt_id: attempt_id.clone(),
            },
        );
        view.update(&state, &[], EventSequence(0));
        assert!(
            serde_json::to_value(&view).unwrap()["current_attempt"]
                .get("response_rejection")
                .is_none()
        );
        state = apply(
            &state,
            ReducerAction::RecordRejectedProviderBatch {
                attempt_id,
                usage: vec![
                    ProviderUsage::new(
                        UsageSource::ProviderReported,
                        UsageFinality::Final,
                        Some(20),
                        Some(30_000),
                        None,
                        None,
                        Some(30_020),
                    )
                    .unwrap(),
                ],
                diagnostics: Vec::new(),
                terminal: ProviderTerminal::completed(),
                rejection,
            },
        );

        view.update(&state, &[], EventSequence(0));
        let json = serde_json::to_value(&view).unwrap();
        assert_eq!(json["runtime"]["turn"]["state"], "failed");
        assert_eq!(json["current_attempt"]["outcome"], "completed");
        assert_eq!(
            json["current_attempt"]["terminal_cause"],
            serde_json::Value::Null
        );
        assert_eq!(json["current_attempt"]["usage"][0]["total_tokens"], 30_020);
        assert_eq!(json["current_attempt"]["response_rejection"], expected_wire);
        assert!(view.items.is_empty());

        let rebuilt_view = ProductView::new(&state, &[], EventSequence(0));
        assert_eq!(view.current_attempt, rebuilt_view.current_attempt);
    }

    #[test]
    fn response_rejection_ledger_does_not_create_conversation_content() {
        let session_id = id("response-ledger-session", SessionId::new);
        let turn_id = id("response-ledger-turn", TurnId::new);
        let projection = SessionState::new(session_id);
        let mut ledger = vec![SemanticLedgerEntry::ProviderResponseRejectionRecorded {
            turn_id: turn_id.clone(),
            attempt_id: id("response-ledger-attempt", ModelAttemptId::new),
            rejection: ResponseRejection::ReplayCapacityExceeded {
                actual_bytes: 262_699,
                limit_bytes: 262_144,
            },
        }];
        let mut view = ProductView::new(&projection, &ledger, EventSequence(0));
        assert_eq!(view.ledger_entries, 1);
        assert!(view.items.is_empty());

        ledger.push(SemanticLedgerEntry::UserInputAccepted {
            turn_id,
            source: TurnInputSource::User,
            input: "continue with a smaller response".to_owned(),
            attachments: Vec::new(),
        });
        view.update(&projection, &ledger, EventSequence(0));
        assert_eq!(view.ledger_entries, 2);
        assert_eq!(view.items.len(), 1);
        assert_eq!(view.items[0].ledger_index, 1);
        assert!(matches!(
            &view.items[0].content,
            ProductViewContent::User { text, .. } if text == "continue with a smaller response"
        ));
        view.update(&projection, &ledger, EventSequence(0));
        assert_eq!(view.items.len(), 1);
    }

    #[test]
    fn invalid_request_guidance_points_to_model_id_endpoint_and_model_picker() {
        let cause = ProviderTerminalCauseView::Failure {
            class: ProviderFailureClassView::InvalidRequest,
            code: "invalid_request".to_owned(),
            message: "resource not found".to_owned(),
        };

        let guidance = cause.guidance();

        assert!(guidance.contains("model ID"), "{guidance}");
        assert!(guidance.contains("Provider API endpoint"), "{guidance}");
        assert!(guidance.contains("/model"), "{guidance}");
        assert!(!guidance.contains("retry automatically"), "{guidance}");
    }

    #[test]
    fn undispatched_provider_cause_reports_a_local_unsent_request() {
        let cause = terminal_cause_view(&ProviderTerminalCause::NotDispatched);
        assert_eq!(
            serde_json::to_value(&cause).unwrap(),
            serde_json::json!({"kind": "not_dispatched"})
        );
        assert_eq!(cause.summary(), "The Provider request was not sent.");
        assert!(!cause.guidance().contains("billed"));
    }

    #[test]
    fn managed_mutation_view_serializes_move_destination_additively() {
        let moved = ManagedMutationView {
            path: "source.txt".to_owned(),
            destination: Some("destination.txt".to_owned()),
            operation: "move".to_owned(),
            status: "finalized".to_owned(),
            settlement: None,
        };
        let moved = serde_json::to_value(moved).unwrap();
        assert_eq!(moved["path"], "source.txt");
        assert_eq!(moved["destination"], "destination.txt");
        assert_eq!(moved["operation"], "move");

        let ordinary = ManagedMutationView {
            path: "written.txt".to_owned(),
            destination: None,
            operation: "replace".to_owned(),
            status: "finalized".to_owned(),
            settlement: None,
        };
        let ordinary = serde_json::to_value(ordinary).unwrap();
        assert!(ordinary.get("destination").is_none());
        assert_eq!(PRODUCT_VIEW_SCHEMA_VERSION, 2);
    }

    #[test]
    fn approval_projection_retains_the_exact_rejection_note() {
        let session_id = id("note-view-session", SessionId::new);
        let turn_id = id("note-view-turn", TurnId::new);
        let attempt_id = id("note-view-attempt", ModelAttemptId::new);
        let tool_call_id = id("note-view-tool", ToolCallId::new);
        let approval_id = id("note-view-approval", codepursuit_protocol::ApprovalId::new);
        let effect_id = id("note-view-effect", EffectId::new);
        let intent = ToolIntent::new(
            tool_call_id.clone(),
            ToolPrincipal::new(
                ToolPrincipalKind::Builtin,
                BUILTIN_TOOL_PRINCIPAL_ID_V1,
                id("note-view-workspace", WorkspaceId::new),
            )
            .unwrap(),
            crate::WORKSPACE_WRITE_OPERATION,
            r#"{"schema_version":1,"path":"src/main.rs","content":"fn main() {}"}"#,
            vec!["workspace:src/main.rs:write".to_owned()],
            Vec::new(),
            vec![PlannedEffect::new(effect_id, EffectRecovery::SafeRetry)],
        )
        .unwrap();
        let ledger = vec![
            SemanticLedgerEntry::CanonicalToolIntentRecorded {
                turn_id: turn_id.clone(),
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                proposal: codepursuit_core::ToolProposal::new(
                    tool_call_id.clone(),
                    intent.normalized_operation(),
                    intent.normalized_arguments(),
                )
                .unwrap(),
                intent: intent.clone(),
            },
            SemanticLedgerEntry::ApprovalResolved {
                turn_id,
                attempt_id,
                tool_call_id,
                intent_digest: intent.digest().clone(),
                approval_id,
                decision: codepursuit_protocol::ApprovalDecision::Deny,
                rejection_note: Some("update the tests first, then rerun them  ".to_owned()),
            },
        ];
        let projection = SessionState::new(session_id);
        let view = ProductView::new(&projection, &ledger, EventSequence(2));
        let ProductViewContent::Tool(tool) = &view.items[0].content else {
            panic!("the intent is projected as a Tool")
        };
        assert_eq!(
            tool.approval.as_ref().unwrap().rejection_note.as_deref(),
            Some("update the tests first, then rerun them  ")
        );
    }

    #[test]
    fn permission_rule_sources_annotate_only_allow_once_approvals_and_remain_owner_local() {
        let session_id = id("permission-view-session", SessionId::new);
        let turn_id = id("permission-view-turn", TurnId::new);
        let attempt_id = id("permission-view-attempt", ModelAttemptId::new);
        let workspace_id = id("permission-view-workspace", WorkspaceId::new);
        let allow_call_id = id("permission-view-allow-call", ToolCallId::new);
        let deny_call_id = id("permission-view-deny-call", ToolCallId::new);
        let allow_approval_id = id("permission-view-allow-approval", ApprovalId::new);
        let deny_approval_id = id("permission-view-deny-approval", ApprovalId::new);
        let mut ledger = Vec::new();

        for (label, tool_call_id, approval_id, decision) in [
            (
                "allow",
                allow_call_id.clone(),
                allow_approval_id.clone(),
                ApprovalDecision::AllowOnce,
            ),
            (
                "deny",
                deny_call_id.clone(),
                deny_approval_id.clone(),
                ApprovalDecision::Deny,
            ),
        ] {
            let effect_id = id(&format!("permission-view-{label}-effect"), EffectId::new);
            let intent = ToolIntent::new(
                tool_call_id.clone(),
                ToolPrincipal::new(
                    ToolPrincipalKind::Mcp,
                    "fixture/server",
                    workspace_id.clone(),
                )
                .unwrap(),
                "mcp.tools/call",
                r#"{"name":"read","arguments":{"path":"readme.md"}}"#,
                vec!["preview://fixture/readme.md".to_owned()],
                Vec::new(),
                vec![PlannedEffect::new(
                    effect_id,
                    EffectRecovery::ManualRecovery,
                )],
            )
            .unwrap();
            ledger.push(SemanticLedgerEntry::CanonicalToolIntentRecorded {
                turn_id: turn_id.clone(),
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                proposal: codepursuit_core::ToolProposal::new(
                    tool_call_id.clone(),
                    intent.normalized_operation(),
                    intent.normalized_arguments(),
                )
                .unwrap(),
                intent: intent.clone(),
            });
            ledger.push(SemanticLedgerEntry::ApprovalResolved {
                turn_id: turn_id.clone(),
                attempt_id: attempt_id.clone(),
                tool_call_id,
                intent_digest: intent.digest().clone(),
                approval_id,
                decision,
                rejection_note: None,
            });
        }

        let projection = SessionState::new(session_id);
        let mut view = ProductView::new(&projection, &ledger, EventSequence(4));
        let rule = PermissionRuleView {
            id: "R1".to_owned(),
            source_approval_id: allow_approval_id.clone(),
            source_turn_id: turn_id,
            principal_kind: ToolPrincipalKindView::Mcp,
            principal_id: "fixture/server".to_owned(),
            workspace_id,
            operation: "mcp.tools/call".to_owned(),
            arguments: r#"{"name":"read","arguments":{"path":"readme.md"}}"#.to_owned(),
            resources: vec!["preview://fixture/readme.md".to_owned()],
            egress_destinations: Vec::new(),
            effect_recovery: vec!["manual_recovery".to_owned()],
            lifetime: "open_session".to_owned(),
        };
        view.set_permission_rules(
            vec![rule],
            &[
                (allow_approval_id.clone(), "R1".to_owned()),
                (deny_approval_id.clone(), "R2".to_owned()),
            ],
        );

        let annotations: Vec<_> = view
            .items
            .iter()
            .filter_map(|item| match &item.content {
                ProductViewContent::Tool(tool) => tool.approval.as_ref().map(|approval| {
                    (
                        approval.approval_id.clone(),
                        approval.permission_rule_id.clone(),
                    )
                }),
                _ => None,
            })
            .collect();
        assert_eq!(
            annotations,
            vec![
                (allow_approval_id.clone(), Some("R1".to_owned())),
                (deny_approval_id.clone(), None),
            ]
        );

        // Removing a rule does not erase its in-memory provenance from the
        // approval that created it; a newly opened view has no source map.
        view.set_permission_rules(
            Vec::new(),
            &[
                (allow_approval_id.clone(), "R1".to_owned()),
                (deny_approval_id.clone(), "R2".to_owned()),
            ],
        );
        assert!(view.permission_rules.is_empty());
        assert!(view.items.iter().any(|item| matches!(
            &item.content,
            ProductViewContent::Tool(tool)
                if tool.approval.as_ref().is_some_and(|approval|
                    approval.approval_id == allow_approval_id
                        && approval.permission_rule_id.as_deref() == Some("R1"))
        )));

        view.set_permission_rules(Vec::new(), &[]);
        assert!(view.items.iter().all(|item| {
            match &item.content {
                ProductViewContent::Tool(tool) => tool
                    .approval
                    .as_ref()
                    .is_none_or(|approval| approval.permission_rule_id.is_none()),
                _ => true,
            }
        }));
        assert!(
            serde_json::to_value(&view)
                .unwrap()
                .get("permission_rules")
                .is_none()
        );
    }

    #[test]
    fn background_coding_approval_discloses_commit_and_isolated_scope() {
        let commit = "a".repeat(40);
        let tool = ToolView {
            turn_id: id("coding-risk-turn", TurnId::new),
            attempt_id: id("coding-risk-attempt", ModelAttemptId::new),
            tool_call_id: id("coding-risk-call", ToolCallId::new),
            intent_digest: "digest".to_owned(),
            principal_kind: ToolPrincipalKindView::RuntimeSubagent,
            principal_id: "coding".to_owned(),
            operation: crate::coding_child::CODING_OPERATION.to_owned(),
            arguments: serde_json::json!({"background": true, "base_commit": commit.clone()})
                .to_string(),
            resources: Vec::new(),
            egress_destinations: Vec::new(),
            effects: Vec::new(),
            approval: None,
            state: ToolViewState::Pending,
            outcome: None,
        };
        let summary = tool_risk_summary(&tool);
        assert!(summary.contains(&commit));
        assert!(summary.contains("isolated Workspace"));
        assert!(summary.contains("dirty and untracked files are excluded"));
        assert!(summary.contains("network denied"));
    }

    #[test]
    fn research_risk_summary_describes_selected_web_access() {
        let mut tool = ToolView {
            turn_id: id("research-risk-turn", TurnId::new),
            attempt_id: id("research-risk-attempt", ModelAttemptId::new),
            tool_call_id: id("research-risk-call", ToolCallId::new),
            intent_digest: "digest".to_owned(),
            principal_kind: ToolPrincipalKindView::RuntimeSubagent,
            principal_id: "research".to_owned(),
            operation: crate::research::RESEARCH_OPERATION.to_owned(),
            arguments: r#"{"task":"inspect"}"#.to_owned(),
            resources: Vec::new(),
            egress_destinations: Vec::new(),
            effects: Vec::new(),
            approval: None,
            state: ToolViewState::Pending,
            outcome: None,
        };
        let file_only = "read-only Workspace research; up to 8 additional model requests to the configured Provider, 120 seconds; no editing or commands";
        assert_eq!(tool_risk_summary(&tool), file_only);
        tool.arguments = r#"{"task":"inspect","web_urls":[]}"#.to_owned();
        assert_eq!(tool_risk_summary(&tool), file_only);
        tool.arguments = serde_json::json!({
            "task": "inspect",
            "web_urls": ["https://example.test/one", "https://example.test/two"],
        })
        .to_string();
        let summary = tool_risk_summary(&tool);
        assert!(summary.contains("2 selected web URLs"));
        assert!(summary.contains("fetched repeatedly"));
        assert!(!summary.contains("example.test"));

        let endpoint = format!("https://mcp.example.test/{}/mcp/search", "a".repeat(160));
        let mut arguments: serde_json::Value = serde_json::from_str(&tool.arguments).unwrap();
        arguments["mcp_search_sources"] = serde_json::json!([{
            "server": "exa",
            "tool": "web_search_exa",
            "configuration": {
                "id": "exa",
                "transport": "streamable_http",
                "url": endpoint,
                "plan_search_tool": "web_search_exa"
            },
            "authentication": "anonymous",
            "resource": format!("mcp:exa:{endpoint}"),
            "endpoint": endpoint
        }]);
        tool.arguments = arguments.to_string();
        let scope = research_approval_scope(&tool);
        assert_eq!(scope.web_urls.as_ref().unwrap().len(), 2);
        assert_eq!(
            scope.mcp_search_sources[0].disclosure(),
            format!(
                "server: exa; native tool: web_search_exa; authentication: anonymous; endpoint: {endpoint}"
            )
        );
        let summary = tool_risk_summary(&tool);
        for expected in [
            "read-only Workspace",
            "2 selected web URLs",
            "this task authorizes calls to each selected remote MCP tool with any values for all of its existing parameters",
            "the child generates queries and other parameters",
            "may call the tool multiple times",
            "remote calls may change external service state",
            "direct web fetches require separately selected web URLs",
            "8 additional model requests",
            "120 seconds total including connection setup",
            "no Workspace editing or commands",
        ] {
            assert!(summary.contains(expected), "{summary}");
        }
        let structured = serde_json::to_value(&tool).unwrap();
        let structured_arguments: serde_json::Value =
            serde_json::from_str(structured["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(structured_arguments, arguments);
    }

    #[test]
    fn mcp_risk_summary_does_not_describe_local_calls_as_read_only() {
        let local = ToolView {
            turn_id: id("risk-local-turn", TurnId::new),
            attempt_id: id("risk-local-attempt", ModelAttemptId::new),
            tool_call_id: id("risk-local-call", ToolCallId::new),
            intent_digest: "digest".to_owned(),
            principal_kind: ToolPrincipalKindView::Mcp,
            principal_id: "fixture/server".to_owned(),
            operation: "mcp.tools/call".to_owned(),
            arguments: "{}".to_owned(),
            resources: vec!["preview://fixture/item".to_owned()],
            egress_destinations: Vec::new(),
            effects: Vec::new(),
            approval: None,
            state: ToolViewState::Pending,
            outcome: None,
        };
        assert_eq!(
            tool_risk_summary(&local),
            "local MCP call; may have side effects within the declared scope"
        );

        let mut remote = local;
        remote.egress_destinations = vec!["https://example.invalid".to_owned()];
        assert_eq!(
            tool_risk_summary(&remote),
            "remote MCP call; may change external service state"
        );
    }

    #[test]
    fn https_transport_diagnostics_have_static_actionable_summaries() {
        const CODES: [&str; 9] = [
            "https_transport.dns_resolution_failed",
            "https_transport.dns_resolution_timeout",
            "https_transport.connection_timeout",
            "https_transport.request_timeout",
            "https_transport.tls_failed",
            "https_transport.connection_failed",
            "https_transport.response_read_timeout",
            "https_transport.response_read_failed",
            "https_transport.failed",
        ];

        for event_type in CODES {
            let view = ProviderDiagnosticView {
                event_type: event_type.to_owned(),
                disposition: ProviderDiagnosticDispositionView::Informational,
            };
            let summary = view.human_summary();
            assert_ne!(
                summary,
                format!("Provider diagnostic observed ({event_type})"),
                "known diagnostic used generic fallback: {event_type}"
            );
            assert!(
                summary.contains("inspect this attempt"),
                "{event_type}: {summary}"
            );
        }

        let unknown = ProviderDiagnosticView {
            event_type: "https_transport.unrecognized".to_owned(),
            disposition: ProviderDiagnosticDispositionView::Informational,
        };
        assert_eq!(
            unknown.human_summary(),
            "Provider diagnostic observed (https_transport.unrecognized)"
        );

        let non_informational = ProviderDiagnosticView {
            event_type: "https_transport.tls_failed".to_owned(),
            disposition: ProviderDiagnosticDispositionView::RejectedUnsafe,
        };
        assert_eq!(
            non_informational.human_summary(),
            "Provider diagnostic observed (https_transport.tls_failed)"
        );
    }

    #[test]
    fn incremental_view_projects_plans_and_keeps_reused_fork_tool_ids_distinct() {
        let session_id = id("view-session", SessionId::new);
        let turn_id = id("view-turn", TurnId::new);
        let attempt_id = id("view-attempt", ModelAttemptId::new);
        let tool_call_id = id("view-plan", ToolCallId::new);
        let effect_id = id("view-effect", EffectId::new);
        let intent = ToolIntent::new(
            tool_call_id.clone(),
            ToolPrincipal::new(
                ToolPrincipalKind::Builtin,
                BUILTIN_TOOL_PRINCIPAL_ID_V1,
                id("view-workspace", WorkspaceId::new),
            )
            .unwrap(),
            TASK_PLAN_OPERATION,
            r#"{"explanation":"ship it","schema_version":1,"steps":[{"description":"test","status":"in_progress"}]}"#,
            Vec::new(),
            Vec::new(),
            vec![PlannedEffect::new(effect_id.clone(), EffectRecovery::SafeRetry)],
        )
        .unwrap();
        let mut ledger = vec![
            SemanticLedgerEntry::UserInputAccepted {
                attachments: Vec::new(),
                turn_id: turn_id.clone(),
                source: codepursuit_core::TurnInputSource::User,
                input: "finish the task".to_owned(),
            },
            SemanticLedgerEntry::CanonicalToolIntentRecorded {
                turn_id: turn_id.clone(),
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                proposal: codepursuit_core::ToolProposal::new(
                    tool_call_id.clone(),
                    intent.normalized_operation(),
                    intent.normalized_arguments(),
                )
                .unwrap(),
                intent: intent.clone(),
            },
        ];
        let projection = SessionState::new(session_id);
        let mut view = ProductView::new(&projection, &ledger, EventSequence(1));
        assert_eq!(view.items.len(), 2);
        let ProductViewContent::Tool(tool) = &view.items[1].content else {
            panic!("second item is the plan Tool")
        };
        assert_eq!(tool.state, ToolViewState::Pending);

        let result = ToolResult::json(
            intent.normalized_arguments(),
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap();
        ledger.push(SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: IntentDigest::new(intent.digest().as_str()).unwrap(),
            outcome: CanonicalToolOutcome::Effect(EffectToolOutcome {
                effect_id: effect_id.clone(),
                outcome: EffectOutcome::Applied,
                result: Some(result),
            }),
        });
        view.update(&projection, &ledger, EventSequence(2));

        assert_eq!(view.items.len(), 2);
        assert_eq!(view.items[1].updated_at, 2);
        assert_eq!(
            view.plan.as_ref().unwrap().steps[0].status,
            TaskPlanStepStatusView::InProgress
        );

        let fork_intent = ToolIntent::new(
            tool_call_id.clone(),
            intent.principal().clone(),
            TASK_PLAN_OPERATION,
            r#"{"schema_version":1,"steps":[{"description":"ship","status":"completed"}]}"#,
            Vec::new(),
            Vec::new(),
            vec![PlannedEffect::new(
                effect_id.clone(),
                EffectRecovery::SafeRetry,
            )],
        )
        .unwrap();
        let fork_result = ToolResult::json(
            fork_intent.normalized_arguments(),
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap();
        ledger.extend([
            SemanticLedgerEntry::CanonicalToolIntentRecorded {
                turn_id: turn_id.clone(),
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                proposal: codepursuit_core::ToolProposal::new(
                    tool_call_id.clone(),
                    fork_intent.normalized_operation(),
                    fork_intent.normalized_arguments(),
                )
                .unwrap(),
                intent: fork_intent.clone(),
            },
            SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                turn_id: turn_id.clone(),
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: fork_intent.digest().clone(),
                outcome: CanonicalToolOutcome::Effect(EffectToolOutcome {
                    effect_id,
                    outcome: EffectOutcome::Applied,
                    result: Some(fork_result),
                }),
            },
        ]);
        view.update(&projection, &ledger, EventSequence(4));

        let tools = view
            .items
            .iter()
            .filter_map(|item| match &item.content {
                ProductViewContent::Tool(tool) => Some(tool),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].state, ToolViewState::Succeeded);
        assert_eq!(tools[1].state, ToolViewState::Succeeded);
        ledger.push(SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: TurnInputSource::User,
            input: "Check the completed work".to_owned(),
            attachments: Vec::new(),
        });
        view.update(&projection, &ledger, EventSequence(5));
        view.runtime.turn = Some(crate::interface::TurnSnapshot {
            turn_id: turn_id.clone(),
            state: crate::SnapshotTurnState::Failed,
            pending_approvals: Vec::new(),
            pending_interaction: None,
        });
        let latest = view
            .latest_turn_tool(|tool| tool.state == ToolViewState::Succeeded)
            .expect("same-turn guidance must preserve the last confirmed tool");
        assert_eq!(latest.intent_digest, fork_intent.digest().as_str());
        let plan = view.plan.unwrap();
        assert_eq!(plan.turn_id, turn_id);
        assert_eq!(plan.attempt_id, attempt_id);
        assert_eq!(plan.tool_call_id, tool_call_id);
        assert_eq!(plan.steps[0].description, "ship");
    }

    #[test]
    fn builtin_process_intent_projects_its_unmanaged_mutation_coverage() {
        for (operation, arguments) in [
            (
                PROCESS_RUN_OPERATION,
                r#"{"argv":["cargo","test"],"schema_version":1,"timeout_ms":1000}"#,
            ),
            (
                VERIFICATION_RUN_OPERATION,
                r#"{"argv":["cargo","test"],"schema_version":1,"timeout_ms":1000,"background":true}"#,
            ),
        ] {
            let session_id = id("process-view-session", SessionId::new);
            let turn_id = id("process-view-turn", TurnId::new);
            let attempt_id = id("process-view-attempt", ModelAttemptId::new);
            let tool_call_id = id("process-view-tool", ToolCallId::new);
            let intent = ToolIntent::new(
                tool_call_id.clone(),
                ToolPrincipal::new(
                    ToolPrincipalKind::Builtin,
                    BUILTIN_TOOL_PRINCIPAL_ID_V1,
                    id("process-view-workspace", WorkspaceId::new),
                )
                .unwrap(),
                operation,
                arguments,
                vec![
                    "workspace:process-view-workspace:.:read-write".to_owned(),
                    "process_cwd:process-view-workspace:.".to_owned(),
                ],
                Vec::new(),
                vec![PlannedEffect::new(
                    id("process-view-effect", EffectId::new),
                    EffectRecovery::ManualRecovery,
                )],
            )
            .unwrap();
            let ledger = vec![SemanticLedgerEntry::CanonicalToolIntentRecorded {
                turn_id,
                attempt_id,
                proposal: codepursuit_core::ToolProposal::new(
                    tool_call_id.clone(),
                    intent.normalized_operation(),
                    intent.normalized_arguments(),
                )
                .unwrap(),
                tool_call_id,
                intent,
            }];

            let view = ProductView::new(&SessionState::new(session_id), &ledger, EventSequence(1));
            let coverage = view.process_mutation_coverage.unwrap();
            assert_eq!(coverage.durable_intents, 1);
            assert_eq!(coverage.coverage, UNMANAGED_PROCESS_MUTATION_COVERAGE);
        }
    }

    #[test]
    fn local_shell_history_projects_one_item_and_unmanaged_process_coverage() {
        let session_id = id("local-shell-view-session", SessionId::new);
        let turn_id = id("local-shell-view-turn", TurnId::new);
        let started = codepursuit_protocol::LocalShellStartedPayload {
            turn_id: turn_id.clone(),
            command: "printf 'hello\\n'".to_owned(),
            scope: LocalShellScope::Workspace,
        };
        let mut ledger = vec![SemanticLedgerEntry::LocalShellStarted { shell: started }];
        let projection = SessionState::new(session_id);
        let mut view = ProductView::new(&projection, &ledger, EventSequence(1));

        assert_eq!(view.items.len(), 1);
        let ProductViewContent::LocalShell(shell) = &view.items[0].content else {
            panic!("a local shell Turn is projected as its own history item")
        };
        assert_eq!(shell.turn_id, turn_id);
        assert_eq!(shell.command, "printf 'hello\\n'");
        assert_eq!(shell.scope, LocalShellScope::Workspace);
        assert!(shell.outcome.is_none());
        assert!(shell.result.is_none());
        let coverage = view.process_mutation_coverage.as_ref().unwrap();
        assert_eq!(coverage.durable_intents, 1);
        assert_eq!(coverage.coverage, UNMANAGED_PROCESS_MUTATION_COVERAGE);

        ledger.push(SemanticLedgerEntry::LocalShellOutcomeCommitted {
            shell: codepursuit_protocol::LocalShellOutcomeCommittedPayload {
                turn_id: turn_id.clone(),
                outcome: EffectOutcome::Failed,
                result: None,
            },
        });
        view.update(&projection, &ledger, EventSequence(2));
        assert_eq!(view.items.len(), 1);
        assert_eq!(view.items[0].updated_at, 1);
        let ProductViewContent::LocalShell(shell) = &view.items[0].content else {
            panic!("outcome updates the original local shell history item")
        };
        assert_eq!(shell.turn_id, turn_id);
        assert_eq!(shell.outcome, Some(EffectOutcome::Failed));
        assert_eq!(view.process_mutation_coverage.unwrap().durable_intents, 1);
    }
}
