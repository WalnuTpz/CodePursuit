use super::{SessionExport, SessionExportContent, SessionExportItem};
use crate::{ToolEffectView, terminal_text::terminal_text};
use codepursuit_protocol::{
    CanonicalToolOutcome, EffectDisposition, EffectToolOutcome, ToolResult, ToolResultContent,
};
use std::io::{self, Write};

/// Writes a readable Markdown projection of an already-redacted Session export.
///
/// This function only reads `SessionExport`; it does not access the journal or
/// resolve paths, output references, or CAS image references.
pub fn write_session_markdown(output: &mut impl Write, exported: &SessionExport) -> io::Result<()> {
    writeln!(output, "# Session export")?;
    writeln!(
        output,
        "\nPrivate reading copy. Answers may quote files or attachments. Use `export --diagnostic` to prepare a report for someone else.\n"
    )?;
    writeln!(
        output,
        "**Session:** {} · **Cursor:** {} · **Ledger entries:** {} · **Schema:** {}",
        terminal_text(exported.session_id.as_str()),
        exported.cursor.0,
        exported.ledger_entries,
        exported.schema_version
    )?;
    writeln!(output)?;
    write_runtime_summary(output, exported)?;
    write_plan(output, exported)?;
    write_disclosure(output, exported)?;

    writeln!(output, "## History")?;
    if exported.items.is_empty() {
        writeln!(output, "No conversation entries are included.")?;
    }
    for item in &exported.items {
        write_item(output, item)?;
        writeln!(output)?;
        writeln!(output, "---")?;
        writeln!(output)?;
    }
    Ok(())
}

fn write_runtime_summary(output: &mut impl Write, exported: &SessionExport) -> io::Result<()> {
    match &exported.runtime.turn {
        Some(turn) => writeln!(
            output,
            "**Current turn:** {:?} · {} pending approval(s)",
            turn.state,
            turn.pending_approvals.len()
        )?,
        None => writeln!(output, "**Current turn:** idle")?,
    }
    writeln!(output)?;
    if let Some(reason) = &exported.runtime.current_turn_failure_reason {
        let formatted_reason = format!("{reason:?}");
        let reason = terminal_text(&formatted_reason);
        writeln!(output, "**Current turn failure:** {reason}")?;
        writeln!(output)?;
    }
    if let Some(turn) = &exported.runtime.turn
        && let Some(interaction) = &turn.pending_interaction
    {
        writeln!(output, "**Pending user input:**")?;
        writeln!(output)?;
        write_blockquote(output, &interaction.question)?;
        if let Some(choices) = &interaction.choices {
            if !choices.is_empty() {
                writeln!(output)?;
            }
            for choice in choices {
                writeln!(output, "- {}", terminal_text(choice))?;
            }
        }
        writeln!(output)?;
    }

    if let Some(attempt) = &exported.current_attempt {
        let rejection = attempt.response_rejection_details();
        let not_sent = attempt.dispatch_not_started_details();
        write!(output, "**Current model attempt:**")?;
        if rejection.is_some() || not_sent.is_some() {
            write!(output, " {}", terminal_text(attempt.attempt_id.as_str()))?;
        }
        if let Some(outcome) = &attempt.outcome {
            if rejection.is_some() {
                write!(output, " · provider request outcome {outcome:?}")?;
            } else {
                write!(output, " · outcome {outcome:?}")?;
            }
        }
        if let Some(cause) = &attempt.terminal_cause {
            write!(output, " · terminal cause {cause:?}")?;
        }
        writeln!(output)?;
        if let Some(speed) = &attempt.actual_speed {
            writeln!(output, "- Actual speed: {speed}")?;
        }
        if let Some(tier) = &attempt.actual_service_tier {
            writeln!(output, "- Actual service tier: {tier}")?;
        }
        if let Some(summary) = attempt.retry_plan_summary() {
            writeln!(output, "- {summary}")?;
        } else if let Some(not_before) = attempt.retry_not_before_unix_ms {
            writeln!(
                output,
                "- Provider recommends no earlier than {}",
                crate::view::retry_time_utc(not_before)
            )?;
        }
        if rejection.is_some()
            || not_sent.is_some()
            || !attempt.usage.is_empty()
            || !attempt.diagnostics.is_empty()
        {
            writeln!(output)?;
        }
        if let Some((summary, guidance)) = &rejection {
            writeln!(output, "- {}", terminal_text(summary))?;
            writeln!(output, "- Next: {guidance}")?;
        }
        if let Some((summary, guidance)) = &not_sent {
            writeln!(output, "- {}", terminal_text(summary))?;
            writeln!(output, "- Next: {guidance}")?;
        }
        for usage in &attempt.usage {
            writeln!(
                output,
                "- Usage ({:?}, {:?}): input {}, output {}, cache creation input {}, cache read input {}, reasoning {}, total {} tokens",
                usage.source,
                usage.finality,
                token_count(usage.input_tokens),
                token_count(usage.output_tokens),
                token_count(usage.cache_creation_input_tokens),
                token_count(usage.cached_input_tokens),
                token_count(usage.reasoning_tokens),
                token_count(usage.total_tokens)
            )?;
        }
        for diagnostic in &attempt.diagnostics {
            writeln!(
                output,
                "- Diagnostic: {}",
                terminal_text(&diagnostic.human_summary())
            )?;
        }
        if rejection.is_some() || !attempt.usage.is_empty() || !attempt.diagnostics.is_empty() {
            writeln!(output)?;
        }
    }

    for attempt in &exported.previous_provider_retries {
        writeln!(
            output,
            "**Previous Provider attempt:** {} · outcome {:?}",
            terminal_text(attempt.attempt_id.as_str()),
            attempt.outcome
        )?;
        if let Some(cause) = &attempt.terminal_cause {
            writeln!(output, "- Cause: {}", terminal_text(&cause.summary()))?;
        }
        if let Some(summary) = attempt.retry_plan_summary() {
            writeln!(output, "- {summary}")?;
        }
        if attempt.usage.is_empty() {
            writeln!(output, "- Usage was not reported.")?;
        }
        for usage in &attempt.usage {
            writeln!(
                output,
                "- Usage ({:?}, {:?}): input {}, output {}, cache creation input {}, cache read input {}, reasoning {}, total {} tokens",
                usage.source,
                usage.finality,
                token_count(usage.input_tokens),
                token_count(usage.output_tokens),
                token_count(usage.cache_creation_input_tokens),
                token_count(usage.cached_input_tokens),
                token_count(usage.reasoning_tokens),
                token_count(usage.total_tokens)
            )?;
        }
        writeln!(output)?;
    }

    if !exported.background_tasks.is_empty() {
        writeln!(output, "**Background work:**")?;
        writeln!(output)?;
        for task in &exported.background_tasks {
            writeln!(
                output,
                "- {} · {} · {}",
                terminal_text(&task.state),
                terminal_text(&task.kind),
                terminal_text(&task.program)
            )?;
            if let Some(cwd) = &task.cwd {
                writeln!(output, "  - Working directory: {}", terminal_text(cwd))?;
            }
            if let Some(objective) = &task.objective {
                writeln!(output, "  - Objective: {}", terminal_text(objective))?;
            }
            if let Some(terminal_json) = &task.terminal_json {
                write_text_block(output, "Terminal result", "json", terminal_json)?;
            }
        }
    }
    writeln!(output)?;
    Ok(())
}

fn write_plan(output: &mut impl Write, exported: &SessionExport) -> io::Result<()> {
    let Some(plan) = &exported.plan else {
        return Ok(());
    };
    writeln!(output, "## Current plan")?;
    if let Some(explanation) = &plan.explanation {
        write_blockquote(output, explanation)?;
        writeln!(output)?;
    }
    for step in &plan.steps {
        let marker = match step.status {
            crate::TaskPlanStepStatusView::Pending => "[ ]",
            crate::TaskPlanStepStatusView::InProgress => "[~]",
            crate::TaskPlanStepStatusView::Completed => "[x]",
        };
        write_plan_step(output, marker, &step.description)?;
    }
    writeln!(output)?;
    Ok(())
}

fn write_plan_step(output: &mut impl Write, marker: &str, description: &str) -> io::Result<()> {
    let description = terminal_text(description);
    if description.is_empty() {
        return writeln!(output, "- {marker}");
    }
    let mut lines = description.split_inclusive('\n');
    let first = lines
        .next()
        .expect("non-empty descriptions have a first line");
    write!(output, "- {marker} ")?;
    output.write_all(first.as_bytes())?;
    if !first.ends_with('\n') {
        output.write_all(b"\n")?;
    }
    for line in lines {
        output.write_all(b"  ")?;
        output.write_all(line.as_bytes())?;
        if !line.ends_with('\n') {
            output.write_all(b"\n")?;
        }
    }
    Ok(())
}

fn write_disclosure(output: &mut impl Write, exported: &SessionExport) -> io::Result<()> {
    writeln!(output, "## Export scope")?;
    writeln!(output)?;
    writeln!(
        output,
        "Redacted: {}. Paths and attachment references retain their recorded text; this export does not reproduce historical file contents or open files.",
        yes_no(exported.disclosure.redacted)
    )?;
    writeln!(output)?;
    writeln!(
        output,
        "Conversation text and ordinary tool results may contain Workspace data. Review the full record before sharing it."
    )?;
    if !exported.disclosure.included.is_empty() {
        writeln!(output)?;
        writeln!(
            output,
            "**Included:** {}.",
            exported
                .disclosure
                .included
                .iter()
                .map(|label| disclosure_label(label))
                .collect::<Vec<_>>()
                .join(", ")
        )?;
    }
    if !exported.disclosure.omitted.is_empty() {
        writeln!(output)?;
        writeln!(
            output,
            "**Omitted:** {}.",
            exported
                .disclosure
                .omitted
                .iter()
                .map(|label| disclosure_label(label))
                .collect::<Vec<_>>()
                .join(", ")
        )?;
    }
    writeln!(output)?;
    Ok(())
}

fn write_item(output: &mut impl Write, item: &SessionExportItem) -> io::Result<()> {
    match &item.content {
        SessionExportContent::User {
            text, attachments, ..
        } => {
            writeln!(output, "### User · ledger {}", item.ledger_index)?;
            if !attachments.is_empty() {
                writeln!(output, "**Attachments:**")?;
                writeln!(output)?;
                for attachment in attachments {
                    writeln!(
                        output,
                        "- {} · {} · {} bytes · {}",
                        terminal_text(&attachment.path),
                        terminal_text(&attachment.media_type),
                        attachment.size_bytes,
                        terminal_text(&attachment.digest_sha256)
                    )?;
                    if let (Some(start), Some(end)) = (attachment.line_start, attachment.line_end) {
                        writeln!(output, "  - Lines {start}–{end}")?;
                    }
                    if let Some(origin) = &attachment.image_origin {
                        writeln!(
                            output,
                            "  - Original: {} · {}×{} · {} bytes · SHA-256 {}",
                            terminal_text(&origin.original_media_type),
                            origin.original_width,
                            origin.original_height,
                            origin.original_size_bytes,
                            terminal_text(&origin.original_digest_sha256)
                        )?;
                        writeln!(
                            output,
                            "  - Result dimensions: {}×{}",
                            origin.result_width, origin.result_height
                        )?;
                        match origin.transform {
                            Some(crate::InputImageTransformView::V1 { crop, fit }) => {
                                write!(output, "  - Transform v1:")?;
                                if let Some(crop) = crop {
                                    write!(
                                        output,
                                        " crop x={} y={} width={} height={}",
                                        crop.x, crop.y, crop.width, crop.height
                                    )?;
                                }
                                if let Some(fit) = fit {
                                    write!(
                                        output,
                                        " fit within {}×{}",
                                        fit.max_width, fit.max_height
                                    )?;
                                }
                                writeln!(output)?;
                            }
                            None => writeln!(output, "  - Transform: reset to original")?,
                        }
                    }
                }
                writeln!(output)?;
            }
            write_blockquote(output, text)?;
        }
        SessionExportContent::Assistant { text, .. } => {
            writeln!(output, "### Assistant · ledger {}", item.ledger_index)?;
            write_blockquote(output, text)?;
        }
        SessionExportContent::ProviderObservation {
            turn_id,
            attempt_id,
            items,
            omitted_items,
            omitted_bytes,
        } => {
            writeln!(
                output,
                "### Unfinished provider output · ledger {}",
                item.ledger_index
            )?;
            writeln!(
                output,
                "Turn {} · attempt {}",
                terminal_text(turn_id.as_str()),
                terminal_text(attempt_id.as_str())
            )?;
            for item in items {
                writeln!(
                    output,
                    "- Item {} · {} of {} bytes retained{}",
                    terminal_text(item.assistant_item_id.as_str()),
                    item.retained_bytes,
                    item.observed_bytes,
                    if item.truncated { " (truncated)" } else { "" }
                )?;
            }
            if *omitted_items > 0 {
                writeln!(
                    output,
                    "- {omitted_items} items omitted ({omitted_bytes} bytes)"
                )?;
            }
            writeln!(output, "Observed text is available through /partial show.")?;
        }
        SessionExportContent::Tool(tool) => {
            writeln!(output, "### Tool · {}", terminal_text(&tool.operation))?;
            writeln!(
                output,
                "Ledger {} · source {:?}: {} · state {:?}",
                item.ledger_index,
                tool.principal_kind,
                terminal_text(&tool.principal_id),
                tool.state
            )?;
            write_string_list(output, "Resources", &tool.resources)?;
            write_string_list(output, "Egress destinations", &tool.egress_destinations)?;
            if !tool.effects.is_empty() {
                writeln!(output)?;
                writeln!(output, "**Effects:**")?;
                writeln!(output)?;
                for (index, effect) in tool.effects.iter().enumerate() {
                    writeln!(
                        output,
                        "- Effect {} · recovery {:?}",
                        index + 1,
                        effect.recovery
                    )?;
                }
            }
            if let Some(approval) = &tool.approval {
                writeln!(output)?;
                match approval.decision {
                    Some(decision) => writeln!(output, "Approval decision: {decision:?}")?,
                    None => writeln!(output, "Approval decision: pending")?,
                }
                if let Some(note) = &approval.rejection_note {
                    writeln!(output)?;
                    write_blockquote(output, note)?;
                }
            }
            match &tool.outcome {
                Some(outcome) => write_tool_outcome(output, outcome, &tool.effects)?,
                None => {
                    writeln!(output)?;
                    writeln!(output, "No tool outcome is included.")?;
                }
            }
            if !tool.redacted_results.is_empty() {
                writeln!(output)?;
                writeln!(output, "**Sensitive results omitted:**")?;
                writeln!(output)?;
                for result in &tool.redacted_results {
                    let effect_number = tool
                        .effects
                        .iter()
                        .position(|effect| effect.effect_id.as_str() == result.effect_id.as_str())
                        .map_or_else(|| "unknown".to_owned(), |index| (index + 1).to_string());
                    writeln!(
                        output,
                        "- effect {effect_number} · {:?} · {:?} · {:?} · {} bytes",
                        result.sensitivity,
                        result.injection_boundary,
                        result.content_kind,
                        result.byte_length
                    )?;
                }
            }
            write_text_block(output, "Arguments", "text", &tool.arguments)?;
        }
        SessionExportContent::ToolRejected {
            operation,
            arguments,
            message,
            ..
        } => {
            writeln!(output, "### Rejected tool · {}", terminal_text(operation))?;
            writeln!(output, "Ledger {}", item.ledger_index)?;
            write_text_block(output, "Arguments", "text", arguments)?;
            writeln!(output, "**Rejection:**")?;
            writeln!(output)?;
            write_blockquote(output, message)?;
        }
        SessionExportContent::ContextSummary {
            context_epoch,
            covered_ledger_entries,
            text,
        } => {
            writeln!(output, "### Context summary · ledger {}", item.ledger_index)?;
            writeln!(
                output,
                "Context epoch {} · covers {} ledger entries",
                context_epoch.0, covered_ledger_entries
            )?;
            writeln!(output)?;
            write_blockquote(output, text)?;
        }
        SessionExportContent::Review(review) => {
            writeln!(output, "### Review · {}", terminal_text(&review.target))?;
            writeln!(
                output,
                "Workspace: {}",
                terminal_text(review.workspace_id.as_str())
            )?;
            writeln!(
                output,
                "Ledger {} · state {:?} · {}/{}",
                item.ledger_index,
                review.state,
                terminal_text(&review.provider),
                terminal_text(&review.model)
            )?;
            writeln!(
                output,
                "Turn {} · child {}",
                terminal_text(review.turn_id.as_str()),
                terminal_text(review.child_session_id.as_str())
            )?;
            writeln!(output)?;
            writeln!(output, "**Review task:**")?;
            writeln!(output)?;
            write_blockquote(output, &review.task)?;
            writeln!(output)?;
            if let (Some(base), None) = (&review.resolved_base, &review.resolved_head) {
                writeln!(
                    output,
                    "Scope: {} · Resolved base: {}",
                    terminal_text(&review.scope),
                    terminal_text(base)
                )?;
            } else {
                writeln!(output, "Scope: {}", terminal_text(&review.scope))?;
            }
            write_string_list(output, "Selected paths", &review.selected_paths)?;
            match &review.result {
                Some(result) => {
                    if let Some(note) = crate::review::finding_recheck_note(result) {
                        writeln!(output)?;
                        writeln!(output, "{note}")?;
                    }
                    write_tool_result(output, "Review result", result)?;
                }
                None => writeln!(output, "No review result is included.")?,
            }
        }
        SessionExportContent::LocalShell {
            turn_id,
            command,
            scope,
            outcome,
            result,
            result_omitted,
        } => {
            writeln!(output, "### Local shell · ledger {}", item.ledger_index)?;
            writeln!(
                output,
                "Turn {} · scope {:?} · outcome {:?}",
                terminal_text(turn_id.as_str()),
                scope,
                outcome
            )?;
            write_text_block(output, "Command", "shell", command)?;
            match result {
                Some(result) => write_tool_result(output, "Command result", result)?,
                None if *result_omitted => {
                    writeln!(output, "Sensitive command result content was omitted.")?
                }
                None => writeln!(output, "No command result is included.")?,
            }
        }
    }
    Ok(())
}

fn write_tool_outcome(
    output: &mut impl Write,
    outcome: &CanonicalToolOutcome,
    effects: &[ToolEffectView],
) -> io::Result<()> {
    match outcome {
        CanonicalToolOutcome::Effect(effect) => {
            writeln!(output)?;
            let index = effect_number(effects, effect.effect_id.as_str()).unwrap_or(1);
            write_effect_outcome(output, index, effect)?;
        }
        CanonicalToolOutcome::Effects(effects) => {
            for (index, disposition) in effects.effects().iter().enumerate() {
                writeln!(output)?;
                match disposition {
                    EffectDisposition::Observed(effect) => {
                        write_effect_outcome(output, index + 1, effect)?
                    }
                    EffectDisposition::NotExecuted(effect) => writeln!(
                        output,
                        "Effect {} was not executed · {:?}",
                        index + 1,
                        effect.reason
                    )?,
                }
            }
        }
        CanonicalToolOutcome::NotExecuted(outcome) => match &outcome.reason {
            codepursuit_protocol::ToolNotExecutedReason::ProposalRejected { message } => {
                writeln!(output)?;
                writeln!(output, "Tool was not executed · proposal rejected")?;
                writeln!(output)?;
                write_blockquote(output, message)?;
            }
            reason => {
                writeln!(output)?;
                writeln!(output, "Tool was not executed · {reason:?}")?;
            }
        },
    }
    Ok(())
}

fn effect_number(effects: &[ToolEffectView], effect_id: &str) -> Option<usize> {
    effects
        .iter()
        .position(|effect| effect.effect_id.as_str() == effect_id)
        .map(|index| index + 1)
}

fn write_effect_outcome(
    output: &mut impl Write,
    index: usize,
    effect: &EffectToolOutcome,
) -> io::Result<()> {
    writeln!(output, "**Effect {index}:** {:?}", effect.outcome)?;
    match &effect.result {
        Some(result) => write_tool_result(output, "Result", result),
        None => {
            writeln!(output)?;
            writeln!(output, "No result is included for this effect.")
        }
    }
}

fn write_tool_result(output: &mut impl Write, label: &str, result: &ToolResult) -> io::Result<()> {
    writeln!(output)?;
    writeln!(
        output,
        "**{label}:** {:?} result · {:?} boundary",
        result.sensitivity(),
        result.injection_boundary()
    )?;
    let has_references =
        !result.output_references().is_empty() || !result.image_references().is_empty();
    if has_references {
        writeln!(output)?;
    }
    for reference in result.output_references() {
        writeln!(
            output,
            "- {} reference · {} stored bytes · {} head bytes · {} unavailable bytes · digest {}",
            reference.stream.as_str(),
            reference.stored_bytes,
            reference.head_bytes,
            reference.unavailable_bytes,
            terminal_text(&reference.digest)
        )?;
    }
    for reference in result.image_references() {
        writeln!(
            output,
            "- Image reference · {} · {} bytes · digest {}",
            terminal_text(&reference.media_type),
            reference.size_bytes,
            terminal_text(&reference.digest)
        )?;
    }
    let feedback = result.approval_rejection_feedback();
    if !feedback.is_empty() {
        writeln!(output)?;
    }
    for (index, feedback) in feedback.iter().enumerate() {
        if index > 0 {
            writeln!(output)?;
        }
        writeln!(
            output,
            "Approval feedback from Session {} · turn {} · tool call {}",
            terminal_text(feedback.source_session_id.as_str()),
            terminal_text(feedback.source_turn_id.as_str()),
            terminal_text(feedback.source_tool_call_id.as_str())
        )?;
        writeln!(output)?;
        write_blockquote(output, &feedback.note)?;
    }
    match result.content() {
        ToolResultContent::Text(text) => write_text_block(output, "Result content", "text", text),
        ToolResultContent::Json(value) => {
            write_text_block(output, "Structured JSON result", "json", value)
        }
    }
}

fn write_string_list(output: &mut impl Write, label: &str, values: &[String]) -> io::Result<()> {
    if values.is_empty() {
        return Ok(());
    }
    writeln!(output)?;
    writeln!(output, "**{label}:**")?;
    writeln!(output)?;
    for value in values {
        writeln!(output, "- {}", terminal_text(value))?;
    }
    Ok(())
}

fn write_blockquote(output: &mut impl Write, value: &str) -> io::Result<()> {
    let value = terminal_text(value);
    if value.is_empty() {
        return writeln!(output, "> ");
    }
    for line in value.split_inclusive('\n') {
        output.write_all(b"> ")?;
        output.write_all(line.as_bytes())?;
        if !line.ends_with('\n') {
            output.write_all(b"\n")?;
        }
    }
    Ok(())
}

fn write_text_block(
    output: &mut impl Write,
    label: &str,
    language: &str,
    value: &str,
) -> io::Result<()> {
    writeln!(output)?;
    writeln!(output, "**{label}:**")?;
    writeln!(output)?;
    write_fenced(output, language, terminal_text(value).as_bytes())
}

fn write_fenced(output: &mut impl Write, language: &str, value: &[u8]) -> io::Result<()> {
    let mut longest_run = 0usize;
    let mut current_run = 0usize;
    for byte in value {
        if *byte == b'`' {
            current_run += 1;
            longest_run = longest_run.max(current_run);
        } else {
            current_run = 0;
        }
    }
    let fence = "`".repeat(longest_run.max(2) + 1);
    writeln!(output, "{fence} {language}")?;
    output.write_all(value)?;
    if !value.ends_with(b"\n") {
        output.write_all(b"\n")?;
    }
    writeln!(output, "{fence}")?;
    writeln!(output)
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

fn token_count(value: Option<u64>) -> String {
    value.map_or_else(|| "unknown".to_owned(), |count| count.to_string())
}

fn disclosure_label(value: &str) -> &str {
    match value {
        "runtime_snapshot" => "runtime state",
        "semantic_conversation" => "conversation and tool history",
        "input_attachment_metadata" => "attachment metadata",
        "tool_intent_metadata" => "tool identity, intent, and effects",
        "redacted_tool_outcomes" => "redacted tool outcomes",
        "provider_usage_and_safe_diagnostics" => "provider usage and safe diagnostics",
        "task_plan" => "the current task plan",
        "direct_read_only_review" => "read-only review records",
        "local_shell_turns" => "local shell turns",
        "credentials" => "credentials",
        "session_descriptor" => "session descriptors",
        "provider_account_profile" => "provider account profiles",
        "raw_execution_and_recovery_records" => "raw execution and recovery records",
        "cas_blob_bytes" => "CAS blob bytes",
        "provider_native_state" => "provider-native state",
        "sensitive_tool_result_payloads" => "sensitive tool result bodies",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ReviewStateView;
    use crate::export::SessionExportReview;
    use codepursuit_protocol::{
        ContextEpoch, EffectOutcome, LocalShellScope, ModelAttemptId, SessionId, ToolCallId, TurnId,
    };

    #[test]
    fn attempt_usage_renders_cache_creation_and_read_and_keeps_missing_unknown() {
        let directory = tempfile::tempdir().unwrap();
        let journal = codepursuit_storage::SqliteRuntimeJournal::create(
            directory.path().join("session.db"),
            SessionId::new("cache-export-session").unwrap(),
        )
        .unwrap();
        let mut exported = crate::export::export_session(&journal);
        let attempt = crate::AttemptView {
            actual_service_tier: None,
            actual_speed: None,
            attempt_id: ModelAttemptId::new("cache-export-attempt").unwrap(),
            outcome: None,
            terminal_cause: None,
            retry_at_unix_ms: None,
            retry_not_before_unix_ms: None,
            dispatch_not_started: None,
            response_rejection: None,
            usage: vec![crate::ProviderUsageView {
                source: crate::UsageSourceView::ProviderReported,
                finality: crate::UsageFinalityView::Final,
                input_tokens: Some(23),
                output_tokens: Some(8),
                cache_creation_input_tokens: Some(2),
                cached_input_tokens: Some(4),
                reasoning_tokens: None,
                total_tokens: Some(31),
            }],
            diagnostics: Vec::new(),
        };
        let mut retry = attempt.clone();
        retry.usage[0].cache_creation_input_tokens = None;
        retry.usage[0].cached_input_tokens = None;
        exported.current_attempt = Some(attempt);
        exported.previous_provider_retries.push(retry);

        let mut output = Vec::new();
        write_runtime_summary(&mut output, &exported).unwrap();
        let markdown = String::from_utf8(output).unwrap();
        assert!(
            markdown.contains("cache creation input 2, cache read input 4"),
            "{markdown}"
        );
        assert!(
            markdown.contains("cache creation input unknown, cache read input unknown"),
            "{markdown}"
        );
        assert!(markdown.contains("total 31 tokens"), "{markdown}");
    }

    #[test]
    fn renders_rejected_context_review_and_local_shell_entries() {
        let entries = [
            SessionExportContent::ToolRejected {
                turn_id: TurnId::new("turn-rejected").unwrap(),
                attempt_id: ModelAttemptId::new("attempt-rejected").unwrap(),
                tool_call_id: ToolCallId::new("call-rejected").unwrap(),
                operation: "workspace.write".to_owned(),
                arguments: r#"{"path":"src/lib.rs"}"#.to_owned(),
                message: "permission denied".to_owned(),
            },
            SessionExportContent::ContextSummary {
                context_epoch: ContextEpoch(4),
                covered_ledger_entries: 12,
                text: "Earlier conversation summary".to_owned(),
            },
            SessionExportContent::Review(Box::new(SessionExportReview {
                turn_id: TurnId::new("turn-review").unwrap(),
                workspace_id: codepursuit_protocol::WorkspaceId::new("review-test-root").unwrap(),
                target: "working tree".to_owned(),
                task: "Review the changes".to_owned(),
                scope: "selected paths".to_owned(),
                resolved_base: Some("main".to_owned()),
                resolved_head: None,
                branch: None,
                selected_paths: vec!["src/lib.rs".to_owned()],
                child_session_id: SessionId::new("child-session").unwrap(),
                provider: "fixture".to_owned(),
                model: "fixture-model".to_owned(),
                state: ReviewStateView::Completed,
                result: None,
            })),
            SessionExportContent::LocalShell {
                turn_id: TurnId::new("turn-shell").unwrap(),
                command: "cargo test -p codepursuit".to_owned(),
                scope: LocalShellScope::Workspace,
                outcome: Some(EffectOutcome::Applied),
                result: None,
                result_omitted: true,
            },
        ];

        let mut markdown = Vec::new();
        for (index, content) in entries.iter().enumerate() {
            write_item(
                &mut markdown,
                &SessionExportItem {
                    ledger_index: index as u64 + 1,
                    updated_at: index as u64 + 1,
                    content: content.clone(),
                },
            )
            .unwrap();
        }
        let markdown = String::from_utf8(markdown).unwrap();
        for expected in [
            "### Rejected tool · workspace.write",
            "permission denied",
            "### Context summary · ledger 2",
            "Earlier conversation summary",
            "### Review · working tree",
            "Workspace: review-test-root",
            "src/lib.rs",
            "### Local shell · ledger 4",
            "cargo test -p codepursuit",
            "Sensitive command result content was omitted.",
        ] {
            assert!(markdown.contains(expected), "missing {expected:?}");
        }
    }

    #[test]
    fn plan_step_description_stays_with_its_checkbox() {
        let mut markdown = Vec::new();
        write_plan_step(&mut markdown, "[ ]", "First line\nSecond line").unwrap();
        assert_eq!(
            String::from_utf8(markdown).unwrap(),
            "- [ ] First line\n  Second line\n"
        );
    }
}
