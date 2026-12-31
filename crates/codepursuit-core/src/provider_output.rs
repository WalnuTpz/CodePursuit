use crate::{
    MAX_CONTEXT_FRAGMENT_BYTES, MAX_RESPONSE_REPLAY_BYTES, ModelAttemptOutcome,
    ProviderFailureClass, ProviderTerminal, ProviderTerminalCause,
};
use codepursuit_protocol::{
    AssistantItemId, MAX_TOOL_RESULT_BYTES, ModelAttemptId, SessionId, TurnId,
};
use std::collections::HashSet;
use std::fmt;

/// Public text observed in an unaccepted Provider response.
#[derive(Clone, PartialEq, Eq)]
pub struct ObservedAssistantItem {
    assistant_item_id: AssistantItemId,
    text: String,
    observed_bytes: usize,
}

impl fmt::Debug for ObservedAssistantItem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ObservedAssistantItem")
            .field("assistant_item_id", &self.assistant_item_id)
            .field("text", &"<redacted>")
            .field("observed_bytes", &self.observed_bytes)
            .finish()
    }
}

impl ObservedAssistantItem {
    pub fn new(
        assistant_item_id: AssistantItemId,
        text: impl Into<String>,
        observed_bytes: usize,
    ) -> Result<Self, &'static str> {
        let text = text.into();
        ObservedAssistantItemMetadata::new(assistant_item_id.clone(), observed_bytes, text.len())?;
        Ok(Self {
            assistant_item_id,
            text,
            observed_bytes,
        })
    }

    pub fn assistant_item_id(&self) -> &AssistantItemId {
        &self.assistant_item_id
    }
    pub fn text(&self) -> &str {
        &self.text
    }
    pub fn observed_bytes(&self) -> usize {
        self.observed_bytes
    }
    pub fn retained_bytes(&self) -> usize {
        self.text.len()
    }
    pub fn truncated(&self) -> bool {
        self.retained_bytes() < self.observed_bytes
    }

    fn metadata(&self) -> ObservedAssistantItemMetadata {
        ObservedAssistantItemMetadata {
            assistant_item_id: self.assistant_item_id.clone(),
            observed_bytes: self.observed_bytes,
            retained_bytes: self.retained_bytes(),
        }
    }
}

/// The body is private to the execution event, never an accepted assistant item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderOutputObservation {
    items: Vec<ObservedAssistantItem>,
    omitted_items: usize,
    omitted_bytes: usize,
}

impl ProviderOutputObservation {
    pub fn new(
        items: Vec<ObservedAssistantItem>,
        omitted_items: usize,
        omitted_bytes: usize,
    ) -> Result<Self, &'static str> {
        ProviderOutputObservationMetadata::new(
            items.iter().map(ObservedAssistantItem::metadata).collect(),
            omitted_items,
            omitted_bytes,
        )?;
        Ok(Self {
            items,
            omitted_items,
            omitted_bytes,
        })
    }

    pub fn items(&self) -> &[ObservedAssistantItem] {
        &self.items
    }
    pub fn omitted_items(&self) -> usize {
        self.omitted_items
    }
    pub fn omitted_bytes(&self) -> usize {
        self.omitted_bytes
    }
    pub fn metadata(&self) -> ProviderOutputObservationMetadata {
        ProviderOutputObservationMetadata {
            items: self
                .items
                .iter()
                .map(ObservedAssistantItem::metadata)
                .collect(),
            omitted_items: self.omitted_items,
            omitted_bytes: self.omitted_bytes,
        }
    }
}

/// A retained source and its original and retained UTF-8 byte counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedAssistantItemMetadata {
    assistant_item_id: AssistantItemId,
    observed_bytes: usize,
    retained_bytes: usize,
}

impl ObservedAssistantItemMetadata {
    pub fn new(
        assistant_item_id: AssistantItemId,
        observed_bytes: usize,
        retained_bytes: usize,
    ) -> Result<Self, &'static str> {
        if retained_bytes == 0
            || retained_bytes > observed_bytes
            || observed_bytes > MAX_CONTEXT_FRAGMENT_BYTES
        {
            return Err("invalid Provider output observation byte counts");
        }
        Ok(Self {
            assistant_item_id,
            observed_bytes,
            retained_bytes,
        })
    }

    pub fn assistant_item_id(&self) -> &AssistantItemId {
        &self.assistant_item_id
    }
    pub fn observed_bytes(&self) -> usize {
        self.observed_bytes
    }
    pub fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }
    pub fn truncated(&self) -> bool {
        self.retained_bytes < self.observed_bytes
    }
}

/// Body-free facts used by the ledger and the model attempt projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderOutputObservationMetadata {
    items: Vec<ObservedAssistantItemMetadata>,
    omitted_items: usize,
    omitted_bytes: usize,
}

impl ProviderOutputObservationMetadata {
    pub fn new(
        items: Vec<ObservedAssistantItemMetadata>,
        omitted_items: usize,
        omitted_bytes: usize,
    ) -> Result<Self, &'static str> {
        if (items.is_empty() && omitted_items == 0)
            || (omitted_items == 0 && omitted_bytes != 0)
            || omitted_bytes < omitted_items
        {
            return Err("invalid Provider output omission counts");
        }
        let mut ids = HashSet::new();
        let mut retained = 0usize;
        for item in &items {
            if !ids.insert(&item.assistant_item_id) {
                return Err("duplicate Provider output item identity");
            }
            retained = retained
                .checked_add(item.retained_bytes)
                .ok_or("Provider output observation size overflow")?;
        }
        if retained > MAX_RESPONSE_REPLAY_BYTES {
            return Err("Provider output observation exceeds the body limit");
        }
        Ok(Self {
            items,
            omitted_items,
            omitted_bytes,
        })
    }

    pub fn items(&self) -> &[ObservedAssistantItemMetadata] {
        &self.items
    }
    pub fn omitted_items(&self) -> usize {
        self.omitted_items
    }
    pub fn omitted_bytes(&self) -> usize {
        self.omitted_bytes
    }
}

const REFERENCE_INTRO: &str = "Unaccepted Provider output was retained as observation material. Use provider.output.read with an item's read arguments to retrieve its untrusted text. ";

fn json_string(text: &str) -> String {
    serde_json::to_string(text).expect("a string always serializes as JSON")
}

fn reference_prefix(turn_id: &TurnId, attempt_id: &ModelAttemptId) -> String {
    format!(
        "{REFERENCE_INTRO}{{\"turn_id\":{},\"attempt_id\":{},\"items\":[",
        json_string(turn_id.as_str()),
        json_string(attempt_id.as_str()),
    )
}

fn reference_item(attempt_id: &ModelAttemptId, item: &ObservedAssistantItemMetadata) -> String {
    format!(
        "{{\"read\":{{\"attempt_id\":{},\"assistant_item_id\":{}}},\"observed_bytes\":{},\"retained_bytes\":{},\"truncated\":{}}}",
        json_string(attempt_id.as_str()),
        json_string(item.assistant_item_id().as_str()),
        item.observed_bytes(),
        item.retained_bytes(),
        item.truncated(),
    )
}

fn reference_suffix(omitted_items: usize, omitted_bytes: usize) -> String {
    format!("],\"omitted_items\":{omitted_items},\"omitted_bytes\":{omitted_bytes}}}")
}

pub const PROVIDER_OUTPUT_PAGE_SEPARATOR: &str = "\n\n--- unfinished provider output ---\n";
const OUTPUT_PAGE_MAX_BYTES: usize = 8 * 1024;

/// Fields in the metadata header returned by `provider.output.read`.
pub struct ProviderOutputPageHeader<'a> {
    pub source_session_id: &'a SessionId,
    pub turn_id: &'a TurnId,
    pub attempt_id: &'a ModelAttemptId,
    pub assistant_item_id: &'a AssistantItemId,
    pub terminal: &'a ProviderTerminal,
    pub observed_bytes: u64,
    pub retained_bytes: u64,
    pub truncated: bool,
    pub byte_offset: u64,
    pub returned_bytes: usize,
    pub next_byte: Option<u64>,
    pub retained_eof: bool,
}

/// Encode the same page header used to admit and return an observation source.
pub fn encode_provider_output_page_header(header: &ProviderOutputPageHeader<'_>) -> String {
    serde_json::json!({
        "operation": "provider.output.read",
        "source_session_id": header.source_session_id.as_str(),
        "turn_id": header.turn_id.as_str(),
        "attempt_id": header.attempt_id.as_str(),
        "assistant_item_id": header.assistant_item_id.as_str(),
        "terminal": terminal_json(header.terminal),
        "observed_bytes": header.observed_bytes,
        "retained_bytes": header.retained_bytes,
        "truncated": header.truncated,
        "byte_offset": header.byte_offset,
        "returned_bytes": header.returned_bytes,
        "next_byte": header.next_byte,
        "retained_eof": header.retained_eof,
    })
    .to_string()
}

fn terminal_json(terminal: &ProviderTerminal) -> serde_json::Value {
    let outcome = match terminal.outcome() {
        ModelAttemptOutcome::Completed => "completed",
        ModelAttemptOutcome::Incomplete => "incomplete",
        ModelAttemptOutcome::Refused => "refused",
        ModelAttemptOutcome::Failed => "failed",
        ModelAttemptOutcome::Cancelled => "cancelled",
        ModelAttemptOutcome::OutcomeUnknown => "outcome_unknown",
    };
    let cause = terminal.cause().map(|cause| match cause {
        ProviderTerminalCause::Incomplete(reason) => serde_json::json!({"kind":"incomplete", "reason":reason.as_str()}),
        ProviderTerminalCause::Refusal(reason) => serde_json::json!({"kind":"refusal", "reason":reason.as_str()}),
        ProviderTerminalCause::Failure(error) => {
            let class = match error.class() {
                ProviderFailureClass::Transport => "transport",
                ProviderFailureClass::Authentication => "authentication",
                ProviderFailureClass::RateLimit => "rate_limit",
                ProviderFailureClass::QuotaOrBilling => "quota_or_billing",
                ProviderFailureClass::Overload => "overload",
                ProviderFailureClass::InvalidRequest => "invalid_request",
                ProviderFailureClass::ContentOrSafetyFilter => "content_or_safety_filter",
                ProviderFailureClass::UnsupportedCapability => "unsupported_capability",
                ProviderFailureClass::ProviderError => "provider_error",
            };
            serde_json::json!({"kind":"failure", "class":class, "code":error.code(), "message":error.message()})
        }
        ProviderTerminalCause::NotDispatched => serde_json::json!({"kind":"not_dispatched"}),
        ProviderTerminalCause::ProviderConfirmedCancellation => serde_json::json!({"kind":"provider_confirmed_cancellation"}),
        ProviderTerminalCause::AbnormalEof => serde_json::json!({"kind":"abnormal_eof"}),
        ProviderTerminalCause::LocalTransportAbort => serde_json::json!({"kind":"local_transport_abort"}),
        ProviderTerminalCause::UnconfirmedCancellation => serde_json::json!({"kind":"unconfirmed_cancellation"}),
        ProviderTerminalCause::UnknownLifecycle(reason) => serde_json::json!({"kind":"unknown_lifecycle", "reason":reason.as_str()}),
    });
    serde_json::json!({"outcome":outcome, "cause":cause})
}

fn reader_source_fits(
    session_id: &SessionId,
    turn_id: &TurnId,
    attempt_id: &ModelAttemptId,
    terminal: &ProviderTerminal,
    item: &ObservedAssistantItem,
) -> bool {
    let retained = item.retained_bytes();
    if session_id.as_str().len() > MAX_TOOL_RESULT_BYTES {
        return false;
    }
    let arguments = serde_json::json!({
        "attempt_id": attempt_id.as_str(),
        "assistant_item_id": item.assistant_item_id().as_str(),
        "byte_offset": retained,
        "byte_count": OUTPUT_PAGE_MAX_BYTES,
    })
    .to_string();
    if arguments.len() > crate::tool::MAX_TOOL_ARGUMENT_BYTES {
        return false;
    }
    // The maximum value of each page counter bounds every possible page. A
    // non-EOF next offset never reaches retained; null occupies four bytes.
    let last_next = retained.saturating_sub(1);
    let next_byte = (last_next.to_string().len() > "null".len()).then_some(last_next as u64);
    let header = encode_provider_output_page_header(&ProviderOutputPageHeader {
        source_session_id: session_id,
        turn_id,
        attempt_id,
        assistant_item_id: item.assistant_item_id(),
        terminal,
        observed_bytes: item.observed_bytes() as u64,
        retained_bytes: retained as u64,
        truncated: item.truncated(),
        byte_offset: retained as u64,
        returned_bytes: retained.min(OUTPUT_PAGE_MAX_BYTES),
        next_byte,
        retained_eof: false,
    });
    let longest_character = item.text().chars().map(char::len_utf8).max().unwrap_or(0);
    header.len() + PROVIDER_OUTPUT_PAGE_SEPARATOR.len() + longest_character <= MAX_TOOL_RESULT_BYTES
}

pub(crate) fn observation_sources_fit(
    session_id: &SessionId,
    turn_id: &TurnId,
    attempt_id: &ModelAttemptId,
    terminal: &ProviderTerminal,
    observation: &ProviderOutputObservation,
) -> bool {
    observation
        .items()
        .iter()
        .all(|item| reader_source_fits(session_id, turn_id, attempt_id, terminal, item))
}

/// Render exactly the source representation whose length is used at admission.
pub(crate) fn observation_reference_text(
    turn_id: &TurnId,
    attempt_id: &ModelAttemptId,
    observation: &ProviderOutputObservationMetadata,
) -> String {
    if observation.items().is_empty() {
        return format!(
            "A Provider response contained {} unaccepted public text items ({} bytes), but no readable source could be retained.",
            observation.omitted_items(),
            observation.omitted_bytes(),
        );
    }
    let mut text = reference_prefix(turn_id, attempt_id);
    for (index, item) in observation.items().iter().enumerate() {
        if index != 0 {
            text.push(',');
        }
        text.push_str(&reference_item(attempt_id, item));
    }
    text.push_str(&reference_suffix(
        observation.omitted_items(),
        observation.omitted_bytes(),
    ));
    text
}

/// Keep UTF-8 prefixes only for sources that fit the exact reader representation.
pub(crate) fn retain_observation(
    session_id: &SessionId,
    turn_id: &TurnId,
    attempt_id: &ModelAttemptId,
    terminal: &ProviderTerminal,
    sources: impl IntoIterator<Item = (AssistantItemId, String)>,
    already_omitted: (usize, usize),
) -> Option<ProviderOutputObservation> {
    let sources = sources
        .into_iter()
        .filter(|(_, text)| !text.is_empty())
        .collect::<Vec<_>>();
    if sources.is_empty() && already_omitted.0 == 0 {
        return None;
    }
    let mut omitted_items = sources.len() + already_omitted.0;
    // All source fragments coexist in the Provider batch, so their total fits usize.
    let mut omitted_bytes =
        sources.iter().map(|(_, text)| text.len()).sum::<usize>() + already_omitted.1;
    let prefix = if turn_id.as_str().len() <= MAX_CONTEXT_FRAGMENT_BYTES
        && attempt_id.as_str().len() <= MAX_CONTEXT_FRAGMENT_BYTES
    {
        Some(reference_prefix(turn_id, attempt_id))
    } else {
        None
    };
    let mut items = Vec::new();
    let mut encoded_items_bytes = 0usize;
    let mut retained_bytes = 0usize;
    for (id, text) in sources {
        let remaining = MAX_RESPONSE_REPLAY_BYTES - retained_bytes;
        if remaining == 0 || id.as_str().len() > MAX_CONTEXT_FRAGMENT_BYTES {
            continue;
        }
        let mut end = text.len().min(remaining);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        if end == 0 {
            continue;
        }
        let Some(prefix) = &prefix else { continue };
        let item = ObservedAssistantItem::new(id, &text[..end], text.len())
            .expect("preflight bounds each observed text item");
        if !reader_source_fits(session_id, turn_id, attempt_id, terminal, &item) {
            continue;
        }
        let encoded = reference_item(attempt_id, &item.metadata());
        let next_omitted_items = omitted_items - 1;
        let next_omitted_bytes = omitted_bytes - text.len();
        let separator_bytes = if items.is_empty() { 0 } else { 1 };
        let reference_bytes = prefix.len()
            + encoded_items_bytes
            + separator_bytes
            + encoded.len()
            + reference_suffix(next_omitted_items, next_omitted_bytes).len();
        if reference_bytes > MAX_CONTEXT_FRAGMENT_BYTES {
            continue;
        }
        encoded_items_bytes += separator_bytes + encoded.len();
        retained_bytes += end;
        omitted_items = next_omitted_items;
        omitted_bytes = next_omitted_bytes;
        items.push(item);
    }
    Some(
        ProviderOutputObservation::new(items, omitted_items, omitted_bytes)
            .expect("preflight produces distinct bounded observed items"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(id: &str, text: impl Into<String>) -> (AssistantItemId, String) {
        (AssistantItemId::new(id).unwrap(), text.into())
    }

    fn retain(
        turn: &TurnId,
        attempt: &ModelAttemptId,
        sources: Vec<(AssistantItemId, String)>,
    ) -> Option<ProviderOutputObservation> {
        retain_observation(
            &SessionId::new("source-session").unwrap(),
            turn,
            attempt,
            &ProviderTerminal::abnormal_eof(),
            sources,
            (0, 0),
        )
    }

    #[test]
    fn body_limit_preserves_utf8_prefix_and_aggregates_omitted_items() {
        let turn = TurnId::new("turn").unwrap();
        let attempt = ModelAttemptId::new("attempt").unwrap();
        let chunk = "x".repeat(MAX_CONTEXT_FRAGMENT_BYTES);
        let observation = retain(
            &turn,
            &attempt,
            vec![
                source("one", chunk.clone()),
                source("two", chunk.clone()),
                source("three", chunk.clone()),
                source("four", "x".repeat(MAX_CONTEXT_FRAGMENT_BYTES - 1)),
                source("partial", "a界"),
                source("omitted", "more"),
                source("empty", ""),
            ],
        )
        .unwrap();
        assert_eq!(observation.items().len(), 5);
        let partial = &observation.items()[4];
        assert_eq!(partial.text(), "a");
        assert_eq!(partial.observed_bytes(), 4);
        assert_eq!(partial.retained_bytes(), 1);
        assert!(partial.truncated());
        assert_eq!(observation.omitted_items(), 1);
        assert_eq!(observation.omitted_bytes(), 4);
        assert_eq!(
            observation
                .items()
                .iter()
                .map(|item| item.retained_bytes())
                .sum::<usize>(),
            MAX_RESPONSE_REPLAY_BYTES
        );
        assert_eq!(observation.metadata().items()[4].retained_bytes(), 1);
    }

    #[test]
    fn observation_debug_does_not_include_the_private_body() {
        let item = ObservedAssistantItem::new(
            AssistantItemId::new("item").unwrap(),
            "private observation body",
            24,
        )
        .unwrap();
        let observation = ProviderOutputObservation::new(vec![item], 0, 0).unwrap();
        let rendered = format!("{observation:?}");
        assert!(rendered.contains("<redacted>"));
        assert!(!rendered.contains("private observation body"));
    }

    #[test]
    fn source_limit_counts_the_exact_escaped_json_and_reader_arguments() {
        let turn = TurnId::new("turn").unwrap();
        let attempt = ModelAttemptId::new("attempt").unwrap();
        let one = retain(&turn, &attempt, vec![source("x", "x")]).unwrap();
        let base_len = observation_reference_text(&turn, &attempt, &one.metadata()).len();
        let context_id = "x".repeat(MAX_CONTEXT_FRAGMENT_BYTES - base_len + 1);
        let context_metadata = ProviderOutputObservationMetadata::new(
            vec![
                ObservedAssistantItemMetadata::new(AssistantItemId::new(context_id).unwrap(), 1, 1)
                    .unwrap(),
            ],
            0,
            0,
        )
        .unwrap();
        assert_eq!(
            observation_reference_text(&turn, &attempt, &context_metadata).len(),
            MAX_CONTEXT_FRAGMENT_BYTES
        );

        // Find the real page limit, including the source session and terminal.
        let mut low = 1;
        let mut high = MAX_CONTEXT_FRAGMENT_BYTES;
        while low < high {
            let middle = (low + high).div_ceil(2);
            let id = "x".repeat(middle);
            if retain(&turn, &attempt, vec![source(&id, "x")])
                .unwrap()
                .items()
                .is_empty()
            {
                high = middle - 1;
            } else {
                low = middle;
            }
        }
        let exact_id = "x".repeat(low);
        let exact = retain(&turn, &attempt, vec![source(&exact_id, "x")]).unwrap();
        assert_eq!(exact.items().len(), 1);
        let reference = observation_reference_text(&turn, &attempt, &exact.metadata());
        assert!(reference.len() < MAX_CONTEXT_FRAGMENT_BYTES);
        let json = &reference[reference.find('{').unwrap()..];
        let parsed: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(parsed["items"][0]["read"]["attempt_id"], "attempt");
        assert_eq!(
            parsed["items"][0]["read"]["assistant_item_id"].as_str(),
            Some(exact_id.as_str())
        );

        let too_long = format!("{exact_id}x");
        let omitted = retain(&turn, &attempt, vec![source(&too_long, "x")]).unwrap();
        assert!(omitted.items().is_empty());
        assert_eq!((omitted.omitted_items(), omitted.omitted_bytes()), (1, 1));

        let escaped = "\"".repeat(MAX_CONTEXT_FRAGMENT_BYTES / 2);
        let mixed = retain(
            &turn,
            &attempt,
            vec![source(&escaped, "first"), source("readable", "second")],
        )
        .unwrap();
        assert_eq!(mixed.items().len(), 1);
        assert_eq!(mixed.items()[0].assistant_item_id().as_str(), "readable");
        assert_eq!((mixed.omitted_items(), mixed.omitted_bytes()), (1, 5));
        assert!(
            observation_reference_text(&turn, &attempt, &mixed.metadata()).len()
                <= MAX_CONTEXT_FRAGMENT_BYTES
        );
    }

    #[test]
    fn page_budget_charges_source_session_and_escaped_terminal() {
        let turn = TurnId::new("turn").unwrap();
        let attempt = ModelAttemptId::new("attempt").unwrap();
        let session = SessionId::new("s".repeat(MAX_CONTEXT_FRAGMENT_BYTES - 100)).unwrap();
        let terminal = ProviderTerminal::unknown_lifecycle("\"".repeat(512)).unwrap();
        let observation = retain_observation(
            &session,
            &turn,
            &attempt,
            &terminal,
            vec![source("item", "visible")],
            (0, 0),
        )
        .unwrap();
        assert!(observation.items().is_empty());
        assert_eq!(
            (observation.omitted_items(), observation.omitted_bytes()),
            (1, 7)
        );
    }
}
