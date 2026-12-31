use codepursuit_core::{RuntimeIds, RuntimePortError};
use codepursuit_protocol::{ApprovalId, CommandId, EventId, ModelAttemptId};
use std::error::Error;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdError {
    EmptyPrefix,
    CounterExhausted { kind: &'static str },
}

impl fmt::Display for IdError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPrefix => write!(formatter, "deterministic ID prefix must not be empty"),
            Self::CounterExhausted { kind } => {
                write!(formatter, "deterministic {kind} ID counter is exhausted")
            }
        }
    }
}

impl Error for IdError {}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Counters {
    attempt: u64,
    command: u64,
    event: u64,
    approval: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeterministicIds {
    prefix: String,
    counters: Counters,
}

macro_rules! typed_id_method {
    ($method:ident, $field:ident, $kind:literal, $type:ident) => {
        pub fn $method(&mut self) -> Result<$type, IdError> {
            let value = Self::next_value(&self.prefix, &mut self.counters.$field, $kind)?;
            Ok($type::new(value).expect("a non-empty prefix always creates a valid test ID"))
        }
    };
}

impl DeterministicIds {
    pub fn new(prefix: impl Into<String>) -> Result<Self, IdError> {
        let prefix = prefix.into();
        if prefix.trim().is_empty() {
            return Err(IdError::EmptyPrefix);
        }
        Ok(Self {
            prefix,
            counters: Counters::default(),
        })
    }

    fn next_value(prefix: &str, counter: &mut u64, kind: &'static str) -> Result<String, IdError> {
        let next = counter
            .checked_add(1)
            .ok_or(IdError::CounterExhausted { kind })?;
        *counter = next;
        Ok(format!("{prefix}-{kind}-{next}"))
    }

    typed_id_method!(next_attempt_id, attempt, "attempt", ModelAttemptId);
    typed_id_method!(next_command_id, command, "command", CommandId);
    typed_id_method!(next_event_id, event, "event", EventId);
    typed_id_method!(next_approval_id, approval, "approval", ApprovalId);
}

impl RuntimeIds for DeterministicIds {
    fn next_command_id(&mut self) -> Result<CommandId, RuntimePortError> {
        DeterministicIds::next_command_id(self)
            .map_err(|error| RuntimePortError::new(error.to_string()))
    }

    fn next_attempt_id(&mut self) -> Result<ModelAttemptId, RuntimePortError> {
        DeterministicIds::next_attempt_id(self)
            .map_err(|error| RuntimePortError::new(error.to_string()))
    }

    fn next_approval_id(&mut self) -> Result<ApprovalId, RuntimePortError> {
        DeterministicIds::next_approval_id(self)
            .map_err(|error| RuntimePortError::new(error.to_string()))
    }
}
