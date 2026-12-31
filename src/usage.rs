use codepursuit_core::{
    ContextCompactionRejection, ExecutionTransaction, ModelAttemptOutcome, ProviderEvent,
    ProviderRequestModels, ProviderTerminalCause, ProviderUsage, ReducerEvent, UsageFinality,
    UsageSource,
};
use codepursuit_protocol::{ModelAttemptId, SessionId, TurnId};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

const RECENT_REQUESTS: usize = 10;

pub(crate) fn goal_pending_text(pending: u64) -> String {
    let mut text = format!("Unsettled Provider requests: {pending}.");
    if pending > 0 {
        text.push_str(" Requests already sent may still add to the token total.");
    }
    text
}

pub(crate) fn goal_denial_for(
    store: &codepursuit_storage::SessionGoalStore,
    session_id: &SessionId,
    reason: &str,
) -> String {
    match store.pending_count_for(session_id) {
        Ok(pending) => format!("{reason}. {}", goal_pending_text(pending)),
        Err(error) => format!("{reason}. Could not count unsettled requests: {error}"),
    }
}

/// Keep untrusted identities on one line, escaping terminal and directional controls.
pub(crate) fn display_identity(value: &str) -> String {
    value.escape_debug().to_string()
}

pub(crate) fn provider_usage_tokens(
    events: &[ProviderEvent],
    attempt_id: &ModelAttemptId,
) -> Option<u64> {
    events
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::UsageObserved {
                attempt_id: event_attempt,
                usage,
            } if event_attempt == attempt_id
                && usage.source() == UsageSource::ProviderReported
                && usage.finality() == UsageFinality::Final =>
            {
                Some(usage)
            }
            _ => None,
        })
        .next_back()
        .and_then(|usage| usage.total_tokens().or_else(|| input_output_sum(usage)))
}

fn input_output_sum(usage: &ProviderUsage) -> Option<u64> {
    usage.input_tokens()?.checked_add(usage.output_tokens()?)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UsageSnapshot {
    current_turn: Option<UsageGroup>,
    session: UsageGroup,
    compactions: UsageGroup,
    committed_compactions: usize,
    rejected_compactions: usize,
    requests: Arc<[RequestUsage]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UsageSection {
    pub(crate) title: &'static str,
    pub(crate) rows: Vec<UsageRow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UsageRow {
    pub(crate) label: &'static str,
    pub(crate) value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct UsageGroup {
    attempts: usize,
    local_estimate: usize,
    provisional_no_final: usize,
    unsettled: usize,
    no_usage: usize,
    not_sent: usize,
    input_excluding_cache_reads: Counter,
    ordinary_input: Counter,
    final_tokens: TokenCounts,
    provisional_tokens: TokenCounts,
    estimated_tokens: TokenCounts,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct TokenCounts {
    observations: usize,
    input: Counter,
    output: Counter,
    cache_creation_input: Counter,
    cached_input: Counter,
    reasoning: Counter,
    total: Counter,
    derived: Counter,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Counter {
    sum: u128,
    known: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct AttemptUsage {
    pub(crate) provider_final: Option<ProviderUsage>,
    pub(crate) local_estimate: Option<ProviderUsage>,
    pub(crate) provisional: Option<ProviderUsage>,
    pub(crate) not_sent: bool,
}

impl AttemptUsage {
    fn record(&mut self, usage: &ProviderUsage) {
        match (usage.source(), usage.finality()) {
            (UsageSource::ProviderReported, UsageFinality::Final) => {
                self.provider_final = Some(usage.clone());
            }
            (UsageSource::LocalEstimate, _) => self.local_estimate = Some(usage.clone()),
            (UsageSource::ProviderReported, UsageFinality::Provisional) => {
                self.provisional = Some(usage.clone());
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RequestUsage {
    pub(crate) turn_id: TurnId,
    pub(crate) attempt_id: Option<ModelAttemptId>,
    pub(crate) models: Option<ProviderRequestModels>,
    pub(crate) usage: AttemptUsage,
    pub(crate) status: RequestStatus,
    pub(crate) retry_scheduled: bool,
    pub(crate) response_rejected: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestStatus {
    Unsettled,
    Unknown,
    Main(ModelAttemptOutcome),
    Compacted,
    CompactionRejected,
}

impl RequestUsage {
    pub(crate) fn row(&self) -> UsageRow {
        let (label, status) = match self.status {
            RequestStatus::Compacted => ("Compaction", "committed"),
            RequestStatus::CompactionRejected => ("Compaction", "rejected"),
            _ if self.usage.not_sent => ("Main request", "not sent"),
            RequestStatus::Unsettled => ("Main request", "unsettled"),
            RequestStatus::Unknown => ("Main request", "unknown"),
            RequestStatus::Main(outcome) => (
                "Main request",
                match outcome {
                    ModelAttemptOutcome::Completed => "completed",
                    ModelAttemptOutcome::Incomplete => "incomplete",
                    ModelAttemptOutcome::Refused => "refused",
                    ModelAttemptOutcome::Failed => "failed",
                    ModelAttemptOutcome::Cancelled => "cancelled",
                    ModelAttemptOutcome::OutcomeUnknown => "outcome unknown",
                },
            ),
        };
        let identity = |value: Option<&str>| {
            value
                .map(display_identity)
                .unwrap_or_else(|| "unknown".to_owned())
        };
        let id = identity(self.attempt_id.as_ref().map(ModelAttemptId::as_str));
        let requested = identity(
            self.models
                .as_ref()
                .map(|models| models.requested().as_str()),
        );
        let reported = identity(
            self.models
                .as_ref()
                .and_then(|models| models.reported())
                .map(|model| model.as_str()),
        );
        let mut parts = vec![format!(
            "attempt_id={id} · requested={requested} · reported={reported} · {status}"
        )];
        if self.retry_scheduled {
            parts.push("retry scheduled".to_owned());
        }
        if self.response_rejected {
            parts.push("response rejected locally".to_owned());
        }
        if !self.usage.not_sent {
            let mut observed = false;
            for (source, observation) in [
                ("Provider final", &self.usage.provider_final),
                ("Provider provisional", &self.usage.provisional),
                ("Local estimate", &self.usage.local_estimate),
            ] {
                if let Some(usage) = observation {
                    let mut counters = TokenCounts::default();
                    counters.add(usage);
                    parts.push(format!("{source} {}", counters.compact(1)));
                    observed = true;
                }
            }
            if !observed {
                parts.push("usage unknown".to_owned());
            }
        }
        UsageRow {
            label,
            value: parts.join(" · "),
        }
    }
}

pub(crate) fn snapshot(
    session_id: &SessionId,
    current_turn_id: Option<&TurnId>,
    records: &[ExecutionTransaction],
) -> UsageSnapshot {
    // Index into the journal order so a later terminal or retry never moves the request.
    let mut attempts = HashMap::new();
    let mut requests = Vec::new();
    let mut terminal_turns = HashSet::<TurnId>::new();
    let mut compactions = UsageGroup::default();
    let mut committed_compactions = 0;
    let mut rejected_compactions = 0;
    let rewind_attempt_id = crate::rewind::rewind_attempt_id(session_id);

    for transaction in records {
        for record in transaction.events() {
            if record.session_id() != session_id {
                continue;
            }
            if matches!(
                record.event(),
                ReducerEvent::ModelAttemptStarted { attempt_id }
                    | ReducerEvent::ModelAttemptTerminalRecorded { attempt_id, .. }
                    | ReducerEvent::ProviderUsageRecorded { attempt_id, .. }
                    | ReducerEvent::ProviderRetryScheduled { attempt_id, .. }
                    | ReducerEvent::ProviderResponseRejectionRecorded { attempt_id, .. }
                    | ReducerEvent::ProviderTerminalDetailRecorded { attempt_id, .. }
                    | ReducerEvent::ProviderDispatchNotStartedRecorded { attempt_id, .. }
                    if attempt_id == &rewind_attempt_id
            ) {
                continue;
            }
            match record.event() {
                ReducerEvent::ModelAttemptStarted { attempt_id } => {
                    attempts.insert(attempt_id, requests.len());
                    requests.push(RequestUsage {
                        turn_id: record.turn_id().clone(),
                        attempt_id: Some(attempt_id.clone()),
                        models: None,
                        usage: AttemptUsage::default(),
                        status: RequestStatus::Unsettled,
                        retry_scheduled: false,
                        response_rejected: false,
                    });
                }
                ReducerEvent::ModelAttemptTerminalRecorded {
                    attempt_id,
                    outcome,
                } => {
                    requests[attempts[attempt_id]].status = RequestStatus::Main(*outcome);
                }
                ReducerEvent::ProviderUsageRecorded { attempt_id, usage } => {
                    requests[attempts[attempt_id]].usage.record(usage);
                }
                ReducerEvent::ProviderDispatchNotStartedRecorded { attempt_id, .. } => {
                    requests[attempts[attempt_id]].usage.not_sent = true;
                }
                ReducerEvent::ProviderTerminalDetailRecorded {
                    attempt_id,
                    terminal,
                } => {
                    let request = &mut requests[attempts[attempt_id]];
                    request.models = terminal.models().cloned();
                    if matches!(terminal.cause(), Some(ProviderTerminalCause::NotDispatched)) {
                        request.usage.not_sent = true;
                    }
                }
                ReducerEvent::ProviderRetryScheduled { attempt_id, .. } => {
                    requests[attempts[attempt_id]].retry_scheduled = true;
                }
                ReducerEvent::ProviderResponseRejectionRecorded { attempt_id, .. } => {
                    requests[attempts[attempt_id]].response_rejected = true;
                }
                ReducerEvent::TurnCommitted
                | ReducerEvent::TurnInterrupted
                | ReducerEvent::TurnFailed { .. }
                | ReducerEvent::RecoveryRequired => {
                    terminal_turns.insert(record.turn_id().clone());
                }
                ReducerEvent::ContextCompacted { summary }
                    if summary.elapsed_millis().is_some() || summary.request_models().is_some() =>
                {
                    committed_compactions += 1;
                    let models = summary.request_models();
                    let usage = observed_usage(summary.usage());
                    compactions.add(&usage, true);
                    requests.push(RequestUsage {
                        turn_id: record.turn_id().clone(),
                        attempt_id: models.map(|(id, _)| id.clone()),
                        models: models.map(|(_, pair)| pair.clone()),
                        usage,
                        status: RequestStatus::Compacted,
                        retry_scheduled: false,
                        response_rejected: false,
                    });
                }
                ReducerEvent::FailedContextCompactionRecorded {
                    attempt_id,
                    models,
                    rejection,
                    usage,
                    ..
                } => {
                    rejected_compactions += 1;
                    let usage = observed_usage(usage);
                    compactions.add(&usage, true);
                    requests.push(RequestUsage {
                        turn_id: record.turn_id().clone(),
                        attempt_id: Some(attempt_id.clone()),
                        models: models.clone(),
                        usage,
                        status: RequestStatus::CompactionRejected,
                        retry_scheduled: false,
                        response_rejected: matches!(
                            rejection,
                            ContextCompactionRejection::ResponseRejected(_)
                        ),
                    });
                }
                _ => {}
            }
        }
    }

    let mut session = UsageGroup::default();
    let mut current_turn = UsageGroup::default();
    for index in attempts.into_values() {
        let request = &mut requests[index];
        let turn_id = &request.turn_id;
        // Older Turns may end without a separate attempt terminal.
        if request.status == RequestStatus::Unsettled && terminal_turns.contains(turn_id) {
            request.status = RequestStatus::Unknown;
        }
        let terminal = request.status != RequestStatus::Unsettled;
        session.add(&request.usage, terminal);
        if current_turn_id == Some(turn_id) {
            current_turn.add(&request.usage, terminal);
        }
    }

    UsageSnapshot {
        current_turn: current_turn_id.map(|_| current_turn),
        session,
        compactions,
        requests: requests.into(),
        committed_compactions,
        rejected_compactions,
    }
}

impl UsageSnapshot {
    /// All saved requests in journal order, including those outside the status page.
    pub(crate) fn requests(&self) -> &[RequestUsage] {
        &self.requests
    }

    pub(crate) fn request_rows(&self) -> Vec<UsageRow> {
        self.requests().iter().map(RequestUsage::row).collect()
    }

    pub(crate) fn sections(&self) -> Vec<UsageSection> {
        let mut sections = Vec::with_capacity(5);
        if let Some(current_turn) = &self.current_turn {
            sections.push(group_section(
                "Current Turn model usage",
                "No main-model attempts recorded for this Turn.",
                current_turn,
                true,
            ));
        }
        sections.push(group_section(
            "Session main-model usage",
            "No main-model attempts recorded in this Session.",
            &self.session,
            true,
        ));
        let mut compactions = group_section(
            "Compaction usage",
            "No saved compaction results recorded.",
            &self.compactions,
            false,
        );
        compactions.rows.insert(
            0,
            UsageRow {
                label: "Compaction outcomes",
                value: format!(
                    "{} committed; {} rejected",
                    self.committed_compactions, self.rejected_compactions
                ),
            },
        );
        sections.push(compactions);
        if !self.requests.is_empty() {
            let omitted = self.requests.len().saturating_sub(RECENT_REQUESTS);
            let rows = if omitted == 0 {
                self.request_rows()
            } else {
                let mut rows = vec![UsageRow {
                    label: "Showing",
                    value: format!(
                        "Latest {RECENT_REQUESTS} of {} requests ({omitted} earlier omitted)",
                        self.requests.len()
                    ),
                }];
                rows.extend(self.requests[omitted..].iter().map(RequestUsage::row));
                rows
            };
            sections.push(UsageSection {
                title: "Recent requests",
                rows,
            });
        }
        sections.push(UsageSection {
            title: "Usage coverage",
            rows: vec![UsageRow {
                label: "Scope",
                value: "Saved request facts; transport errors, cancellation and other compaction outcomes may be absent; not a full request or cost ledger.".to_owned(),
            }],
        });
        sections
    }
}

impl UsageGroup {
    fn add(&mut self, attempt: &AttemptUsage, terminal: bool) {
        self.attempts += 1;
        if attempt.not_sent {
            self.not_sent += 1;
            return;
        }
        if !terminal {
            self.unsettled += 1;
        }
        if let Some(usage) = &attempt.provisional {
            self.provisional_tokens.add(usage);
        }
        if let Some(usage) = &attempt.local_estimate {
            self.estimated_tokens.add(usage);
        }
        let Some(usage) = attempt.provider_final.as_ref() else {
            if attempt.provisional.is_some() {
                self.provisional_no_final += 1;
            } else if attempt.local_estimate.is_some() {
                self.local_estimate += 1;
            } else if terminal {
                self.no_usage += 1;
            }
            return;
        };

        self.final_tokens.add(usage);
        if let (Some(input), Some(cached)) = (usage.input_tokens(), usage.cached_input_tokens())
            && let Some(input_excluding_cache_reads) = input.checked_sub(cached)
        {
            self.input_excluding_cache_reads
                .add(Some(input_excluding_cache_reads));
            if let Some(creation) = usage.cache_creation_input_tokens() {
                self.ordinary_input
                    .add(Some(input_excluding_cache_reads - creation));
            }
        }
    }
}

impl TokenCounts {
    fn add(&mut self, usage: &ProviderUsage) {
        self.observations += 1;
        self.input.add(usage.input_tokens());
        self.output.add(usage.output_tokens());
        self.cache_creation_input
            .add(usage.cache_creation_input_tokens());
        self.cached_input.add(usage.cached_input_tokens());
        self.reasoning.add(usage.reasoning_tokens());
        self.total.add(usage.total_tokens());
        if usage.total_tokens().is_none() {
            self.derived.add(input_output_sum(usage));
        }
    }

    fn compact(&self, attempts: usize) -> String {
        let mut parts = Vec::new();
        for (label, counter) in [
            ("input", &self.input),
            ("output", &self.output),
            ("cache creation", &self.cache_creation_input),
            ("cache read", &self.cached_input),
            ("reasoning", &self.reasoning),
            ("total", &self.total),
            ("derived (input + output)", &self.derived),
        ] {
            if counter.known == 0 {
                if label == "total" {
                    parts.push("total=unknown".to_owned());
                }
            } else if counter.known == attempts {
                parts.push(format!("{label}={}", counter.sum));
            } else {
                parts.push(format!(
                    "{label}={} ({}/{attempts} attempts)",
                    counter.sum, counter.known
                ));
            }
        }
        parts.join(", ")
    }
}

impl Counter {
    fn add(&mut self, value: Option<u64>) {
        if let Some(value) = value {
            self.sum += u128::from(value);
            self.known += 1;
        }
    }

    fn display(&self, attempts: usize, coverage: &str) -> String {
        let coverage = format!("{}/{} {coverage}", self.known, attempts);
        if self.known == 0 {
            format!("unknown ({coverage})")
        } else {
            format!("{} tokens ({coverage})", self.sum)
        }
    }
}

fn group_section(
    title: &'static str,
    empty: &'static str,
    group: &UsageGroup,
    show_unsettled: bool,
) -> UsageSection {
    if group.attempts == 0 {
        return UsageSection {
            title,
            rows: vec![UsageRow {
                label: "Requests",
                value: empty.to_owned(),
            }],
        };
    }

    let tokens = &group.final_tokens;
    let mut section = UsageSection {
        title,
        rows: vec![
            UsageRow {
                label: "Provider-final usage",
                value: format!(
                    "{}/{} recorded attempts",
                    tokens.observations, group.attempts
                ),
            },
            UsageRow {
                label: "Local-estimate-only attempts",
                value: group.local_estimate.to_string(),
            },
            UsageRow {
                label: "Provider-provisional attempts (no final)",
                value: group.provisional_no_final.to_string(),
            },
            UsageRow {
                label: "No-usage attempts",
                value: group.no_usage.to_string(),
            },
            UsageRow {
                label: "Not sent attempts",
                value: group.not_sent.to_string(),
            },
            UsageRow {
                label: "Input (sum across requests; not current context)",
                value: tokens.input.display(group.attempts, "attempts"),
            },
            UsageRow {
                label: "Output",
                value: tokens.output.display(group.attempts, "attempts"),
            },
            UsageRow {
                label: "Cache creation input",
                value: tokens
                    .cache_creation_input
                    .display(group.attempts, "attempts"),
            },
            UsageRow {
                label: "Cache read input",
                value: tokens.cached_input.display(group.attempts, "attempts"),
            },
            UsageRow {
                label: "Input excluding cache reads",
                value: group
                    .input_excluding_cache_reads
                    .display(group.attempts, "paired input/cache read counters"),
            },
            UsageRow {
                label: "Ordinary input",
                value: group
                    .ordinary_input
                    .display(group.attempts, "input/cache read/cache creation counters"),
            },
            UsageRow {
                label: "Reasoning (included in output)",
                value: tokens.reasoning.display(group.attempts, "attempts"),
            },
            UsageRow {
                label: "Total",
                value: tokens.total.display(group.attempts, "attempts"),
            },
        ],
    };
    if show_unsettled {
        section.rows.insert(
            3,
            UsageRow {
                label: "Unsettled attempts",
                value: group.unsettled.to_string(),
            },
        );
    }
    if tokens.derived.known > 0 {
        section.rows.push(UsageRow {
            label: "Derived total (input + output when no total was reported)",
            value: tokens.derived.display(group.attempts, "attempts"),
        });
    }
    for (label, counts) in [
        (
            "Provider provisional (latest per attempt)",
            &group.provisional_tokens,
        ),
        (
            "Local estimate (latest per attempt)",
            &group.estimated_tokens,
        ),
    ] {
        if counts.observations > 0 {
            section.rows.push(UsageRow {
                label,
                value: counts.compact(group.attempts),
            });
        }
    }
    section
}

fn observed_usage(usages: &[ProviderUsage]) -> AttemptUsage {
    let mut attempt = AttemptUsage::default();
    for usage in usages {
        attempt.record(usage);
    }
    attempt
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_core::{ContextSummary, ExecutionEventRecord, ProviderModelIdentity};
    use codepursuit_protocol::{
        CommandId, ContextEpoch, EventId, EventSequence, EventTimestamp, TimestampSource,
    };

    fn usage(
        source: UsageSource,
        finality: UsageFinality,
        input: Option<u64>,
        output: Option<u64>,
        cached: Option<u64>,
        reasoning: Option<u64>,
        total: Option<u64>,
    ) -> ProviderUsage {
        ProviderUsage::new(source, finality, input, output, cached, reasoning, total).unwrap()
    }

    fn provider_observation(attempt_id: &ModelAttemptId, usage: ProviderUsage) -> ProviderEvent {
        ProviderEvent::UsageObserved {
            attempt_id: attempt_id.clone(),
            usage,
        }
    }

    #[test]
    fn provider_usage_tokens_accepts_reported_total_only() {
        let attempt = ModelAttemptId::new("goal-usage-attempt").unwrap();
        let total_only = [provider_observation(
            &attempt,
            usage(
                UsageSource::ProviderReported,
                UsageFinality::Final,
                None,
                None,
                None,
                None,
                Some(157),
            ),
        )];
        assert_eq!(provider_usage_tokens(&total_only, &attempt), Some(157));
    }

    #[test]
    fn provider_usage_tokens_prefers_reported_total_above_parts() {
        let attempt = ModelAttemptId::new("goal-usage-attempt").unwrap();
        let total_exceeds_parts = [provider_observation(
            &attempt,
            usage(
                UsageSource::ProviderReported,
                UsageFinality::Final,
                Some(100),
                Some(7),
                Some(20),
                Some(30),
                Some(157),
            )
            .with_cache_creation_input_tokens(Some(35))
            .unwrap(),
        )];
        assert_eq!(
            provider_usage_tokens(&total_exceeds_parts, &attempt),
            Some(157)
        );
    }

    #[test]
    fn provider_usage_tokens_sums_only_input_and_output_without_a_total() {
        let attempt = ModelAttemptId::new("goal-usage-attempt").unwrap();
        let events = [provider_observation(
            &attempt,
            usage(
                UsageSource::ProviderReported,
                UsageFinality::Final,
                Some(120),
                Some(37),
                Some(40),
                Some(30),
                None,
            )
            .with_cache_creation_input_tokens(Some(25))
            .unwrap(),
        )];

        assert_eq!(provider_usage_tokens(&events, &attempt), Some(157));
    }

    #[test]
    fn provider_usage_tokens_selects_latest_matching_final_even_when_incomplete() {
        let attempt = ModelAttemptId::new("goal-usage-attempt").unwrap();
        let other = ModelAttemptId::new("goal-other-attempt").unwrap();
        let mut events = vec![
            provider_observation(
                &attempt,
                usage(
                    UsageSource::ProviderReported,
                    UsageFinality::Final,
                    Some(2),
                    Some(3),
                    None,
                    None,
                    Some(5),
                ),
            ),
            provider_observation(
                &attempt,
                usage(
                    UsageSource::ProviderReported,
                    UsageFinality::Provisional,
                    None,
                    None,
                    None,
                    None,
                    Some(900),
                ),
            ),
            provider_observation(
                &other,
                usage(
                    UsageSource::ProviderReported,
                    UsageFinality::Final,
                    None,
                    None,
                    None,
                    None,
                    Some(800),
                ),
            ),
            provider_observation(
                &attempt,
                usage(
                    UsageSource::LocalEstimate,
                    UsageFinality::Provisional,
                    None,
                    None,
                    None,
                    None,
                    Some(700),
                ),
            ),
        ];
        assert_eq!(provider_usage_tokens(&events, &attempt), Some(5));

        events.push(provider_observation(
            &attempt,
            usage(
                UsageSource::ProviderReported,
                UsageFinality::Final,
                Some(120),
                Some(37),
                Some(40),
                Some(30),
                Some(157),
            ),
        ));
        assert_eq!(provider_usage_tokens(&events, &attempt), Some(157));

        let later_provisional = events[1].clone();
        let later_other_attempt = events[2].clone();
        events.push(provider_observation(
            &attempt,
            usage(
                UsageSource::ProviderReported,
                UsageFinality::Final,
                Some(100),
                None,
                None,
                Some(30),
                None,
            ),
        ));
        events.extend([later_provisional, later_other_attempt]);
        assert_eq!(provider_usage_tokens(&events, &attempt), None);
    }

    #[test]
    fn provider_usage_tokens_returns_unknown_for_missing_parts_and_overflow() {
        let attempt = ModelAttemptId::new("goal-usage-attempt").unwrap();
        for (input, output) in [
            (None, Some(7)),
            (Some(100), None),
            (Some(u64::MAX), Some(1)),
        ] {
            let events = [provider_observation(
                &attempt,
                usage(
                    UsageSource::ProviderReported,
                    UsageFinality::Final,
                    input,
                    output,
                    None,
                    None,
                    None,
                ),
            )];
            assert_eq!(provider_usage_tokens(&events, &attempt), None);
        }
    }

    fn event(
        index: u64,
        session_id: &SessionId,
        turn_id: &TurnId,
        event: ReducerEvent,
    ) -> ExecutionEventRecord {
        ExecutionEventRecord::new(
            EventId::new(format!("usage-event-{index}")).unwrap(),
            session_id.clone(),
            turn_id.clone(),
            EventSequence(index),
            EventTimestamp {
                unix_milliseconds: i64::try_from(index).unwrap(),
                source: TimestampSource::new("usage-fixture-clock").unwrap(),
            },
            event,
        )
    }

    fn transaction(events: Vec<ExecutionEventRecord>) -> ExecutionTransaction {
        ExecutionTransaction::new(
            CommandId::new("usage-fixture-command").unwrap(),
            codepursuit_protocol::Revision(0),
            codepursuit_protocol::Revision(1),
            events,
            Vec::new(),
        )
    }

    fn transaction_at(revision: u64, event: ExecutionEventRecord) -> ExecutionTransaction {
        ExecutionTransaction::new(
            CommandId::new(format!("usage-fixture-command-{revision}")).unwrap(),
            codepursuit_protocol::Revision(revision),
            codepursuit_protocol::Revision(revision + 1),
            vec![event],
            Vec::new(),
        )
    }

    fn start(
        events: &mut Vec<ExecutionEventRecord>,
        index: &mut u64,
        session: &SessionId,
        turn: &TurnId,
        attempt: &str,
    ) {
        events.push(event(
            *index,
            session,
            turn,
            ReducerEvent::ModelAttemptStarted {
                attempt_id: ModelAttemptId::new(attempt).unwrap(),
            },
        ));
        *index += 1;
    }

    fn observe(
        events: &mut Vec<ExecutionEventRecord>,
        index: &mut u64,
        session: &SessionId,
        turn: &TurnId,
        attempt: &str,
        usage: ProviderUsage,
    ) {
        events.push(event(
            *index,
            session,
            turn,
            ReducerEvent::ProviderUsageRecorded {
                attempt_id: ModelAttemptId::new(attempt).unwrap(),
                usage,
            },
        ));
        *index += 1;
    }

    fn row<'a>(sections: &'a [UsageSection], title: &str, label: &str) -> &'a str {
        sections
            .iter()
            .find(|section| section.title == title)
            .unwrap()
            .rows
            .iter()
            .find(|row| row.label == label)
            .unwrap()
            .value
            .as_str()
    }

    fn models(requested: &str, reported: Option<&str>) -> ProviderRequestModels {
        ProviderRequestModels::new(
            ProviderModelIdentity::new(requested).unwrap(),
            reported.map(|value| ProviderModelIdentity::new(value).unwrap()),
        )
    }

    #[test]
    fn request_rows_separate_latest_observations_and_derive_only_missing_totals() {
        let session = SessionId::new("mixed-usage").unwrap();
        let turn = TurnId::new("mixed-turn").unwrap();
        let mut events = Vec::new();
        let mut index = 1;
        start(&mut events, &mut index, &session, &turn, "mixed");
        let provisional = |input| {
            usage(
                UsageSource::ProviderReported,
                UsageFinality::Provisional,
                Some(input),
                Some(1),
                None,
                None,
                Some(input + 1),
            )
        };
        for observed in [
            usage(
                UsageSource::LocalEstimate,
                UsageFinality::Provisional,
                Some(50),
                None,
                None,
                None,
                None,
            ),
            provisional(1),
            provisional(10),
            usage(
                UsageSource::ProviderReported,
                UsageFinality::Final,
                Some(120),
                Some(37),
                Some(40),
                Some(30),
                None,
            )
            .with_cache_creation_input_tokens(Some(25))
            .unwrap(),
        ] {
            observe(&mut events, &mut index, &session, &turn, "mixed", observed);
        }
        let snapshot = snapshot(&session, Some(&turn), &[transaction(events)]);
        let sections = snapshot.sections();
        let title = "Session main-model usage";
        assert_eq!(row(&sections, title, "Total"), "unknown (0/1 attempts)");
        assert_eq!(
            row(
                &sections,
                title,
                "Derived total (input + output when no total was reported)"
            ),
            "157 tokens (1/1 attempts)"
        );
        assert_eq!(
            row(&sections, title, "Ordinary input"),
            "55 tokens (1/1 input/cache read/cache creation counters)"
        );
        assert_eq!(
            row(
                &sections,
                title,
                "Provider provisional (latest per attempt)"
            ),
            "input=10, output=1, total=11"
        );
        assert_eq!(
            row(&sections, title, "Local estimate (latest per attempt)"),
            "input=50, total=unknown"
        );
        let details = snapshot.request_rows();
        assert_eq!(details.len(), 1);
        let value = &details[0].value;
        assert!(value.contains("Provider final input=120, output=37, cache creation=25, cache read=40, reasoning=30, total=unknown, derived (input + output)=157"), "{value}");
        assert!(
            value.contains("Provider provisional input=10, output=1, total=11"),
            "{value}"
        );
        assert!(
            value.contains("Local estimate input=50, total=unknown"),
            "{value}"
        );
        assert!(
            value.contains("requested=unknown · reported=unknown · unsettled"),
            "{value}"
        );
    }

    #[test]
    fn request_models_retries_and_compactions_keep_their_order_after_reopen() {
        use codepursuit_core::{
            MAX_CONTEXT_FRAGMENT_BYTES, ProviderFailureClass, ProviderRetryAdvice,
            ProviderTerminal, ReducerAction, ResponseRejection, SafeProviderError,
            SemanticLedgerEntry, TurnInputSource,
        };
        use codepursuit_storage::SqliteRuntimeJournal;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.db");
        let session = SessionId::new("usage-reopen").unwrap();
        let turn = TurnId::new("usage-retry").unwrap();
        let mut journal = SqliteRuntimeJournal::create(&path, session.clone()).unwrap();
        let mut commit = |command: &str, action, ledger| {
            crate::commit_action(
                &mut journal,
                CommandId::new(command).unwrap(),
                action,
                ledger,
            )
            .unwrap();
        };
        commit(
            "start",
            ReducerAction::StartTurn {
                turn_id: turn.clone(),
            },
            vec![SemanticLedgerEntry::UserInputAccepted {
                turn_id: turn.clone(),
                source: TurnInputSource::User,
                input: "Check the input".to_owned(),
                attachments: vec![],
            }],
        );
        let first = ModelAttemptId::new("initial").unwrap();
        let retry = ModelAttemptId::new("retry").unwrap();
        let error =
            SafeProviderError::new(ProviderFailureClass::Overload, "http_503", "unavailable")
                .unwrap();
        let failed = |attempt_id, terminal, usage| ReducerAction::RecordProviderBatch {
            attempt_id,
            terminal,
            usage,
            assistant_items: vec![],
            diagnostics: vec![],
            continuation_offer: None,
            observation: None,
            proposals: vec![],
        };
        let counted = |total| {
            usage(
                UsageSource::ProviderReported,
                UsageFinality::Final,
                None,
                None,
                None,
                None,
                Some(total),
            )
        };
        commit(
            "send",
            ReducerAction::StartModelAttempt {
                attempt_id: first.clone(),
            },
            vec![],
        );
        commit(
            "overload",
            failed(
                first.clone(),
                ProviderTerminal::failed(
                    error
                        .clone()
                        .with_retry_advice(ProviderRetryAdvice::new(Some(1000))),
                )
                .with_models(models("A", Some("B"))),
                vec![counted(6)],
            ),
            vec![],
        );
        commit(
            "schedule",
            ReducerAction::ScheduleProviderRetry {
                attempt_id: first,
                retry_at_unix_ms: 1000,
            },
            vec![],
        );
        commit(
            "retry",
            ReducerAction::StartModelAttempt {
                attempt_id: retry.clone(),
            },
            vec![],
        );
        commit(
            "no-usage",
            failed(
                retry,
                ProviderTerminal::failed(error).with_models(models("A", None)),
                vec![],
            ),
            vec![],
        );
        commit("end", ReducerAction::FailTurn { reason: None }, vec![]);
        commit(
            "reject",
            ReducerAction::RecordFailedContextCompaction {
                attempt_id: ModelAttemptId::new("shorten").unwrap(),
                models: Some(models("C", Some("D"))),
                rejection: ContextCompactionRejection::EmptySummary,
                usage: vec![counted(7)],
                elapsed_millis: Some(15),
            },
            vec![],
        );
        commit(
            "reject-response",
            ReducerAction::RecordFailedContextCompaction {
                attempt_id: ModelAttemptId::new("oversized").unwrap(),
                models: Some(models("C", Some("E"))),
                rejection: ContextCompactionRejection::ResponseRejected(
                    ResponseRejection::AssistantTextCapacityExceeded {
                        actual_bytes: MAX_CONTEXT_FRAGMENT_BYTES + 1,
                        limit_bytes: MAX_CONTEXT_FRAGMENT_BYTES,
                    },
                ),
                usage: vec![counted(13)],
                elapsed_millis: Some(20),
            },
            vec![],
        );
        let summary = ContextSummary::new(ContextEpoch(1), 1, "Saved facts")
            .unwrap()
            .with_request_models(ModelAttemptId::new("save").unwrap(), models("C", None))
            .with_compaction_metrics(vec![counted(11)], Some(23));
        commit(
            "compact",
            ReducerAction::CompactContext {
                summary: summary.clone(),
            },
            vec![SemanticLedgerEntry::ContextSummaryCommitted { summary }],
        );
        let before = snapshot(&session, Some(&turn), journal.records());
        drop(journal);
        let reopened = SqliteRuntimeJournal::open_read_only(&path, session.clone()).unwrap();
        let after = snapshot(&session, Some(&turn), reopened.records());
        assert_eq!(before, after);
        let report = crate::UsageReport::read(&reopened, None).unwrap().to_json();
        assert_eq!(report["schema_version"], 1);
        assert_eq!(report["session_id"], session.as_str());
        assert_eq!(report["prices_supplied"], false);
        let requests = report["requests"].as_array().unwrap();
        let [initial, retry, empty, rejected, saved] = requests.as_slice() else {
            panic!("expected two main requests and three compactions, got {requests:?}");
        };
        assert_eq!(initial["kind"], "main");
        assert_eq!(initial["retry_scheduled"], true);
        assert_eq!(retry["attempt_id"], "retry");
        for field in ["reported_model", "provider_final"] {
            assert_eq!(retry.get(field), Some(&serde_json::Value::Null));
        }
        assert_eq!(empty["status"], "rejected");
        assert_eq!(empty["response_rejected"], false);
        assert_eq!(rejected["kind"], "compaction");
        assert_eq!(rejected["attempt_id"], "oversized");
        assert_eq!(rejected["status"], "rejected");
        assert_eq!(rejected["response_rejected"], true);
        assert_eq!(rejected["requested_model"], "C");
        assert_eq!(rejected["reported_model"], "E");
        assert_eq!(rejected["provider_final"]["total_tokens"], 13);
        for field in [
            "provider_provisional",
            "local_estimate",
            "estimated_usd",
            "billed_usd",
        ] {
            assert_eq!(rejected.get(field), Some(&serde_json::Value::Null));
        }
        assert_eq!(saved["status"], "committed");
        assert_eq!(saved["response_rejected"], false);
        let rows = after.request_rows();
        assert_eq!(rows.len(), 5);
        for (record, (label, expected)) in rows.iter().zip([
            ("Main request", "attempt_id=initial · requested=A · reported=B · failed · retry scheduled · Provider final total=6"),
            ("Main request", "attempt_id=retry · requested=A · reported=unknown · failed · usage unknown"),
            ("Compaction", "attempt_id=shorten · requested=C · reported=D · rejected · Provider final total=7"),
            ("Compaction", "attempt_id=oversized · requested=C · reported=E · rejected · response rejected locally · Provider final total=13"),
            ("Compaction", "attempt_id=save · requested=C · reported=unknown · committed · Provider final total=11"),
        ]) {
            assert_eq!(record.label, label);
            assert_eq!(record.value, expected);
        }
        let sections = after.sections();
        assert_eq!(
            row(&sections, "Session main-model usage", "Total"),
            "6 tokens (1/2 attempts)"
        );
        assert_eq!(
            row(&sections, "Compaction usage", "Total"),
            "31 tokens (3/3 attempts)"
        );
    }

    #[test]
    fn status_bounds_recent_requests_and_escapes_control_and_directional_characters() {
        use codepursuit_core::ProviderTerminal;
        let session = SessionId::new("paged-usage").unwrap();
        let turn = TurnId::new("paged-turn").unwrap();
        let mut events = Vec::new();
        let mut index = 1;
        for number in 0..12 {
            let name = format!("request-{number}");
            start(&mut events, &mut index, &session, &turn, &name);
            events.push(event(
                index,
                &session,
                &turn,
                ReducerEvent::ProviderTerminalDetailRecorded {
                    attempt_id: ModelAttemptId::new(name).unwrap(),
                    terminal: ProviderTerminal::completed()
                        .with_models(models("A\n/model X", Some("B\x1b[31m\u{202e}\u{2067}"))),
                },
            ));
            index += 1;
        }
        let snapshot = snapshot(&session, Some(&turn), &[transaction(events)]);
        let sections = snapshot.sections();
        let recent = sections
            .iter()
            .find(|section| section.title == "Recent requests")
            .unwrap();
        let all = snapshot.request_rows();
        assert_eq!(snapshot.requests().len(), 12);
        assert_eq!(all.len(), 12);
        assert!(recent.rows[0].value.contains("2 earlier omitted"));
        assert_eq!(recent.rows[1..], all[2..]);
        assert!(all[0].value.starts_with("attempt_id=request-0 "));
        let last = &all[11].value;
        assert!(
            !last.contains(['\n', '\x1b', '\u{202e}', '\u{2067}']),
            "{last:?}"
        );
        assert!(last.contains(r"A\n/model X"), "{last}");
        assert!(last.contains(r"B\u{1b}[31m\u{202e}\u{2067}"), "{last}");
    }

    #[test]
    fn snapshots_deduplicate_final_observations_and_keep_turns_and_compactions_separate() {
        let session = SessionId::new("usage-root-session").unwrap();
        let first_turn = TurnId::new("usage-turn-one").unwrap();
        let current_turn = TurnId::new("usage-turn-two").unwrap();
        let mut events = Vec::new();
        let mut index = 1;

        start(
            &mut events,
            &mut index,
            &session,
            &first_turn,
            "attempt-one",
        );
        observe(
            &mut events,
            &mut index,
            &session,
            &first_turn,
            "attempt-one",
            usage(
                UsageSource::ProviderReported,
                UsageFinality::Provisional,
                Some(100),
                Some(10),
                Some(90),
                Some(4),
                Some(110),
            ),
        );
        observe(
            &mut events,
            &mut index,
            &session,
            &first_turn,
            "attempt-one",
            usage(
                UsageSource::ProviderReported,
                UsageFinality::Final,
                Some(200),
                Some(30),
                Some(150),
                Some(12),
                Some(230),
            )
            .with_cache_creation_input_tokens(Some(20))
            .unwrap(),
        );

        start(
            &mut events,
            &mut index,
            &session,
            &first_turn,
            "attempt-local",
        );
        observe(
            &mut events,
            &mut index,
            &session,
            &first_turn,
            "attempt-local",
            usage(
                UsageSource::LocalEstimate,
                UsageFinality::Provisional,
                Some(50),
                Some(5),
                None,
                None,
                None,
            ),
        );
        start(
            &mut events,
            &mut index,
            &session,
            &first_turn,
            "attempt-provisional",
        );
        observe(
            &mut events,
            &mut index,
            &session,
            &first_turn,
            "attempt-provisional",
            usage(
                UsageSource::LocalEstimate,
                UsageFinality::Provisional,
                Some(6),
                None,
                None,
                None,
                None,
            ),
        );
        observe(
            &mut events,
            &mut index,
            &session,
            &first_turn,
            "attempt-provisional",
            usage(
                UsageSource::ProviderReported,
                UsageFinality::Provisional,
                Some(7),
                None,
                None,
                None,
                None,
            ),
        );
        start(
            &mut events,
            &mut index,
            &session,
            &first_turn,
            "attempt-missing",
        );
        events.push(event(
            index,
            &session,
            &first_turn,
            ReducerEvent::TurnCommitted,
        ));
        index += 1;

        start(
            &mut events,
            &mut index,
            &session,
            &current_turn,
            "attempt-current",
        );
        observe(
            &mut events,
            &mut index,
            &session,
            &current_turn,
            "attempt-current",
            usage(
                UsageSource::ProviderReported,
                UsageFinality::Final,
                Some(40),
                None,
                None,
                Some(5),
                None,
            ),
        );

        let committed = ContextSummary::new(ContextEpoch(1), 3, "summary")
            .unwrap()
            .with_compaction_metrics(
                vec![
                    usage(
                        UsageSource::ProviderReported,
                        UsageFinality::Provisional,
                        Some(9),
                        None,
                        None,
                        None,
                        None,
                    ),
                    usage(
                        UsageSource::ProviderReported,
                        UsageFinality::Final,
                        Some(10),
                        Some(2),
                        Some(4),
                        Some(1),
                        Some(12),
                    )
                    .with_cache_creation_input_tokens(Some(3))
                    .unwrap(),
                ],
                Some(24),
            );
        events.push(event(
            index,
            &session,
            &first_turn,
            ReducerEvent::ContextCompacted { summary: committed },
        ));
        index += 1;

        let manually_supplied = ContextSummary::new(ContextEpoch(2), 1, "manual")
            .unwrap()
            .with_compaction_metrics(
                vec![usage(
                    UsageSource::ProviderReported,
                    UsageFinality::Final,
                    Some(500),
                    None,
                    None,
                    None,
                    None,
                )],
                None,
            );
        events.push(event(
            index,
            &session,
            &current_turn,
            ReducerEvent::ContextCompacted {
                summary: manually_supplied,
            },
        ));

        let summary = snapshot(&session, Some(&current_turn), &[transaction(events)]);
        let sections = summary.sections();

        assert_eq!(
            row(
                &sections,
                "Current Turn model usage",
                "Provider-final usage"
            ),
            "1/1 recorded attempts"
        );
        assert_eq!(
            row(&sections, "Current Turn model usage", "Output"),
            "unknown (0/1 attempts)"
        );
        assert_eq!(
            row(
                &sections,
                "Current Turn model usage",
                "Cache creation input"
            ),
            "unknown (0/1 attempts)"
        );
        assert_eq!(
            row(&sections, "Current Turn model usage", "Ordinary input"),
            "unknown (0/1 input/cache read/cache creation counters)"
        );
        assert_eq!(
            row(
                &sections,
                "Current Turn model usage",
                "Reasoning (included in output)"
            ),
            "5 tokens (1/1 attempts)"
        );
        assert_eq!(
            row(
                &sections,
                "Session main-model usage",
                "Provider-final usage"
            ),
            "2/5 recorded attempts"
        );
        assert_eq!(
            row(
                &sections,
                "Session main-model usage",
                "Local-estimate-only attempts"
            ),
            "1"
        );
        assert_eq!(
            row(
                &sections,
                "Session main-model usage",
                "Provider-provisional attempts (no final)"
            ),
            "1"
        );
        assert_eq!(
            row(&sections, "Session main-model usage", "No-usage attempts"),
            "1"
        );
        assert_eq!(
            row(&sections, "Session main-model usage", "Unsettled attempts"),
            "1"
        );
        assert_eq!(
            row(
                &sections,
                "Session main-model usage",
                "Input (sum across requests; not current context)"
            ),
            "240 tokens (2/5 attempts)"
        );
        assert_eq!(
            row(&sections, "Session main-model usage", "Cache read input"),
            "150 tokens (1/5 attempts)"
        );
        assert_eq!(
            row(
                &sections,
                "Session main-model usage",
                "Cache creation input"
            ),
            "20 tokens (1/5 attempts)"
        );
        assert_eq!(
            row(
                &sections,
                "Session main-model usage",
                "Input excluding cache reads"
            ),
            "50 tokens (1/5 paired input/cache read counters)"
        );
        assert_eq!(
            row(&sections, "Session main-model usage", "Ordinary input"),
            "30 tokens (1/5 input/cache read/cache creation counters)"
        );
        assert_eq!(
            row(&sections, "Session main-model usage", "Output"),
            "30 tokens (1/5 attempts)"
        );
        assert_eq!(
            row(
                &sections,
                "Session main-model usage",
                "Reasoning (included in output)"
            ),
            "17 tokens (2/5 attempts)"
        );
        assert_eq!(
            row(&sections, "Compaction usage", "Provider-final usage"),
            "1/1 recorded attempts"
        );
        assert_eq!(
            row(&sections, "Compaction usage", "Input excluding cache reads"),
            "6 tokens (1/1 paired input/cache read counters)"
        );
        assert_eq!(
            row(&sections, "Compaction usage", "Ordinary input"),
            "3 tokens (1/1 input/cache read/cache creation counters)"
        );
        assert_eq!(
            row(&sections, "Compaction usage", "Compaction outcomes"),
            "1 committed; 0 rejected"
        );
        assert!(
            sections
                .iter()
                .find(|section| section.title == "Compaction usage")
                .unwrap()
                .rows
                .iter()
                .all(|row| row.label != "Unsettled attempts")
        );
        assert!(
            row(&sections, "Usage coverage", "Scope").contains("not a full request or cost ledger")
        );
    }

    #[test]
    fn snapshot_counts_cache_breakdown_only_for_known_final_fields() {
        let session = SessionId::new("cache-breakdown-session").unwrap();
        let turn = TurnId::new("cache-breakdown-turn").unwrap();
        let zero_turn = TurnId::new("cache-breakdown-zero-turn").unwrap();
        let mut events = Vec::new();
        let mut index = 1;
        let observation = |finality, input: Option<u64>, read, creation| {
            usage(
                UsageSource::ProviderReported,
                finality,
                input,
                Some(8),
                read,
                None,
                input.map(|input| input + 8),
            )
            .with_cache_creation_input_tokens(creation)
            .unwrap()
        };

        start(&mut events, &mut index, &session, &turn, "replacement");
        for entry in [
            observation(UsageFinality::Provisional, Some(18), Some(1), Some(1)),
            observation(UsageFinality::Final, Some(25), Some(5), Some(3)),
            observation(UsageFinality::Final, Some(23), Some(4), Some(2)),
        ] {
            observe(
                &mut events,
                &mut index,
                &session,
                &turn,
                "replacement",
                entry,
            );
        }
        for (attempt, attempt_turn, input, read, creation) in [
            ("missing-creation", &turn, Some(90), Some(30), None),
            ("missing-read", &turn, Some(80), None, Some(20)),
            ("zero", &zero_turn, Some(0), Some(0), Some(0)),
            ("missing-input", &turn, None, Some(0), Some(0)),
        ] {
            start(&mut events, &mut index, &session, attempt_turn, attempt);
            observe(
                &mut events,
                &mut index,
                &session,
                attempt_turn,
                attempt,
                observation(UsageFinality::Final, input, read, creation),
            );
        }

        let sections = snapshot(&session, Some(&zero_turn), &[transaction(events)]).sections();
        for (label, expected) in [
            (
                "Input (sum across requests; not current context)",
                "193 tokens (4/5 attempts)",
            ),
            ("Cache creation input", "22 tokens (4/5 attempts)"),
            ("Cache read input", "34 tokens (4/5 attempts)"),
            (
                "Input excluding cache reads",
                "79 tokens (3/5 paired input/cache read counters)",
            ),
            (
                "Ordinary input",
                "17 tokens (2/5 input/cache read/cache creation counters)",
            ),
            ("Total", "225 tokens (4/5 attempts)"),
        ] {
            assert_eq!(row(&sections, "Session main-model usage", label), expected);
        }
        assert_eq!(
            row(
                &sections,
                "Current Turn model usage",
                "Cache creation input"
            ),
            "0 tokens (1/1 attempts)"
        );
        assert_eq!(
            row(&sections, "Current Turn model usage", "Ordinary input"),
            "0 tokens (1/1 input/cache read/cache creation counters)"
        );
    }

    #[test]
    fn started_attempt_without_usage_is_unsettled_not_no_usage() {
        let session = SessionId::new("usage-unsettled-session").unwrap();
        let turn = TurnId::new("usage-unsettled-turn").unwrap();
        let attempt = ModelAttemptId::new("usage-unsettled-attempt").unwrap();
        let records = [transaction_at(
            0,
            event(
                1,
                &session,
                &turn,
                ReducerEvent::ModelAttemptStarted {
                    attempt_id: attempt,
                },
            ),
        )];

        let sections = snapshot(&session, Some(&turn), &records).sections();
        for title in ["Current Turn model usage", "Session main-model usage"] {
            assert_eq!(row(&sections, title, "No-usage attempts"), "0");
            assert_eq!(row(&sections, title, "Unsettled attempts"), "1");
            assert_eq!(row(&sections, title, "Not sent attempts"), "0");
            assert_eq!(
                row(&sections, title, "Provider-final usage"),
                "0/1 recorded attempts"
            );
            assert_eq!(row(&sections, title, "Total"), "unknown (0/1 attempts)");
        }
    }

    #[test]
    fn final_usage_and_unknown_attempt_outcomes_are_independent() {
        use codepursuit_core::{ModelAttemptOutcome, ProviderTerminal};

        let session = SessionId::new("usage-unknown-session").unwrap();
        let turn = TurnId::new("usage-unknown-turn").unwrap();
        let mut events = Vec::new();
        let mut index = 1;
        start(&mut events, &mut index, &session, &turn, "unknown-final");
        observe(
            &mut events,
            &mut index,
            &session,
            &turn,
            "unknown-final",
            usage(
                UsageSource::ProviderReported,
                UsageFinality::Final,
                Some(11),
                Some(7),
                None,
                None,
                Some(18),
            ),
        );
        events.push(event(
            index,
            &session,
            &turn,
            ReducerEvent::ProviderTerminalDetailRecorded {
                attempt_id: ModelAttemptId::new("unknown-final").unwrap(),
                terminal: ProviderTerminal::unknown_lifecycle("response lost").unwrap(),
            },
        ));
        index += 1;
        let waiting = snapshot(&session, Some(&turn), &[transaction(events.clone())]).sections();
        for title in ["Current Turn model usage", "Session main-model usage"] {
            assert_eq!(row(&waiting, title, "Unsettled attempts"), "1");
            assert_eq!(row(&waiting, title, "No-usage attempts"), "0");
            assert_eq!(
                row(&waiting, title, "Provider-final usage"),
                "1/1 recorded attempts"
            );
            assert_eq!(row(&waiting, title, "Total"), "18 tokens (1/1 attempts)");
        }

        events.push(event(
            index,
            &session,
            &turn,
            ReducerEvent::ModelAttemptTerminalRecorded {
                attempt_id: ModelAttemptId::new("unknown-final").unwrap(),
                outcome: ModelAttemptOutcome::OutcomeUnknown,
            },
        ));
        index += 1;
        let settled = snapshot(&session, Some(&turn), &[transaction(events.clone())]).sections();
        for title in ["Current Turn model usage", "Session main-model usage"] {
            assert_eq!(row(&settled, title, "Unsettled attempts"), "0");
            assert_eq!(row(&settled, title, "No-usage attempts"), "0");
            assert_eq!(
                row(&settled, title, "Provider-final usage"),
                "1/1 recorded attempts"
            );
            assert_eq!(row(&settled, title, "Total"), "18 tokens (1/1 attempts)");
        }

        events.push(event(
            index,
            &session,
            &turn,
            ReducerEvent::TurnFailed { reason: None },
        ));
        index += 1;
        let next_turn = TurnId::new("usage-unknown-no-usage-turn").unwrap();
        start(
            &mut events,
            &mut index,
            &session,
            &next_turn,
            "unknown-empty",
        );
        events.push(event(
            index,
            &session,
            &next_turn,
            ReducerEvent::ModelAttemptTerminalRecorded {
                attempt_id: ModelAttemptId::new("unknown-empty").unwrap(),
                outcome: ModelAttemptOutcome::OutcomeUnknown,
            },
        ));
        let sections = snapshot(&session, Some(&next_turn), &[transaction(events)]).sections();
        assert_eq!(
            row(&sections, "Session main-model usage", "Unsettled attempts"),
            "0"
        );
        assert_eq!(
            row(&sections, "Session main-model usage", "No-usage attempts"),
            "1"
        );
        assert_eq!(
            row(
                &sections,
                "Session main-model usage",
                "Provider-final usage"
            ),
            "1/2 recorded attempts"
        );
        assert_eq!(
            row(&sections, "Current Turn model usage", "No-usage attempts"),
            "1"
        );
    }

    #[test]
    fn provisional_and_local_usage_do_not_settle_open_attempts() {
        use codepursuit_core::ModelAttemptOutcome;

        for (source, label) in [
            (UsageSource::LocalEstimate, "Local-estimate-only attempts"),
            (
                UsageSource::ProviderReported,
                "Provider-provisional attempts (no final)",
            ),
        ] {
            let session = SessionId::new("usage-provisional-session").unwrap();
            let turn = TurnId::new("usage-provisional-turn").unwrap();
            let mut events = Vec::new();
            let mut index = 1;
            start(&mut events, &mut index, &session, &turn, "provisional");
            observe(
                &mut events,
                &mut index,
                &session,
                &turn,
                "provisional",
                usage(
                    source,
                    UsageFinality::Provisional,
                    Some(8),
                    None,
                    None,
                    None,
                    None,
                ),
            );
            let waiting =
                snapshot(&session, Some(&turn), &[transaction(events.clone())]).sections();
            assert_eq!(row(&waiting, "Session main-model usage", label), "1");
            assert_eq!(
                row(&waiting, "Session main-model usage", "Unsettled attempts"),
                "1"
            );
            assert_eq!(
                row(&waiting, "Session main-model usage", "No-usage attempts"),
                "0"
            );

            events.push(event(
                index,
                &session,
                &turn,
                ReducerEvent::ModelAttemptTerminalRecorded {
                    attempt_id: ModelAttemptId::new("provisional").unwrap(),
                    outcome: ModelAttemptOutcome::Failed,
                },
            ));
            let settled = snapshot(&session, Some(&turn), &[transaction(events)]).sections();
            assert_eq!(row(&settled, "Session main-model usage", label), "1");
            assert_eq!(
                row(&settled, "Session main-model usage", "Unsettled attempts"),
                "0"
            );
            assert_eq!(
                row(&settled, "Session main-model usage", "No-usage attempts"),
                "0"
            );
        }
    }

    #[test]
    fn rewind_attempt_is_excluded_but_a_real_no_usage_attempt_stays_unknown() {
        let session = SessionId::new("usage-rewind-child-session").unwrap();
        let rewind_turn = TurnId::new("usage-rewind-turn").unwrap();
        let provider_turn = TurnId::new("usage-provider-turn").unwrap();
        let rewind_attempt = crate::rewind::rewind_attempt_id(&session);
        let provider_attempt = ModelAttemptId::new("actual-provider-attempt").unwrap();
        let records = [
            transaction_at(
                0,
                event(
                    1,
                    &session,
                    &rewind_turn,
                    ReducerEvent::ModelAttemptStarted {
                        attempt_id: rewind_attempt.clone(),
                    },
                ),
            ),
            transaction_at(
                1,
                event(
                    2,
                    &session,
                    &rewind_turn,
                    ReducerEvent::ModelAttemptTerminalRecorded {
                        attempt_id: rewind_attempt,
                        outcome: codepursuit_core::ModelAttemptOutcome::Completed,
                    },
                ),
            ),
            transaction_at(
                2,
                event(
                    3,
                    &session,
                    &provider_turn,
                    ReducerEvent::ModelAttemptStarted {
                        attempt_id: provider_attempt.clone(),
                    },
                ),
            ),
            transaction_at(
                3,
                event(
                    4,
                    &session,
                    &provider_turn,
                    ReducerEvent::ModelAttemptTerminalRecorded {
                        attempt_id: provider_attempt,
                        outcome: codepursuit_core::ModelAttemptOutcome::Completed,
                    },
                ),
            ),
        ];

        let summary = snapshot(&session, Some(&provider_turn), &records);
        assert_eq!(summary.requests().len(), 1);
        assert_eq!(
            summary.requests()[0].attempt_id.as_ref().unwrap().as_str(),
            "actual-provider-attempt"
        );
        let sections = summary.sections();
        assert_eq!(
            row(
                &sections,
                "Session main-model usage",
                "Provider-final usage"
            ),
            "0/1 recorded attempts"
        );
        assert_eq!(
            row(&sections, "Session main-model usage", "No-usage attempts"),
            "1"
        );
        assert_eq!(
            row(
                &sections,
                "Session main-model usage",
                "Input (sum across requests; not current context)"
            ),
            "unknown (0/1 attempts)"
        );
    }

    #[test]
    fn positive_not_sent_facts_are_separate_from_failed_unknown_and_legacy_attempts() {
        use codepursuit_core::{
            ProviderDispatchNotStarted, ProviderFailureClass, ProviderTerminal, SafeProviderError,
        };

        let session = SessionId::new("usage-not-sent-session").unwrap();
        let turn = TurnId::new("usage-not-sent-turn").unwrap();
        let mut events = Vec::new();
        let mut index = 1;
        for attempt in [
            "local-gate",
            "cancelled",
            "remote-failed",
            "unknown",
            "legacy",
        ] {
            start(&mut events, &mut index, &session, &turn, attempt);
        }
        for reducer_event in [
            ReducerEvent::ProviderDispatchNotStartedRecorded {
                attempt_id: ModelAttemptId::new("local-gate").unwrap(),
                dispatch_not_started: ProviderDispatchNotStarted::new("budget exhausted", false)
                    .unwrap(),
            },
            ReducerEvent::ProviderTerminalDetailRecorded {
                attempt_id: ModelAttemptId::new("cancelled").unwrap(),
                terminal: ProviderTerminal::not_dispatched(),
            },
            ReducerEvent::ProviderTerminalDetailRecorded {
                attempt_id: ModelAttemptId::new("remote-failed").unwrap(),
                terminal: ProviderTerminal::failed(
                    SafeProviderError::new(
                        ProviderFailureClass::ProviderError,
                        "error",
                        "provider failed",
                    )
                    .unwrap(),
                ),
            },
            ReducerEvent::ProviderTerminalDetailRecorded {
                attempt_id: ModelAttemptId::new("unknown").unwrap(),
                terminal: ProviderTerminal::unknown_lifecycle("response lost").unwrap(),
            },
        ] {
            events.push(event(index, &session, &turn, reducer_event));
            index += 1;
        }

        let waiting = snapshot(&session, Some(&turn), &[transaction(events.clone())]);
        let rows = waiting.request_rows();
        assert!(rows[0].value.ends_with("not sent"));
        assert!(rows[1].value.ends_with("not sent"));
        assert!(rows[2].value.ends_with("usage unknown"));
        let before_terminal = waiting.sections();
        for title in ["Current Turn model usage", "Session main-model usage"] {
            assert_eq!(row(&before_terminal, title, "Not sent attempts"), "2");
            assert_eq!(row(&before_terminal, title, "Unsettled attempts"), "3");
            assert_eq!(row(&before_terminal, title, "No-usage attempts"), "0");
        }
        for terminal in [
            ReducerEvent::TurnCommitted,
            ReducerEvent::TurnInterrupted,
            ReducerEvent::TurnFailed { reason: None },
            ReducerEvent::RecoveryRequired,
        ] {
            let mut terminal_events = events.clone();
            terminal_events.push(event(index, &session, &turn, terminal));
            let sections =
                snapshot(&session, Some(&turn), &[transaction(terminal_events)]).sections();
            for title in ["Current Turn model usage", "Session main-model usage"] {
                assert_eq!(row(&sections, title, "Not sent attempts"), "2");
                assert_eq!(row(&sections, title, "No-usage attempts"), "3");
                assert_eq!(row(&sections, title, "Unsettled attempts"), "0");
                assert_eq!(
                    row(&sections, title, "Provider-final usage"),
                    "0/5 recorded attempts"
                );
                assert_eq!(row(&sections, title, "Total"), "unknown (0/5 attempts)");
            }
        }
    }
}
