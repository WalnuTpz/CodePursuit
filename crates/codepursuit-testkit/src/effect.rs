use codepursuit_core::{
    EffectCancellationRequest, EffectDispatch, EffectExecutionRequest, EffectExecutor,
    RuntimePortError, ToolHandlerReturn,
};
use codepursuit_protocol::{
    EffectOutcome, ToolResult, ToolResultInjectionBoundary, ToolResultSensitivity,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FakeEffectStep {
    Return {
        outcome: EffectOutcome,
        detail: String,
    },
    FailAfterDispatch {
        detail: String,
    },
}

impl FakeEffectStep {
    pub fn returned(outcome: EffectOutcome, detail: impl Into<String>) -> Self {
        Self::Return {
            outcome,
            detail: detail.into(),
        }
    }

    pub fn fail_after_dispatch(detail: impl Into<String>) -> Self {
        Self::FailAfterDispatch {
            detail: detail.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeEffectExecutor {
    script: Vec<FakeEffectStep>,
    invocations: Vec<EffectExecutionRequest>,
    cancellation_outcome: EffectOutcome,
    cancellations: Vec<EffectCancellationRequest>,
}

impl FakeEffectExecutor {
    pub fn single(outcome: EffectOutcome, detail: impl Into<String>) -> Self {
        Self::scripted(vec![FakeEffectStep::returned(outcome, detail)])
    }

    pub fn scripted(script: Vec<FakeEffectStep>) -> Self {
        Self {
            script,
            invocations: Vec::new(),
            cancellation_outcome: EffectOutcome::OutcomeUnknown,
            cancellations: Vec::new(),
        }
    }

    pub fn with_cancellation_outcome(mut self, outcome: EffectOutcome) -> Self {
        self.cancellation_outcome = outcome;
        self
    }

    pub fn call_count(&self) -> usize {
        self.invocations.len()
    }

    pub fn invocations(&self) -> &[EffectExecutionRequest] {
        &self.invocations
    }

    pub fn cancellation_count(&self) -> usize {
        self.cancellations.len()
    }

    pub fn cancellations(&self) -> &[EffectCancellationRequest] {
        &self.cancellations
    }
}

impl EffectExecutor for FakeEffectExecutor {
    fn execute(&mut self, dispatch: EffectDispatch) -> Result<ToolHandlerReturn, RuntimePortError> {
        let request = dispatch.request();
        let script_index = self.invocations.len();
        self.invocations.push(request.clone());
        let step =
            self.script.get(script_index).cloned().ok_or_else(|| {
                RuntimePortError::new("fake effect received an unscripted dispatch")
            })?;
        match step {
            FakeEffectStep::Return { outcome, detail } => {
                let result = ToolResult::text(
                    detail,
                    ToolResultSensitivity::Workspace,
                    ToolResultInjectionBoundary::ToolOutput,
                )
                .map_err(|error| RuntimePortError::new(error.to_string()))?;
                Ok(ToolHandlerReturn::new(
                    request.effect().effect_id().clone(),
                    outcome,
                    result,
                ))
            }
            FakeEffectStep::FailAfterDispatch { detail } => Err(RuntimePortError::new(detail)),
        }
    }

    fn cancel(
        &mut self,
        request: EffectCancellationRequest,
    ) -> Result<EffectOutcome, RuntimePortError> {
        self.cancellations.push(request);
        Ok(self.cancellation_outcome)
    }
}
