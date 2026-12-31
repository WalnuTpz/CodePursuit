pub use codepursuit_core::ProviderEvent as FixtureProviderEvent;
use codepursuit_core::{
    ProviderCancellationOutcome, ProviderPort, ProviderRequest, RuntimePortError,
    RuntimePortErrorKind,
};
use codepursuit_protocol::ModelAttemptId;
use std::error::Error;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FixtureProviderRequest {
    Start { attempt_id: ModelAttemptId },
    Continue { attempt_id: ModelAttemptId },
    NativeContinuation { attempt_id: ModelAttemptId },
}

impl From<&ProviderRequest> for FixtureProviderRequest {
    fn from(request: &ProviderRequest) -> Self {
        match request {
            ProviderRequest::Start { attempt_id, .. } => Self::Start {
                attempt_id: attempt_id.clone(),
            },
            ProviderRequest::Continue { attempt_id, .. } => Self::Continue {
                attempt_id: attempt_id.clone(),
            },
            ProviderRequest::NativeContinuation { attempt_id, .. } => Self::NativeContinuation {
                attempt_id: attempt_id.clone(),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixtureProviderExchange {
    pub expected_request: FixtureProviderRequest,
    pub events: Vec<FixtureProviderEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixtureProviderError {
    expected: Option<FixtureProviderRequest>,
    injected: bool,
}

impl fmt::Display for FixtureProviderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.injected {
            write!(formatter, "fixture Provider injected a send failure")
        } else if self.expected.is_some() {
            write!(formatter, "fixture Provider received an unexpected request")
        } else {
            write!(formatter, "fixture Provider script is exhausted")
        }
    }
}

impl Error for FixtureProviderError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixtureProvider {
    exchanges: Vec<FixtureProviderExchange>,
    cursor: usize,
    transcript: Vec<FixtureProviderRequest>,
    fail_once: Option<FixtureProviderRequest>,
    cancellation_outcome: ProviderCancellationOutcome,
    cancellation_transcript: Vec<ModelAttemptId>,
}

impl FixtureProvider {
    pub fn new(exchanges: Vec<FixtureProviderExchange>) -> Self {
        Self {
            exchanges,
            cursor: 0,
            transcript: Vec::new(),
            fail_once: None,
            cancellation_outcome: ProviderCancellationOutcome::OutcomeUnknown,
            cancellation_transcript: Vec::new(),
        }
    }

    pub fn with_cancellation_outcome(mut self, outcome: ProviderCancellationOutcome) -> Self {
        self.cancellation_outcome = outcome;
        self
    }

    pub fn send(
        &mut self,
        request: FixtureProviderRequest,
    ) -> Result<Vec<FixtureProviderEvent>, FixtureProviderError> {
        if self.fail_once.as_ref() == Some(&request) {
            self.fail_once = None;
            return Err(FixtureProviderError {
                expected: Some(request.clone()),
                injected: true,
            });
        }
        let exchange = self.exchanges.get(self.cursor);
        if exchange.map(|item| &item.expected_request) != Some(&request) {
            return Err(FixtureProviderError {
                expected: exchange.map(|item| item.expected_request.clone()),
                injected: false,
            });
        }
        let events = exchange
            .expect("the request matched an existing fixture exchange")
            .events
            .clone();
        self.cursor += 1;
        self.transcript.push(request);
        Ok(events)
    }

    pub fn transcript(&self) -> &[FixtureProviderRequest] {
        &self.transcript
    }

    pub fn fail_once_on(&mut self, request: FixtureProviderRequest) {
        self.fail_once = Some(request);
    }

    pub fn cancellation_transcript(&self) -> &[ModelAttemptId] {
        &self.cancellation_transcript
    }
}

impl ProviderPort for FixtureProvider {
    fn send(
        &mut self,
        request: ProviderRequest,
    ) -> Result<Vec<FixtureProviderEvent>, RuntimePortError> {
        FixtureProvider::send(self, FixtureProviderRequest::from(&request)).map_err(|error| {
            if error.injected {
                RuntimePortError::with_kind(
                    RuntimePortErrorKind::ProviderDispatchOutcomeUnknown,
                    error.to_string(),
                )
            } else {
                RuntimePortError::new(error.to_string())
            }
        })
    }

    fn cancel(
        &mut self,
        attempt_id: &ModelAttemptId,
    ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
        self.cancellation_transcript.push(attempt_id.clone());
        Ok(self.cancellation_outcome)
    }
}
