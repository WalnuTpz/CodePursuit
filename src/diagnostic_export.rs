use super::ExportOutputFormat;
use codepursuit::rewind_attempt_id;
use codepursuit_core::{
    AuthorizationDecision, ProviderFailureClass, ProviderTerminalCause, ReducerEvent,
    TurnLifecycle, TurnTerminalState,
};
use codepursuit_protocol::{ApprovalDecision, EffectOutcome};
use codepursuit_storage::SqliteRuntimeJournal;
use serde::Serialize;
use std::collections::BTreeSet;
use std::io::{self, BufRead, Read, Write};

// The report can contain only counters and labels from this binary. Even
// provider error codes, event names and Session IDs may contain private text.
#[derive(Serialize)]
struct Diagnostic {
    kind: &'static str,
    schema_version: u16,
    current_turn: &'static str,
    current_turn_attempt: Option<DiagnosticAttempt>,
    model_attempts: usize,
    tool_calls: usize,
    codes: BTreeSet<&'static str>,
}

#[derive(Serialize)]
struct DiagnosticAttempt {
    number: usize,
    terminal_code: Option<&'static str>,
}

fn provider_code(cause: &ProviderTerminalCause) -> &'static str {
    use ProviderFailureClass as Class;
    use ProviderTerminalCause as Cause;
    match cause {
        Cause::Failure(error) => match error.class() {
            Class::Transport => "provider.transport",
            Class::Authentication => "provider.authentication",
            Class::RateLimit => "provider.rate_limit",
            Class::QuotaOrBilling => "provider.quota_or_billing",
            Class::Overload => "provider.overload",
            Class::InvalidRequest => "provider.invalid_request",
            Class::ContentOrSafetyFilter => "provider.content_or_safety_filter",
            Class::UnsupportedCapability => "provider.unsupported_capability",
            Class::ProviderError => "provider.error",
        },
        Cause::Incomplete(_) => "provider.incomplete",
        Cause::Refusal(_) => "provider.refused",
        Cause::NotDispatched => "provider.not_dispatched",
        Cause::ProviderConfirmedCancellation => "provider.cancelled",
        Cause::AbnormalEof => "provider.abnormal_eof",
        Cause::LocalTransportAbort => "provider.transport_abort",
        Cause::UnconfirmedCancellation => "provider.cancellation_unknown",
        Cause::UnknownLifecycle(_) => "provider.outcome_unknown",
    }
}

impl Diagnostic {
    fn from_journal(journal: &SqliteRuntimeJournal) -> Self {
        let rewind = rewind_attempt_id(journal.projection().session_id());
        let turn = journal.projection().current_turn();
        let current_turn = match turn.map(|t| t.lifecycle()) {
            None => "idle",
            Some(TurnLifecycle::Active) => "active",
            Some(TurnLifecycle::Interrupting) => "interrupting",
            Some(TurnLifecycle::Committing) => "committing",
            Some(TurnLifecycle::Terminal(state)) => match state {
                TurnTerminalState::Committed => "committed",
                TurnTerminalState::Failed => "failed",
                TurnTerminalState::Interrupted => "interrupted",
                TurnTerminalState::RecoveryRequired => "recovery_required",
            },
        };
        let mut report = Self {
            kind: "session_diagnostic",
            schema_version: 2,
            current_turn,
            current_turn_attempt: turn.and_then(|turn| {
                let attempts = turn.attempts();
                let last = attempts.last().filter(|attempt| attempt.id() != &rewind)?;
                let terminal_code = if last.dispatch_not_started().is_some() {
                    Some("provider.not_dispatched")
                } else if last.response_rejection().is_some() {
                    Some("provider.response_rejected")
                } else {
                    last.terminal_detail()
                        .and_then(|terminal| terminal.cause())
                        .map(provider_code)
                };
                Some(DiagnosticAttempt {
                    number: attempts.len(),
                    terminal_code,
                })
            }),
            model_attempts: 0,
            tool_calls: 0,
            codes: BTreeSet::new(),
        };
        for record in journal.records().iter().flat_map(|tx| tx.events()) {
            use ReducerEvent as Event;
            let code = match record.event() {
                Event::ModelAttemptStarted { attempt_id } => {
                    report.model_attempts += usize::from(attempt_id != &rewind);
                    continue;
                }
                Event::ToolProposalRecorded { .. } => {
                    report.tool_calls += 1;
                    continue;
                }
                Event::ProviderTerminalDetailRecorded { terminal, .. } => {
                    let Some(cause) = terminal.cause() else {
                        continue;
                    };
                    provider_code(cause)
                }
                Event::ProviderDispatchNotStartedRecorded { .. } => "provider.not_dispatched",
                Event::ProviderResponseRejectionRecorded { .. } => "provider.response_rejected",
                Event::ToolProposalRejected { .. } => "tool.rejected",
                Event::ToolAuthorizationResolved {
                    decision: AuthorizationDecision::Denied,
                    ..
                } => "tool.authorization_denied",
                Event::ToolApprovalResolved {
                    decision: ApprovalDecision::Deny,
                    ..
                } => "tool.approval_denied",
                Event::ToolEffectOutcomeRecorded { outcome, .. } => match outcome {
                    EffectOutcome::Applied => continue,
                    EffectOutcome::Cancelled => "tool.cancelled",
                    EffectOutcome::Failed => "tool.failed",
                    EffectOutcome::TimedOut => "tool.timed_out",
                    EffectOutcome::OutcomeUnknown => "tool.outcome_unknown",
                },
                Event::LocalShellOutcomeCommitted { shell } => match shell.outcome {
                    EffectOutcome::Applied => continue,
                    EffectOutcome::Cancelled => "shell.cancelled",
                    EffectOutcome::Failed => "shell.failed",
                    EffectOutcome::TimedOut => "shell.timed_out",
                    EffectOutcome::OutcomeUnknown => "shell.outcome_unknown",
                },
                Event::ReviewOutcomeCommitted { review } => match review.outcome {
                    EffectOutcome::Applied => continue,
                    EffectOutcome::Cancelled => "review.cancelled",
                    EffectOutcome::Failed => "review.failed",
                    EffectOutcome::TimedOut => "review.timed_out",
                    EffectOutcome::OutcomeUnknown => "review.outcome_unknown",
                },
                Event::WorkspaceMutationConflictRecorded { .. } => "workspace.conflict",
                Event::WorkspaceMutationRecoveryRequired { .. } => "workspace.recovery_required",
                Event::FailedContextCompactionRecorded { .. } => "context.compaction_failed",
                Event::TurnFailed { .. } => "turn.failed",
                Event::RecoveryRequired => "turn.recovery_required",
                _ => continue,
            };
            report.codes.insert(code);
        }
        report
    }

    fn render(&self, format: ExportOutputFormat) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        match format {
            ExportOutputFormat::PrettyJson => serde_json::to_writer_pretty(&mut bytes, self)?,
            ExportOutputFormat::CompactJson => serde_json::to_writer(&mut bytes, self)?,
            ExportOutputFormat::Markdown => {
                writeln!(bytes, "# Session diagnostic · v{}\n", self.schema_version)?;
                writeln!(bytes, "- Current turn · `{}`", self.current_turn)?;
                if let Some(attempt) = &self.current_turn_attempt {
                    write!(bytes, "- Current turn attempt · {}", attempt.number)?;
                    if let Some(code) = attempt.terminal_code {
                        write!(bytes, " · `{code}`")?;
                    }
                    writeln!(bytes)?;
                }
                writeln!(bytes, "- Model attempts · {}", self.model_attempts)?;
                writeln!(bytes, "- Tool proposals · {}", self.tool_calls)?;
                writeln!(bytes, "\n## Recorded codes\n")?;
                if self.codes.is_empty() {
                    write!(bytes, "No matching diagnostic codes were recorded.")?;
                } else {
                    write!(
                        bytes,
                        "`{}`",
                        self.codes.iter().copied().collect::<Vec<_>>().join("` · `")
                    )?;
                }
            }
        }
        bytes.push(b'\n');
        Ok(bytes)
    }
}

pub(super) fn write_report(
    journal: &SqliteRuntimeJournal,
    format: ExportOutputFormat,
    preview: bool,
) -> io::Result<()> {
    let bytes = Diagnostic::from_journal(journal).render(format)?;
    if preview {
        let mut screen = io::stderr().lock();
        screen.write_all(&bytes)?;
        write!(
            screen,
            "Write this diagnostic to stdout? Type yes to confirm [no] "
        )?;
        screen.flush()?;
        let mut answer = Vec::new();
        io::stdin().lock().take(6).read_until(b'\n', &mut answer)?;
        if !matches!(&answer[..], b"yes\n" | b"yes\r\n") {
            writeln!(screen, "Cancelled. Nothing was written to stdout.")?;
            return Ok(());
        }
    }
    io::stdout().lock().write_all(&bytes)
}
