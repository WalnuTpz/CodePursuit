use crate::terminal_text::terminal_text;
use crate::{ProductView, ProductViewContent, ProviderObservationItemView, SessionRuntime};
use codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES;
use codepursuit_protocol::{AssistantItemId, ModelAttemptId, SessionId, TurnId};

const USAGE: &str =
    "Usage: /partial [list | show ATTEMPT ITEM [OFFSET] | continue ATTEMPT [instruction]]";
const PAGE_BYTES: u32 = 4096;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PartialCommand {
    List,
    Show {
        attempt_id: ModelAttemptId,
        assistant_item_id: AssistantItemId,
        offset: u64,
    },
    Continue {
        attempt_id: ModelAttemptId,
        instruction: String,
    },
}

/// Parse JSON-quoted identifiers or shell words; continuation instructions are literal text.
pub(crate) fn command(input: &str) -> Option<Result<PartialCommand, &'static str>> {
    let input = input.trim_start();
    let rest = input.strip_prefix("/partial")?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    Some(parse(rest))
}

fn parse(input: &str) -> Result<PartialCommand, &'static str> {
    let input = input.trim_start();
    if input.is_empty() {
        return Ok(PartialCommand::List);
    }
    let (subcommand, rest) = word(input)?;
    match subcommand.as_str() {
        "list" if rest.trim().is_empty() => Ok(PartialCommand::List),
        "show" => {
            let (attempt, rest) = word(rest)?;
            let (item, rest) = word(rest)?;
            let offset = if rest.trim().is_empty() {
                0
            } else {
                let (offset, rest) = word(rest)?;
                if !rest.trim().is_empty() {
                    return Err(USAGE);
                }
                offset.parse().map_err(|_| USAGE)?
            };
            Ok(PartialCommand::Show {
                attempt_id: ModelAttemptId::new(attempt).map_err(|_| USAGE)?,
                assistant_item_id: AssistantItemId::new(item).map_err(|_| USAGE)?,
                offset,
            })
        }
        "continue" => {
            let (attempt, instruction) = word(rest)?;
            Ok(PartialCommand::Continue {
                attempt_id: ModelAttemptId::new(attempt).map_err(|_| USAGE)?,
                instruction: instruction.trim_start().to_owned(),
            })
        }
        _ => Err(USAGE),
    }
}

fn word(input: &str) -> Result<(String, &str), &'static str> {
    let input = input.trim_start();
    if input.is_empty() {
        return Err(USAGE);
    }
    if input.starts_with('"') {
        let mut json = serde_json::Deserializer::from_str(input).into_iter::<String>();
        let value = json.next().ok_or(USAGE)?.map_err(|_| USAGE)?;
        let rest = &input[json.byte_offset()..];
        if rest
            .chars()
            .next()
            .is_some_and(|character| !character.is_whitespace())
        {
            return Err(USAGE);
        }
        return Ok((value, rest));
    }
    let mut quote = None;
    let mut escaped = false;
    let mut end = input.len();
    for (index, ch) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, ch) {
            (Some('\''), '\'') | (Some('"'), '"') => quote = None,
            (Some('\''), _) => {}
            (_, '\\') => escaped = true,
            (None, '\'' | '"') => quote = Some(ch),
            (None, ch) if ch.is_whitespace() => {
                end = index;
                break;
            }
            _ => {}
        }
    }
    let mut words = shlex::split(&input[..end]).ok_or(USAGE)?;
    if words.len() != 1 {
        return Err(USAGE);
    }
    Ok((words.remove(0), &input[end..]))
}

fn json_identifier(id: &str) -> String {
    let encoded = serde_json::to_string(id).expect("a string always serializes as JSON");
    if !encoded.chars().any(char::is_control) {
        return encoded;
    }
    let mut visible = String::with_capacity(encoded.len());
    for character in encoded.chars() {
        if character.is_control() {
            use std::fmt::Write;
            write!(visible, "\\u{:04x}", character as u32)
                .expect("writing to a String cannot fail");
        } else {
            visible.push(character);
        }
    }
    visible
}

fn observation<'a>(
    view: &'a ProductView,
    attempt_id: &ModelAttemptId,
) -> Result<(&'a TurnId, &'a [ProviderObservationItemView]), String> {
    view.provider_observation(attempt_id)
        .and_then(|content| match content {
            ProductViewContent::ProviderObservation {
                turn_id,
                attempt_id: id,
                items,
                ..
            } if id == attempt_id => Some((turn_id, items.as_slice())),
            _ => None,
        })
        .ok_or_else(|| "No visible retained provider observation matches this attempt.".to_owned())
}

pub(crate) fn list(view: &ProductView) -> String {
    let mut lines = Vec::new();
    for item in &view.items {
        if let ProductViewContent::ProviderObservation {
            turn_id,
            attempt_id,
            items,
            omitted_items,
            omitted_bytes,
        } = &item.content
        {
            lines.push(format!(
                "Unfinished provider output · turn {} · attempt {}",
                terminal_text(turn_id.as_str()),
                json_identifier(attempt_id.as_str())
            ));
            for item in items {
                lines.push(format!(
                    "  item {} · {} of {} bytes retained{}",
                    json_identifier(item.assistant_item_id.as_str()),
                    item.retained_bytes,
                    item.observed_bytes,
                    if item.truncated { " (truncated)" } else { "" }
                ));
            }
            if *omitted_items > 0 {
                lines.push(format!(
                    "  {omitted_items} items omitted ({omitted_bytes} bytes)"
                ));
            }
        }
    }
    if lines.is_empty() {
        return "No retained unfinished provider output in this Session.".to_owned();
    }
    lines.push("Read: /partial show ATTEMPT ITEM [OFFSET] · continue: /partial continue ATTEMPT [instruction]".to_owned());
    lines.push(
        "Copy the JSON-quoted identifiers into /partial show or /partial continue.".to_owned(),
    );
    lines.join("\n")
}

pub(crate) fn show(
    runtime: &SessionRuntime,
    view: &ProductView,
    attempt_id: &ModelAttemptId,
    assistant_item_id: &AssistantItemId,
    offset: u64,
) -> Result<String, String> {
    let (turn_id, items) = observation(view, attempt_id)?;
    if !items
        .iter()
        .any(|item| &item.assistant_item_id == assistant_item_id)
    {
        return Err("No visible retained item matches this attempt and item.".to_owned());
    }
    let page = runtime
        .read_provider_output(attempt_id, assistant_item_id, offset, PAGE_BYTES)
        .map_err(|error| error.to_string())?;
    if &page.turn_id != turn_id {
        return Err("The retained item does not match its visible source Turn.".to_owned());
    }
    let cause = page
        .terminal
        .cause()
        .map(crate::view::terminal_cause_view)
        .map(|cause| cause.summary())
        .unwrap_or_else(|| "none".to_owned());
    let next = page
        .next_offset
        .map(|next| next.to_string())
        .unwrap_or_else(|| "end of retained text".to_owned());
    Ok(format!(
        "Unfinished provider output · session {} · turn {} · attempt {} · item {}\nOutcome {:?} · {} · {} of {} bytes retained{}\nOffset {} · next {}\n{}",
        terminal_text(page.source_session_id.as_str()),
        terminal_text(page.turn_id.as_str()),
        json_identifier(page.attempt_id.as_str()),
        json_identifier(page.assistant_item_id.as_str()),
        page.terminal.outcome(),
        terminal_text(&cause),
        page.retained_bytes,
        page.observed_bytes,
        if page.truncated { " (truncated)" } else { "" },
        page.offset,
        next,
        terminal_text(&page.text),
    ))
}

pub(crate) fn continuation(
    runtime: &SessionRuntime,
    view: &ProductView,
    attempt_id: &ModelAttemptId,
    instruction: &str,
) -> Result<String, String> {
    let (turn_id, items) = observation(view, attempt_id)?;
    if items.is_empty() {
        return Err("This attempt has no retained items to continue from.".to_owned());
    }
    let mut source_session_id: Option<SessionId> = None;
    for item in items {
        let record = runtime
            .provider_output_record(attempt_id, &item.assistant_item_id)
            .map_err(|error| error.to_string())?;
        if &record.turn_id != turn_id
            || source_session_id
                .as_ref()
                .is_some_and(|id| id != &record.source_session_id)
        {
            return Err("The retained item does not match its visible source.".to_owned());
        }
        source_session_id = Some(record.source_session_id);
    }
    let item_ids: Vec<_> = items
        .iter()
        .map(|item| item.assistant_item_id.as_str())
        .collect();
    let json = |text: &str| serde_json::to_string(text).expect("string serialization succeeds");
    let mut input = format!(
        "Continue the original task using the unfinished provider output observed below. First read every retained item with provider.output.read, using the exact attempt_id and assistant_item_id values, before continuing.\nsource_session_id: {}\nturn_id: {}\nattempt_id: {}\nassistant_item_ids: {}",
        json(
            source_session_id
                .as_ref()
                .expect("at least one item")
                .as_str()
        ),
        json(turn_id.as_str()),
        json(attempt_id.as_str()),
        serde_json::to_string(&item_ids).expect("string serialization succeeds"),
    );
    if !instruction.trim().is_empty() {
        input.push_str("\nAdditional instruction:\n");
        input.push_str(instruction);
    }
    if input.len() > MAX_CONTEXT_FRAGMENT_BYTES {
        return Err(
            "The source references and instruction exceed the input size limit.".to_owned(),
        );
    }
    Ok(input)
}

#[cfg(test)]
pub(crate) fn seed_test_observation(
    runtime: &mut SessionRuntime,
) -> (ModelAttemptId, AssistantItemId) {
    seed_test_observation_with_item(runtime, "partial-test-item")
}

#[cfg(test)]
pub(crate) fn seed_test_observation_with_item(
    runtime: &mut SessionRuntime,
    item_id: &str,
) -> (ModelAttemptId, AssistantItemId) {
    use codepursuit_core::{ProviderEvent, ProviderTerminal, RuntimeStep};
    use codepursuit_protocol::CommandId;

    let RuntimeStep::ProviderDispatch {
        attempt_id: complete,
        ..
    } = runtime
        .start_turn_step(
            CommandId::new("partial-test-complete-command").unwrap(),
            TurnId::new("partial-test-complete-turn").unwrap(),
            "first task".to_owned(),
            Vec::new(),
        )
        .unwrap()
    else {
        panic!("the first request must dispatch")
    };
    let complete_item = AssistantItemId::new("partial-test-complete-item").unwrap();
    runtime
        .complete_provider_step(
            complete.clone(),
            Ok(vec![
                ProviderEvent::AssistantItemStarted {
                    attempt_id: complete.clone(),
                    assistant_item_id: complete_item.clone(),
                },
                ProviderEvent::AssistantTextDelta {
                    attempt_id: complete.clone(),
                    assistant_item_id: complete_item.clone(),
                    fragment: "complete answer".to_owned(),
                },
                ProviderEvent::AssistantItemFinalized {
                    attempt_id: complete.clone(),
                    assistant_item_id: complete_item.clone(),
                },
                ProviderEvent::AssistantProposalAccepted {
                    attempt_id: complete.clone(),
                    assistant_item_ids: vec![complete_item],
                    tool_call_ids: Vec::new(),
                },
                ProviderEvent::TransportEnded {
                    attempt_id: complete.clone(),
                },
                ProviderEvent::Terminal {
                    attempt_id: complete,
                    terminal: ProviderTerminal::completed(),
                },
            ]),
        )
        .unwrap();
    let RuntimeStep::ProviderDispatch { attempt_id, .. } = runtime
        .start_turn_step(
            CommandId::new("partial-test-command").unwrap(),
            TurnId::new("partial-test-source-turn").unwrap(),
            "second task".to_owned(),
            Vec::new(),
        )
        .unwrap()
    else {
        panic!("the second request must dispatch")
    };
    let item = AssistantItemId::new(item_id).unwrap();
    runtime
        .complete_provider_step(
            attempt_id.clone(),
            Ok(vec![
                ProviderEvent::AssistantItemStarted {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: item.clone(),
                },
                ProviderEvent::AssistantTextDelta {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: item.clone(),
                    fragment: "retained text café ✓".to_owned(),
                },
                ProviderEvent::TransportEnded {
                    attempt_id: attempt_id.clone(),
                },
                ProviderEvent::Terminal {
                    attempt_id: attempt_id.clone(),
                    terminal: ProviderTerminal::abnormal_eof(),
                },
            ]),
        )
        .unwrap();
    (attempt_id, item)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_command_preserves_literal_instruction_and_quoted_item() {
        assert_eq!(command("/partial"), Some(Ok(PartialCommand::List)));
        assert_eq!(command("/partials"), None);
        assert_eq!(
            command("/partial show attempt 'item with space' 17"),
            Some(Ok(PartialCommand::Show {
                attempt_id: ModelAttemptId::new("attempt").unwrap(),
                assistant_item_id: AssistantItemId::new("item with space").unwrap(),
                offset: 17,
            }))
        );
        assert_eq!(
            command("/partial continue 'old attempt' preserve \"quotes\"  and spaces"),
            Some(Ok(PartialCommand::Continue {
                attempt_id: ModelAttemptId::new("old attempt").unwrap(),
                instruction: "preserve \"quotes\"  and spaces".to_owned(),
            }))
        );
        assert!(command("/partial show attempt item nope").unwrap().is_err());
        assert!(command("/partial show attempt 'broken").unwrap().is_err());
    }

    #[test]
    fn json_quoted_identifiers_roundtrip_without_changing_instructions() {
        for item in [
            "item\nid",
            "with space",
            "quote\"slash\\id",
            "control\u{0085}id",
            "雪",
        ] {
            let token = serde_json::to_string(item).unwrap();
            let input = format!("/partial show attempt {token}");
            assert_eq!(
                command(&input),
                Some(Ok(PartialCommand::Show {
                    attempt_id: ModelAttemptId::new("attempt").unwrap(),
                    assistant_item_id: AssistantItemId::new(item).unwrap(),
                    offset: 0,
                }))
            );
        }
        let input = format!(
            "/partial continue {} keep \"literal\"",
            serde_json::to_string("a\ntry").unwrap()
        );
        assert_eq!(
            command(&input),
            Some(Ok(PartialCommand::Continue {
                attempt_id: ModelAttemptId::new("a\ntry").unwrap(),
                instruction: "keep \"literal\"".to_owned(),
            }))
        );
        assert!(
            command("/partial show attempt \"item\"suffix")
                .unwrap()
                .is_err()
        );
    }
}
