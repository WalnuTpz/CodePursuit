mod prices;

use self::prices::Prices;
use crate::usage::{self, RequestStatus, RequestUsage, UsageSnapshot, display_identity};
use crate::view::{model_attempt_outcome_view, provider_usage_views};
use codepursuit_core::ProviderUsage;
use codepursuit_storage::SqliteRuntimeJournal;
use serde_json::{Value, json};
use std::fmt;
use std::path::Path;

/// A read-only account of the requests recorded in one Session journal.
pub struct UsageReport {
    session_id: String,
    snapshot: UsageSnapshot,
    prices: Option<Prices>,
}

impl UsageReport {
    pub fn read(journal: &SqliteRuntimeJournal, prices: Option<&Path>) -> Result<Self, String> {
        let prices = prices.map(Prices::read).transpose()?;
        Ok(Self {
            session_id: journal.projection().session_id().as_str().to_owned(),
            snapshot: usage::snapshot(journal.projection().session_id(), None, journal.records()),
            prices,
        })
    }

    fn estimate(&self, request: &RequestUsage) -> Option<f64> {
        let model = request.models.as_ref()?.reported()?.as_str();
        self.prices
            .as_ref()?
            .estimate_usd(Some(model), request.usage.provider_final.as_ref()?)
    }

    pub fn to_json(&self) -> Value {
        let requests: Vec<_> = self
            .snapshot
            .requests()
            .iter()
            .map(|request| {
                let (kind, status) = match request.status {
                    RequestStatus::Compacted => ("compaction", json!("committed")),
                    RequestStatus::CompactionRejected => ("compaction", json!("rejected")),
                    _ if request.usage.not_sent => ("main", json!("not_sent")),
                    RequestStatus::Main(outcome) => {
                        ("main", json!(model_attempt_outcome_view(outcome)))
                    }
                    RequestStatus::Unsettled => ("main", json!("unsettled")),
                    RequestStatus::Unknown => ("main", json!("unknown")),
                };
                let models = request.models.as_ref();
                let sample =
                    |usage: &Option<ProviderUsage>| provider_usage_views(usage.as_slice()).pop();
                json!({
                    "turn_id": request.turn_id.as_str(),
                    "attempt_id": request.attempt_id.as_ref().map(|id| id.as_str()),
                    "kind": kind,
                    "status": status,
                    "retry_scheduled": request.retry_scheduled,
                    "response_rejected": request.response_rejected,
                    "requested_model": models.map(|m| m.requested().as_str()),
                    "reported_model": models.and_then(|m| m.reported()).map(|m| m.as_str()),
                    "provider_final": sample(&request.usage.provider_final),
                    "provider_provisional": sample(&request.usage.provisional),
                    "local_estimate": sample(&request.usage.local_estimate),
                    "estimated_usd": self.estimate(request),
                    "billed_usd": null
                })
            })
            .collect();
        json!({
            "schema_version": 1,
            "session_id": self.session_id,
            "prices_supplied": self.prices.is_some(),
            "requests": requests
        })
    }
}

impl fmt::Display for UsageReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let requests = self.snapshot.requests();
        let not_sent = requests.iter().filter(|r| r.usage.not_sent).count();
        writeln!(
            f,
            "Session {} · {} recorded attempts · {not_sent} not sent",
            display_identity(&self.session_id),
            requests.len()
        )?;
        if self.prices.is_some() {
            writeln!(
                f,
                "Estimates use your price table and final reported usage. Billed amounts are unavailable."
            )?;
        }
        for request in requests {
            let row = request.row();
            write!(f, "{} · {}", row.label, row.value)?;
            if self.prices.is_some() && !request.usage.not_sent {
                match self.estimate(request) {
                    Some(usd) => write!(f, " · estimated USD {usd:.9}")?,
                    None => write!(f, " · estimated USD unknown")?,
                }
            }
            writeln!(f)?;
        }
        Ok(())
    }
}
