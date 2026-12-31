use super::{InterfaceCauseClass, InterfaceProblem, SessionId, TurnId, cli_problem};
use serde::Serialize;

#[derive(Serialize)]
enum InputFailureKind {
    #[serde(rename = "run.rejected")]
    Rejected,
    #[serde(rename = "run.outcome_unknown")]
    Unknown,
}

/// Machine-readable result when one-shot input does not have a confirmed Turn.
#[derive(Serialize)]
pub struct RunInputFailure {
    schema_version: u16,
    kind: InputFailureKind,
    session_id: Option<SessionId>,
    turn_id: Option<TurnId>,
    turn_created: Option<bool>,
    provider_dispatched: Option<bool>,
    problem: InterfaceProblem,
}

impl RunInputFailure {
    pub(super) fn write(&self, output: &mut dyn std::io::Write) -> std::io::Result<()> {
        serde_json::to_writer(&mut *output, self).map_err(std::io::Error::other)?;
        output.write_all(b"\n")?;
        output.flush()
    }

    /// Input validation can fail before a Session has been opened.
    pub fn invalid_prompt(message: &str) -> Self {
        Self::rejected(None, cli_problem("cli.invalid_prompt", message))
    }

    pub(super) fn rejected(session_id: Option<SessionId>, problem: InterfaceProblem) -> Self {
        Self {
            schema_version: 1,
            kind: InputFailureKind::Rejected,
            session_id,
            turn_id: None,
            turn_created: Some(false),
            provider_dispatched: Some(false),
            problem,
        }
    }

    pub(super) fn recovered(
        session_id: &SessionId,
        reason: &str,
        dispatched: Option<bool>,
    ) -> Self {
        Self {
            provider_dispatched: dispatched,
            ..Self::rejected(
                Some(session_id.clone()),
                cli_problem("session.input_rejected", reason),
            )
        }
    }

    pub(super) fn unconfirmed(session_id: &SessionId, reason: &str) -> Self {
        Self {
            schema_version: 1,
            kind: InputFailureKind::Unknown,
            session_id: Some(session_id.clone()),
            turn_id: None,
            turn_created: None,
            provider_dispatched: None,
            problem: InterfaceProblem {
                code: "session.input_outcome_unknown".into(),
                message: reason.to_owned(),
                cause_class: InterfaceCauseClass::Recovery,
                remediation: "Inspect the Session and recovered input before submitting again."
                    .into(),
            },
        }
    }

    pub(super) fn record_problem(&mut self, problem: &InterfaceProblem) {
        // The owner reports the command error after settling its input. Keep
        // recovery advice if settlement itself could not be confirmed.
        if matches!(self.kind, InputFailureKind::Rejected) {
            self.problem = problem.clone();
        }
    }
}
