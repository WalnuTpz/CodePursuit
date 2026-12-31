use super::*;
use crate::coding_tasks::{CodingGuidanceDelivery, CodingTaskGuidance};
use codepursuit_storage::{CodingGuidanceReadRequest, read_coding_guidance};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct GuidanceRequest {
    task_id: String,
    child_turn_id: String,
    text: String,
}

pub(super) fn parse_guidance_id(value: &str) -> Result<CommandId, RuntimePortError> {
    let digest = value
        .strip_prefix("coding-guidance-")
        .ok_or_else(|| planning_error("invalid coding guidance ID"))?;
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(planning_error("invalid coding guidance ID"));
    }
    CommandId::new(value).map_err(planning_error)
}

fn delivery_json(delivery: CodingGuidanceDelivery) -> serde_json::Value {
    match delivery {
        CodingGuidanceDelivery::Queued => serde_json::json!({"delivery":"queued", "durable":false}),
        CodingGuidanceDelivery::Accepted {
            sequence,
            attempt_id,
        } => serde_json::json!({
            "delivery":"accepted", "durable":true, "accepted_sequence":sequence.0, "attempt_id":attempt_id.as_str(),
        }),
        CodingGuidanceDelivery::Rejected(detail) => {
            serde_json::json!({"delivery":"rejected", "durable":false, "reason":detail})
        }
        CodingGuidanceDelivery::Unrecorded => {
            serde_json::json!({"delivery":"unrecorded", "durable":false})
        }
    }
}

fn delegated_guidance_text(
    parent_session: &SessionId,
    parent_attempt: &ModelAttemptId,
    parent_effect: &EffectId,
    command: &CommandId,
    text: &str,
) -> Result<String, String> {
    let text = format!(
        "Delegated guidance from the parent Agent for this coding task. Continue under the original Workspace grant and approval policy.\nParent Session: {}\nParent attempt: {}\nParent effect: {}\nGuidance command: {}\n\n{}",
        parent_session.as_str(),
        parent_attempt.as_str(),
        parent_effect.as_str(),
        command.as_str(),
        text,
    );
    if text.len() > codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES {
        return Err(format!(
            "coding guidance with source identity is {} bytes; maximum is {}",
            text.len(),
            codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES,
        ));
    }
    Ok(text)
}

impl CodingChildRegistry {
    pub(super) fn guidance_intent(
        &self,
        call_id: ToolCallId,
        arguments: &str,
    ) -> Result<ToolIntent, RuntimePortError> {
        let mut request: GuidanceRequest =
            serde_json::from_str(arguments).map_err(planning_error)?;
        if !valid_coding_task_id(&request.task_id) {
            return Err(planning_error("task_id must be a canonical coding task ID"));
        }
        TurnId::new(request.child_turn_id.clone()).map_err(planning_error)?;
        request.text = request.text.trim().to_owned();
        if request.text.is_empty() || request.text.contains('\0') {
            return Err(planning_error(
                "coding guidance must be nonempty text without NUL",
            ));
        }
        let principal = ToolPrincipal::new(
            ToolPrincipalKind::RuntimeSubagent,
            "coding",
            self.workspace.binding().workspace_id().clone(),
        )
        .map_err(planning_error)?;
        let effect = EffectId::new(format!("coding-guidance:{}", call_id.as_str()))
            .map_err(planning_error)?;
        ToolIntent::new(
            call_id,
            principal,
            CODING_STEER_OPERATION,
            serde_json::to_string(&request).map_err(planning_error)?,
            vec![
                format!("coding-task:{}", request.task_id),
                format!("coding-turn:{}", request.child_turn_id),
            ],
            Vec::new(),
            vec![PlannedEffect::new(effect, EffectRecovery::ManualRecovery)],
        )
        .map_err(planning_error)
    }

    pub(crate) fn execute_guidance(
        &self,
        intent: &ToolIntent,
        parent_attempt: &ModelAttemptId,
        cancellation: ProcessCancellation,
    ) -> Result<ToolHandlerReturn, RuntimePortError> {
        if !self.authorizes(intent) {
            return Err(planning_error(
                "coding guidance failed its canonical authorizer",
            ));
        }
        let request: GuidanceRequest =
            serde_json::from_str(intent.normalized_arguments()).map_err(planning_error)?;
        if cancellation.is_cancelled() {
            return failed_result(
                intent,
                EffectOutcome::Cancelled,
                "coding guidance was cancelled before delivery",
            );
        }
        let Some(task) = self.tasks.durable_task(&request.task_id) else {
            return failed_result(
                intent,
                EffectOutcome::Failed,
                "coding task not found in this parent Session",
            );
        };
        if task.spec.child_turn_id != request.child_turn_id || task.start_sequence.is_none() {
            return failed_result(
                intent,
                EffectOutcome::Failed,
                "guidance does not target this task's confirmed child Turn",
            );
        }
        let identity = serde_json::json!([
            self.parent_session_id.as_str(),
            request.task_id,
            parent_attempt.as_str(),
            intent.effect().effect_id().as_str(),
            intent.digest().as_str()
        ])
        .to_string();
        let command = CommandId::new(format!(
            "coding-guidance-{:x}",
            Sha256::digest(identity.as_bytes())
        ))
        .map_err(planning_error)?;
        let observed = match self.guidance_observation(&task, &command) {
            Ok(value) => value,
            Err(detail) => return failed_result(intent, EffectOutcome::Failed, &detail),
        };
        let mut result = if observed["durable"] == true {
            observed
        } else {
            let text = match delegated_guidance_text(
                &self.parent_session_id,
                parent_attempt,
                intent.effect().effect_id(),
                &command,
                &request.text,
            ) {
                Ok(text) => text,
                Err(detail) => return failed_result(intent, EffectOutcome::Failed, &detail),
            };
            match self.tasks.queue_guidance(
                &request.task_id,
                CodingTaskGuidance {
                    command_id: command.clone(),
                    turn_id: TurnId::new(request.child_turn_id.clone()).map_err(planning_error)?,
                    text,
                },
            ) {
                Ok(delivery) => delivery_json(delivery),
                Err(detail) => return failed_result(intent, EffectOutcome::Failed, &detail),
            }
        };
        result["operation"] = CODING_STEER_OPERATION.into();
        result["task_id"] = request.task_id.into();
        result["child_turn_id"] = request.child_turn_id.into();
        result["guidance_id"] = command.as_str().into();
        result["read_hint"] = "Use agent.coding.status with this task_id and guidance_id to observe durable acceptance; queued guidance is not automatically resent after reopening.".into();
        let result = ToolResult::json(
            result.to_string(),
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::UntrustedExternal,
        )
        .map_err(planning_error)?;
        Ok(ToolHandlerReturn::new(
            intent.effect().effect_id().clone(),
            EffectOutcome::Applied,
            result,
        ))
    }

    pub(super) fn guidance_observation(
        &self,
        task: &BackgroundCodingTask,
        command: &CommandId,
    ) -> Result<serde_json::Value, String> {
        let child = canonical_coding_child_session_id(&task.spec.child_session_id)
            .map_err(|error| error.to_string())?;
        let database = self
            .state_root
            .join(format!("{}.db", coding_child_identity_from_id(&child)));
        let turn =
            TurnId::new(task.spec.child_turn_id.clone()).map_err(|error| error.to_string())?;
        let start = CommandId::new(task.spec.start_command_id.clone())
            .map_err(|error| error.to_string())?;
        let start_sequence = task
            .start_sequence
            .ok_or_else(|| "coding task has no confirmed child Turn".to_owned())?;
        let observation = read_coding_guidance(
            &database,
            CodingGuidanceReadRequest {
                child_session_id: &child,
                child_turn_id: &turn,
                start_command_id: &start,
                start_sequence: EventSequence(start_sequence),
                guidance_command_id: command,
            },
        )
        .map_err(coding_output_storage_cause)?;
        let root = self
            .parent_store
            .as_ref()
            .ok_or_else(|| "current parent coding store is unavailable".to_owned())?
            .read_background_coding_root(child.as_str())
            .map_err(coding_output_storage_cause)?;
        validate_isolated_coding_grant(
            &child,
            &self.parent_session_id,
            &observation.descriptor,
            &root.spec,
        )
        .map_err(|error| error.to_string())?;
        let delivery = observation
            .acceptance
            .map(|accepted| CodingGuidanceDelivery::Accepted {
                sequence: accepted.accepted_sequence,
                attempt_id: accepted.attempt_id,
            })
            .or_else(|| {
                self.tasks
                    .guidance_delivery(&task.spec.task_id, command)
                    .filter(|delivery| !matches!(delivery, CodingGuidanceDelivery::Accepted { .. }))
            })
            .unwrap_or(CodingGuidanceDelivery::Unrecorded);
        let mut result = delivery_json(delivery);
        result["guidance_id"] = command.as_str().into();
        result["observed_sequence"] = observation.observed_sequence.0.into();
        result["child_turn_id"] = turn.as_str().into();
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delegated_guidance_includes_source_identity_in_fragment_limit() {
        let parent = SessionId::new("parent-session").unwrap();
        let attempt = ModelAttemptId::new("parent-attempt").unwrap();
        let effect = EffectId::new("coding-guidance:steer-control").unwrap();
        let command = CommandId::new(format!("coding-guidance-{}", "1".repeat(64))).unwrap();
        let arguments = serde_json::to_string(&GuidanceRequest {
            task_id: format!("coding-task-{}", "2".repeat(24)),
            child_turn_id: "original-child-turn".to_owned(),
            text: "x".repeat(65_300),
        })
        .unwrap();
        let intent = ToolIntent::new(
            ToolCallId::new("steer-control").unwrap(),
            ToolPrincipal::new(
                ToolPrincipalKind::RuntimeSubagent,
                "coding",
                WorkspaceId::new("parent-workspace").unwrap(),
            )
            .unwrap(),
            CODING_STEER_OPERATION,
            arguments,
            Vec::new(),
            Vec::new(),
            vec![PlannedEffect::new(
                effect.clone(),
                EffectRecovery::ManualRecovery,
            )],
        )
        .expect("the reported guidance fits the original canonical intent bound");
        let request: GuidanceRequest = serde_json::from_str(intent.normalized_arguments()).unwrap();
        let limit = codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES;
        let overhead = delegated_guidance_text(&parent, &attempt, &effect, &command, "")
            .unwrap()
            .len();
        assert!(overhead + request.text.len() > limit);
        let error =
            match delegated_guidance_text(&parent, &attempt, &effect, &command, &request.text) {
                Err(error) => error,
                Ok(_) => panic!("oversized child input must be rejected before it can be queued"),
            };
        assert!(error.contains(&(overhead + request.text.len()).to_string()));
        assert!(error.contains(&limit.to_string()));

        let available = limit - overhead;
        let boundary = "€".repeat(available / 3) + &"x".repeat(available % 3);
        let accepted =
            delegated_guidance_text(&parent, &attempt, &effect, &command, &boundary).unwrap();
        assert_eq!(accepted.len(), limit);
        assert!(accepted.ends_with(&boundary));
        assert!(
            delegated_guidance_text(&parent, &attempt, &effect, &command, &(boundary + "x"))
                .is_err()
        );
    }
}
