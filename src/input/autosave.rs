use std::time::{Duration, Instant};

const IDLE_DELAY: Duration = Duration::from_millis(500);
const MAX_DIRTY_DELAY: Duration = Duration::from_secs(2);

/// Tracks the save schedule for one input object, such as a composer or a
/// recovery edit. Versions advance within that object; reset when it changes.
#[derive(Debug)]
pub(crate) struct ComposerAutosave {
    latest_version: u64,
    dirty: Option<Dirty>,
    failure: Option<Failure>,
}

#[derive(Debug)]
struct Dirty {
    first_edit: Instant,
    last_edit: Instant,
    retry_due: bool,
}

#[derive(Debug)]
struct Failure {
    version: u64,
    reason: String,
    outcome_unknown: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ComposerAutosaveStatus<'a> {
    Saved {
        version: u64,
    },
    Pending {
        version: u64,
    },
    Failed {
        version: u64,
        reason: &'a str,
        outcome_unknown: bool,
    },
}

impl ComposerAutosave {
    pub(crate) fn new(saved_version: u64) -> Self {
        Self {
            latest_version: saved_version,
            dirty: None,
            failure: None,
        }
    }

    pub(crate) fn reset(&mut self, saved_version: u64) {
        *self = Self::new(saved_version);
    }

    pub(crate) fn observe(&mut self, version: u64, now: Instant) {
        if version <= self.latest_version {
            return;
        }
        self.latest_version = version;
        match &mut self.dirty {
            Some(dirty) => dirty.last_edit = now,
            None => {
                self.dirty = Some(Dirty {
                    first_edit: now,
                    last_edit: now,
                    retry_due: false,
                });
            }
        }
    }

    pub(crate) fn due(&self, now: Instant) -> Option<u64> {
        if self.failure.is_some() {
            return None;
        }
        let dirty = self.dirty.as_ref()?;
        (dirty.retry_due
            || now.saturating_duration_since(dirty.last_edit) >= IDLE_DELAY
            || now.saturating_duration_since(dirty.first_edit) >= MAX_DIRTY_DELAY)
            .then_some(self.latest_version)
    }

    /// A confirmed older version cannot clear a newer observed edit.
    pub(crate) fn saved(&mut self, version: u64) {
        if version >= self.latest_version {
            self.latest_version = version;
            self.dirty = None;
            self.failure = None;
        }
    }

    /// Retain the attempted version so the owner can reconcile an unknown outcome.
    pub(crate) fn failed(&mut self, version: u64, reason: String, outcome_unknown: bool) {
        self.latest_version = self.latest_version.max(version);
        self.failure = Some(Failure {
            version,
            reason,
            outcome_unknown,
        });
    }

    /// Make a pending save due now, after any required outcome reconciliation.
    pub(crate) fn retry(&mut self, now: Instant) {
        let failed = self.failure.take().is_some();
        if let Some(dirty) = &mut self.dirty {
            dirty.retry_due = true;
        } else if failed {
            self.dirty = Some(Dirty {
                first_edit: now,
                last_edit: now,
                retry_due: true,
            });
        }
    }

    pub(crate) fn status(&self) -> ComposerAutosaveStatus<'_> {
        if let Some(failure) = &self.failure {
            ComposerAutosaveStatus::Failed {
                version: failure.version,
                reason: &failure.reason,
                outcome_unknown: failure.outcome_unknown,
            }
        } else if self.dirty.is_some() {
            ComposerAutosaveStatus::Pending {
                version: self.latest_version,
            }
        } else {
            ComposerAutosaveStatus::Saved {
                version: self.latest_version,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ComposerAutosave, ComposerAutosaveStatus};
    use std::time::{Duration, Instant};

    fn after(start: Instant, millis: u64) -> Instant {
        start + Duration::from_millis(millis)
    }

    #[test]
    fn autosave_waits_for_500ms_idle_and_due_is_read_only() {
        let start = Instant::now();
        let mut autosave = ComposerAutosave::new(10);
        assert_eq!(
            autosave.status(),
            ComposerAutosaveStatus::Saved { version: 10 }
        );
        autosave.observe(11, start);
        assert_eq!(
            autosave.status(),
            ComposerAutosaveStatus::Pending { version: 11 }
        );
        assert_eq!(autosave.due(after(start, 499)), None);
        assert_eq!(autosave.due(after(start, 500)), Some(11));
        assert_eq!(autosave.due(after(start, 500)), Some(11));
        assert_eq!(
            autosave.status(),
            ComposerAutosaveStatus::Pending { version: 11 }
        );

        autosave.saved(11);
        assert_eq!(
            autosave.status(),
            ComposerAutosaveStatus::Saved { version: 11 }
        );
        assert_eq!(autosave.due(after(start, 2_000)), None);
        autosave.observe(12, after(start, 2_100));
        assert_eq!(autosave.due(after(start, 2_599)), None);
        assert_eq!(autosave.due(after(start, 2_600)), Some(12));
    }

    #[test]
    fn autosave_caps_continuous_editing_at_two_seconds() {
        for interval in [100_u64, 200] {
            let start = Instant::now();
            let mut autosave = ComposerAutosave::new(0);
            autosave.observe(1, start);
            for edit in 1..2_000 / interval {
                let now = after(start, edit * interval);
                autosave.observe(edit + 1, now);
                assert_eq!(autosave.due(now), None);
            }
            assert_eq!(autosave.due(after(start, 1_999)), None);
            let latest = 2_000 / interval + 1;
            autosave.observe(latest, after(start, 2_000));
            assert_eq!(autosave.due(after(start, 2_000)), Some(latest));
        }
    }

    #[test]
    fn autosave_reobserving_a_version_does_not_postpone_it() {
        let start = Instant::now();
        let mut autosave = ComposerAutosave::new(0);
        autosave.observe(1, start);
        autosave.observe(1, after(start, 400));
        assert_eq!(autosave.due(after(start, 499)), None);
        assert_eq!(autosave.due(after(start, 500)), Some(1));
        autosave.observe(1, after(start, 600));
        assert_eq!(autosave.due(after(start, 600)), Some(1));
    }

    #[test]
    fn autosave_older_success_keeps_newer_edits_dirty() {
        let start = Instant::now();
        let mut autosave = ComposerAutosave::new(0);
        autosave.observe(1, start);
        autosave.observe(2, after(start, 250));
        autosave.saved(1);
        assert_eq!(
            autosave.status(),
            ComposerAutosaveStatus::Pending { version: 2 }
        );
        assert_eq!(autosave.due(after(start, 749)), None);
        assert_eq!(autosave.due(after(start, 750)), Some(2));
        autosave.saved(2);
        assert_eq!(
            autosave.status(),
            ComposerAutosaveStatus::Saved { version: 2 }
        );
        assert_eq!(autosave.due(after(start, 2_000)), None);
    }

    #[test]
    fn autosave_explicit_retry_flushes_pending_but_not_clean() {
        let start = Instant::now();
        let mut autosave = ComposerAutosave::new(0);
        autosave.observe(1, start);
        let retry_at = after(start, 50);
        assert_eq!(autosave.due(retry_at), None);
        autosave.retry(retry_at);
        assert_eq!(autosave.due(retry_at), Some(1));
        autosave.saved(1);
        autosave.retry(after(start, 100));
        assert_eq!(
            autosave.status(),
            ComposerAutosaveStatus::Saved { version: 1 }
        );
        assert_eq!(autosave.due(after(start, 100)), None);
    }

    #[test]
    fn autosave_failure_pauses_ticks_and_edits_until_explicit_retry() {
        for outcome_unknown in [false, true] {
            let start = Instant::now();
            let mut autosave = ComposerAutosave::new(0);
            autosave.observe(1, start);
            assert_eq!(autosave.due(after(start, 500)), Some(1));
            autosave.failed(1, "save failed".to_owned(), outcome_unknown);
            assert_eq!(
                autosave.status(),
                ComposerAutosaveStatus::Failed {
                    version: 1,
                    reason: "save failed",
                    outcome_unknown,
                }
            );
            assert_eq!(autosave.due(after(start, 600)), None);
            autosave.observe(2, after(start, 700));
            assert_eq!(
                autosave.status(),
                ComposerAutosaveStatus::Failed {
                    version: 1,
                    reason: "save failed",
                    outcome_unknown,
                }
            );
            assert_eq!(autosave.due(after(start, 10_000)), None);
            autosave.saved(1);
            assert_eq!(autosave.due(after(start, 10_000)), None);

            let retry_at = after(start, 10_000);
            autosave.retry(retry_at);
            assert_eq!(
                autosave.status(),
                ComposerAutosaveStatus::Pending { version: 2 }
            );
            assert_eq!(autosave.due(retry_at), Some(2));
            autosave.observe(3, after(start, 10_001));
            assert_eq!(autosave.due(after(start, 10_001)), Some(3));
            autosave.saved(3);
            assert_eq!(
                autosave.status(),
                ComposerAutosaveStatus::Saved { version: 3 }
            );
        }
    }

    #[test]
    fn autosave_reset_discards_previous_session_timing_and_failure() {
        let start = Instant::now();
        let mut autosave = ComposerAutosave::new(10);
        autosave.observe(11, start);
        autosave.reset(2);
        assert_eq!(
            autosave.status(),
            ComposerAutosaveStatus::Saved { version: 2 }
        );
        assert_eq!(autosave.due(after(start, 2_000)), None);

        autosave.observe(3, after(start, 2_100));
        assert_eq!(autosave.due(after(start, 2_599)), None);
        assert_eq!(autosave.due(after(start, 2_600)), Some(3));
        autosave.failed(3, "unknown".to_owned(), true);
        autosave.reset(20);
        assert_eq!(
            autosave.status(),
            ComposerAutosaveStatus::Saved { version: 20 }
        );
        assert_eq!(autosave.due(after(start, 10_000)), None);
        autosave.observe(21, after(start, 10_100));
        assert_eq!(autosave.due(after(start, 10_599)), None);
        assert_eq!(autosave.due(after(start, 10_600)), Some(21));
    }
}
