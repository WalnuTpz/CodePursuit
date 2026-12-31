//! Deterministic clocks, IDs, fixtures, failpoints, and replay harnesses for tests.
//!
//! Production composition roots must not depend on this crate.

mod clock;
mod effect;
mod ids;
mod journal;
mod provider;
mod tooling;

pub use clock::{ClockError, DeterministicClock};
pub use effect::{FakeEffectExecutor, FakeEffectStep};
pub use ids::{DeterministicIds, IdError};
pub use journal::{FakeJournal, FakeJournalError, JournalFailpoint};
pub use provider::{
    FixtureProvider, FixtureProviderError, FixtureProviderEvent, FixtureProviderExchange,
    FixtureProviderRequest,
};
pub use tooling::{FakeToolPlanner, RecordingAuthorizer, ScriptedApproval};
