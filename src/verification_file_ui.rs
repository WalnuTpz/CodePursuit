use crate::terminal_text::single_line_terminal_text;
use crate::{
    RecordedVerification, VerificationFileComparison, VerificationFileObservation,
    VerificationFileVersionRelation,
};
use codepursuit_protocol::{EffectId, ModelAttemptId};

impl RecordedVerification {
    pub(crate) fn check_heading(&self) -> String {
        let exit = self
            .exit_code
            .map_or_else(|| "unknown".to_owned(), |code| code.to_string());
        format!(
            "{} · exit {exit}{} · {}",
            single_line_terminal_text(&self.conclusion),
            self.elapsed_label(),
            single_line_terminal_text(&self.command)
        )
    }

    /// Select the latest check or a check with a specific file-baseline identity.
    pub fn select_file_check<'a>(
        checks: &'a [Self],
        identity: Option<(&ModelAttemptId, &EffectId)>,
    ) -> Result<&'a Self, String> {
        select(checks, identity)
    }

    /// Format the recorded checks and their selectable file-baseline identities.
    pub fn file_check_history(checks: &[Self], standalone: bool) -> Vec<String> {
        history(checks, standalone)
    }

    /// Format one comparison alongside its original check and recorded observations.
    pub fn describe_file_check(&self, result: &VerificationFileComparison) -> Vec<String> {
        comparison(self, result)
    }
}

pub(crate) fn select<'a>(
    checks: &'a [RecordedVerification],
    identity: Option<(&ModelAttemptId, &EffectId)>,
) -> Result<&'a RecordedVerification, String> {
    match identity {
        None => checks.last().ok_or_else(|| "No recorded verification checks.".to_owned()),
        Some((attempt, effect)) => checks
            .iter()
            .find(|check| {
                check.file_baseline.as_ref().is_some_and(|baseline| {
                    &baseline.attempt_id == attempt && &baseline.effect_id == effect
                })
            })
            .ok_or_else(|| {
                format!(
                    "No verification with a file baseline has attempt={} and effect={} in this Session.",
                    single_line_terminal_text(attempt.as_str()),
                    single_line_terminal_text(effect.as_str())
                )
            }),
    }
}

pub(crate) fn history(checks: &[RecordedVerification], standalone: bool) -> Vec<String> {
    if checks.is_empty() {
        return vec!["No recorded verification checks.".to_owned()];
    }
    let mut lines = vec!["Verification history (newest first):".to_owned()];
    for check in checks.iter().rev() {
        lines.push(check.check_heading());
        if let Some(baseline) = &check.file_baseline {
            let attempt = single_line_terminal_text(baseline.attempt_id.as_str());
            let effect = single_line_terminal_text(baseline.effect_id.as_str());
            lines.push(format!("  attempt={attempt}"));
            lines.push(format!("  effect={effect}"));
            let quote_id = |id: &str| {
                (!id.chars().any(char::is_control))
                    .then(|| shlex::try_quote(id).ok().map(|quoted| quoted.into_owned()))
                    .flatten()
            };
            match (
                quote_id(baseline.attempt_id.as_str()),
                quote_id(baseline.effect_id.as_str()),
            ) {
                (Some(attempt), Some(effect)) => lines.push(if standalone {
                    format!("  Select: --check-files --attempt {attempt} --effect {effect}")
                } else {
                    format!("  Select: /changes --check-files {attempt} {effect}")
                }),
                _ => lines.push(
                    "  Selection IDs cannot be represented in a terminal command.".to_owned(),
                ),
            }
        } else {
            lines.push("  No file baseline.".to_owned());
        }
    }
    lines
}

fn observation(value: Option<&VerificationFileObservation>) -> String {
    match value {
        Some(VerificationFileObservation::ReadVersion { read_version }) => {
            format!("version {}", single_line_terminal_text(read_version))
        }
        Some(VerificationFileObservation::Error { error }) => {
            format!("read failed: {}", single_line_terminal_text(error))
        }
        None => "observation unavailable".to_owned(),
    }
}

fn relation(value: VerificationFileVersionRelation) -> &'static str {
    match value {
        VerificationFileVersionRelation::Same => "same version",
        VerificationFileVersionRelation::Different => "version changed",
        VerificationFileVersionRelation::Unavailable => "comparison unavailable",
    }
}

pub(crate) fn comparison(
    check: &RecordedVerification,
    result: &VerificationFileComparison,
) -> Vec<String> {
    let mut lines = vec![format!("Original check: {}", check.check_heading())];
    let Some(baseline) = &check.file_baseline else {
        lines
            .push("This check has no file baseline. Use --list to find an older check.".to_owned());
        return lines;
    };
    lines.push(format!(
        "attempt: {}",
        single_line_terminal_text(baseline.attempt_id.as_str())
    ));
    lines.push(format!(
        "effect: {}",
        single_line_terminal_text(baseline.effect_id.as_str())
    ));
    if let Some(issue) = &baseline.observation_issue {
        lines.push(format!(
            "Recorded observation: {}",
            single_line_terminal_text(issue)
        ));
    }
    match result {
        VerificationFileComparison::NoBaseline => {
            lines.push("This check has no file baseline.".to_owned());
        }
        VerificationFileComparison::Compared { files } => {
            for (recorded, current) in baseline.files.iter().zip(files) {
                lines.push(format!(
                    "{}:{}",
                    single_line_terminal_text(recorded.workspace_id.as_str()),
                    single_line_terminal_text(&recorded.path)
                ));
                lines.push(format!(
                    "  before: {}",
                    observation(recorded.before.as_ref())
                ));
                lines.push(format!(
                    "  after:  {}",
                    observation(recorded.after.as_ref())
                ));
                lines.push(format!(
                    "  last read: {}",
                    observation(Some(&current.current))
                ));
                lines.push(format!(
                    "  before → after: {}",
                    relation(current.before_vs_after)
                ));
                lines.push(format!(
                    "  after → last read: {}",
                    relation(current.current_vs_after)
                ));
            }
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_protocol::{SessionId, ToolCallId, TurnId, WorkspaceId};

    fn check(with_baseline: bool) -> RecordedVerification {
        RecordedVerification {
            turn_id: TurnId::new("turn").unwrap(),
            tool_call_id: ToolCallId::new("call").unwrap(),
            command: "python -m unittest".to_owned(),
            conclusion: "passed".to_owned(),
            exit_code: Some(0),
            elapsed_ms: None,
            workspace_ids: None,
            cwd_workspace_id: None,
            cwd: None,
            subsequent_edit: None,
            uncertain_edit: None,
            background: None,
            file_baseline: with_baseline.then(|| crate::RecordedVerificationFileBaseline {
                session_id: SessionId::new("session").unwrap(),
                attempt_id: ModelAttemptId::new("old-attempt").unwrap(),
                effect_id: EffectId::new("old-effect").unwrap(),
                files: vec![crate::RecordedVerificationFile {
                    workspace_id: WorkspaceId::new("linked").unwrap(),
                    path: "price file.py".to_owned(),
                    before: Some(VerificationFileObservation::ReadVersion {
                        read_version: "old".to_owned(),
                    }),
                    after: Some(VerificationFileObservation::ReadVersion {
                        read_version: "old".to_owned(),
                    }),
                }],
                observation_issue: None,
            }),
        }
    }

    #[test]
    fn latest_without_baseline_does_not_skip_it_and_old_identity_is_discoverable() {
        let checks = vec![check(true), check(false)];
        let latest = select(&checks, None).unwrap();
        assert!(latest.file_baseline.is_none());
        assert!(
            comparison(latest, &VerificationFileComparison::NoBaseline)
                .join("\n")
                .contains("no file baseline")
        );
        let list = history(&checks, false).join("\n");
        assert!(list.contains("/changes --check-files old-attempt old-effect"));
        let attempt = ModelAttemptId::new("old-attempt").unwrap();
        let effect = EffectId::new("old-effect").unwrap();
        assert!(
            select(&checks, Some((&attempt, &effect)))
                .unwrap()
                .file_baseline
                .is_some()
        );
    }

    #[test]
    fn history_selection_quotes_whitespace_and_apostrophes_for_copying() {
        let mut check = check(true);
        let baseline = check.file_baseline.as_mut().unwrap();
        let attempt = ModelAttemptId::new("attempt's 1").unwrap();
        let effect = EffectId::new("builtin-effect:call 1").unwrap();
        baseline.attempt_id = attempt.clone();
        baseline.effect_id = effect.clone();
        let lines = history(&[check.clone()], false);
        let command = lines
            .iter()
            .find_map(|line| line.strip_prefix("  Select: "))
            .unwrap();
        assert_eq!(
            crate::cli::file_check_command(command),
            Some(Ok(crate::cli::FileCheckRequest::Exact(attempt, effect,)))
        );
        let lines = history(&[check], true);
        let command = lines
            .iter()
            .find_map(|line| line.strip_prefix("  Select: "))
            .unwrap();
        assert_eq!(
            shlex::split(command).unwrap(),
            vec![
                "--check-files",
                "--attempt",
                "attempt's 1",
                "--effect",
                "builtin-effect:call 1"
            ]
        );
    }

    #[test]
    fn comparison_keeps_the_original_exit_and_the_exact_read_error() {
        let check = check(true);
        let result = VerificationFileComparison::Compared {
            files: vec![crate::VerificationFileComparisonEntry {
                workspace_id: WorkspaceId::new("linked").unwrap(),
                path: "price file.py".to_owned(),
                before_vs_after: VerificationFileVersionRelation::Same,
                current: VerificationFileObservation::Error {
                    error: "file missing".to_owned(),
                },
                current_vs_after: VerificationFileVersionRelation::Unavailable,
            }],
        };
        let text = comparison(&check, &result).join("\n");
        for value in [
            "passed",
            "exit 0",
            "linked:price file.py",
            "version old",
            "read failed: file missing",
            "after → last read: comparison unavailable",
            "comparison unavailable",
        ] {
            assert!(text.contains(value), "{text}");
        }
    }
}
