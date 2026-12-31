use codepursuit_protocol::{EventTimestamp, TimestampSource};
use std::error::Error;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClockError {
    NegativeStep,
    TimestampOverflow,
}

impl fmt::Display for ClockError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NegativeStep => {
                write!(formatter, "deterministic clock step must not be negative")
            }
            Self::TimestampOverflow => {
                write!(formatter, "deterministic clock timestamp overflowed")
            }
        }
    }
}

impl Error for ClockError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeterministicClock {
    next_milliseconds: i64,
    step_milliseconds: i64,
    source: TimestampSource,
}

impl DeterministicClock {
    pub fn new(
        start_milliseconds: i64,
        step_milliseconds: i64,
        source: TimestampSource,
    ) -> Result<Self, ClockError> {
        if step_milliseconds < 0 {
            return Err(ClockError::NegativeStep);
        }
        Ok(Self {
            next_milliseconds: start_milliseconds,
            step_milliseconds,
            source,
        })
    }

    pub fn next_timestamp(&mut self) -> Result<EventTimestamp, ClockError> {
        let following = self
            .next_milliseconds
            .checked_add(self.step_milliseconds)
            .ok_or(ClockError::TimestampOverflow)?;
        let timestamp = EventTimestamp {
            unix_milliseconds: self.next_milliseconds,
            source: self.source.clone(),
        };
        self.next_milliseconds = following;
        Ok(timestamp)
    }
}
