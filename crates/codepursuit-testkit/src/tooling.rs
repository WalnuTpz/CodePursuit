use codepursuit_core::{
    ApprovalPort, ApprovalResolution, AuthorizationDecision, EffectRecovery, FinalizedToolCall,
    PlannedEffect, RuntimePortError, ToolAuthorizer, ToolIntent, ToolPlanner, ToolPrincipal,
    ToolPrincipalKind,
};
use codepursuit_protocol::{ApprovalDecision, ApprovalId, EffectId, WorkspaceId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeToolPlanner {
    expected_name: String,
    expected_arguments: String,
    resources: Vec<String>,
    egress_destinations: Vec<String>,
    effects: Vec<PlannedEffect>,
    calls: Vec<FinalizedToolCall>,
}

impl FakeToolPlanner {
    #[allow(clippy::too_many_arguments)]
    pub fn single(
        expected_name: impl Into<String>,
        expected_arguments: impl Into<String>,
        resources: Vec<String>,
        egress_destinations: Vec<String>,
        effect_id: EffectId,
        recovery: EffectRecovery,
    ) -> Self {
        Self::ordered(
            expected_name,
            expected_arguments,
            resources,
            egress_destinations,
            vec![PlannedEffect::new(effect_id, recovery)],
        )
    }

    pub fn ordered(
        expected_name: impl Into<String>,
        expected_arguments: impl Into<String>,
        resources: Vec<String>,
        egress_destinations: Vec<String>,
        effects: Vec<PlannedEffect>,
    ) -> Self {
        Self {
            expected_name: expected_name.into(),
            expected_arguments: expected_arguments.into(),
            resources,
            egress_destinations,
            effects,
            calls: Vec::new(),
        }
    }

    pub fn call_count(&self) -> usize {
        self.calls.len()
    }
}

impl ToolPlanner for FakeToolPlanner {
    fn plan(&mut self, call: &FinalizedToolCall) -> Result<ToolIntent, RuntimePortError> {
        if call.name() != self.expected_name || call.arguments() != self.expected_arguments {
            return Err(RuntimePortError::new(
                "fake planner received an unexpected finalized Tool call",
            ));
        }
        let principal = ToolPrincipal::new(
            ToolPrincipalKind::Builtin,
            "codepursuit-testkit.fake",
            WorkspaceId::new("fixture-workspace").expect("fixture Workspace ID is valid"),
        )
        .expect("fixture Tool principal is valid");
        let intent = ToolIntent::new(
            call.tool_call_id().clone(),
            principal,
            call.name(),
            call.arguments(),
            self.resources.clone(),
            self.egress_destinations.clone(),
            self.effects.clone(),
        )
        .map_err(|error| RuntimePortError::new(error.to_string()))?;
        self.calls.push(call.clone());
        Ok(intent)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingAuthorizer {
    decision: AuthorizationDecision,
    observed: Vec<ToolIntent>,
}

impl RecordingAuthorizer {
    pub fn new(decision: AuthorizationDecision) -> Self {
        Self {
            decision,
            observed: Vec::new(),
        }
    }

    pub fn observed(&self) -> &[ToolIntent] {
        &self.observed
    }
}

impl ToolAuthorizer for RecordingAuthorizer {
    fn authorize(
        &mut self,
        intent: &ToolIntent,
    ) -> Result<AuthorizationDecision, RuntimePortError> {
        self.observed.push(intent.clone());
        Ok(self.decision)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptedApproval {
    decision: ApprovalDecision,
    rejection_note: Option<String>,
    observed: Vec<(ApprovalId, ToolIntent)>,
}

impl ScriptedApproval {
    pub fn new(decision: ApprovalDecision) -> Self {
        Self {
            decision,
            rejection_note: None,
            observed: Vec::new(),
        }
    }

    pub fn with_rejection_note(mut self, note: impl Into<String>) -> Self {
        self.rejection_note = Some(note.into());
        self
    }

    pub fn observed(&self) -> &[(ApprovalId, ToolIntent)] {
        &self.observed
    }
}

impl ApprovalPort for ScriptedApproval {
    fn decide(
        &mut self,
        approval_id: &ApprovalId,
        intent: &ToolIntent,
    ) -> Result<Option<ApprovalResolution>, RuntimePortError> {
        self.observed.push((approval_id.clone(), intent.clone()));
        Ok(Some(ApprovalResolution {
            decision: self.decision,
            rejection_note: self.rejection_note.clone(),
        }))
    }
}
