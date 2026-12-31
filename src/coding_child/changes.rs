use super::*;
use crate::git_diff::DiffCapture;
use codepursuit_core::WorkspaceRelativePathV1;
use codepursuit_platform::{
    PreparedGitWorkspace, list_git_workspace_changes, read_git_workspace_change,
};
use std::sync::Mutex;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangesRequest {
    task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    byte_offset: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    byte_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    diff_version: Option<String>,
}

pub(super) struct StoppedCodingWorkspace {
    pub(super) workspace: ManagedWorkspace,
    pub(super) prepared: PreparedGitWorkspace,
    pub(super) scope: serde_json::Value,
    pub(super) owner: Arc<crate::session::SessionOwnerLock>,
}

impl ChangesRequest {
    fn parse(json: &str) -> Result<Self, RuntimePortError> {
        let mut request: Self = serde_json::from_str(json).map_err(planning_error)?;
        if !valid_coding_task_id(&request.task_id) {
            return Err(planning_error("task_id must be a canonical coding task ID"));
        }
        if let Some(path) = &request.path {
            WorkspaceRelativePathV1::new(path.clone()).map_err(planning_error)?;
            if request.cursor.is_some() {
                return Err(planning_error(
                    "cursor is only valid for a changes file list",
                ));
            }
            let offset = request.byte_offset.get_or_insert(0);
            let count = request.byte_count.get_or_insert(4096);
            if !(4..=8192).contains(count) {
                return Err(planning_error("byte_count must be between 4 and 8192"));
            }
            if *offset != 0 && request.diff_version.is_none() {
                return Err(planning_error("later diff pages require diff_version"));
            }
        } else if request.byte_offset.is_some()
            || request.byte_count.is_some()
            || request.diff_version.is_some()
        {
            return Err(planning_error("diff paging requires path"));
        }
        Ok(request)
    }
}

impl CodingChildRegistry {
    pub(super) fn changes_intent(
        &self,
        call: ToolCallId,
        json: &str,
    ) -> Result<ToolIntent, RuntimePortError> {
        let request = ChangesRequest::parse(json)?;
        let principal = ToolPrincipal::new(
            ToolPrincipalKind::RuntimeSubagent,
            "coding",
            self.workspace.binding().workspace_id().clone(),
        )
        .map_err(planning_error)?;
        let effect =
            EffectId::new(format!("coding-changes:{}", call.as_str())).map_err(planning_error)?;
        ToolIntent::new(
            call,
            principal,
            CODING_CHANGES_OPERATION,
            serde_json::to_string(&request).map_err(planning_error)?,
            vec![format!("coding-task:{}", request.task_id)],
            vec![],
            vec![PlannedEffect::new(effect, EffectRecovery::SafeRetry)],
        )
        .map_err(planning_error)
    }

    pub(crate) fn execute_changes(
        &self,
        intent: &ToolIntent,
        cancellation: ProcessCancellation,
    ) -> Result<ToolHandlerReturn, RuntimePortError> {
        if !self.authorizes(intent) {
            return Err(planning_error(
                "coding changes failed its canonical authorizer",
            ));
        }
        let request = ChangesRequest::parse(intent.normalized_arguments())?;
        match self.read_changes(&request, &cancellation) {
            Ok(json) => {
                let result = ToolResult::json(
                    json.to_string(),
                    ToolResultSensitivity::Workspace,
                    ToolResultInjectionBoundary::UntrustedExternal,
                )
                .map_err(|error| RuntimePortError::new(error.to_string()))?;
                Ok(ToolHandlerReturn::new(
                    intent.effect().effect_id().clone(),
                    EffectOutcome::Applied,
                    result,
                ))
            }
            Err(detail) => failed_result(
                intent,
                EffectOutcome::Failed,
                &format!(
                    "Coding changes unavailable: {}",
                    crate::mcp::concise_issue(&detail)
                ),
            ),
        }
    }

    pub(super) fn with_stopped_workspace<T>(
        &self,
        task_id: &str,
        read: impl FnOnce(
            &ManagedWorkspace,
            &PreparedGitWorkspace,
            &serde_json::Value,
        ) -> Result<T, String>,
    ) -> Result<T, String> {
        let source = self.open_stopped_workspace(task_id)?;
        read(&source.workspace, &source.prepared, &source.scope)
    }

    pub(super) fn open_stopped_workspace(
        &self,
        task_id: &str,
    ) -> Result<StoppedCodingWorkspace, String> {
        let store = self
            .parent_store
            .as_ref()
            .ok_or("current parent coding store is unavailable")?;
        let (task, root, database) = store
            .read_background_coding_workspace(task_id)
            .map_err(coding_output_storage_cause)?;
        if !matches!(
            task.state,
            BackgroundCodingTaskState::Completed
                | BackgroundCodingTaskState::Failed
                | BackgroundCodingTaskState::Cancelled
                | BackgroundCodingTaskState::TimedOut
        ) {
            return Err(
                "task must be stopped with a known outcome before inspecting changes".into(),
            );
        }
        if self.tasks.owns_child(&task.spec.child_session_id) {
            return Err("coding worker is still active".into());
        }
        let attempt =
            ModelAttemptId::new(task.spec.attempt_id.clone()).map_err(|error| error.to_string())?;
        let effect =
            EffectId::new(task.spec.effect_id.clone()).map_err(|error| error.to_string())?;
        let source = self.read_source(&attempt, &effect)?;
        let owner = crate::session::acquire_owner_lock(&source.database)
            .map_err(|error| error.to_string())?;
        let descriptor =
            codepursuit_storage::read_stopped_coding_descriptor(&source.database, &task)
                .map_err(coding_output_storage_cause)?;
        self.validate_read_grant(&source, &descriptor)?;
        let workspace = crate::coding_workspace::open_coding_workspace(&database, &root)
            .map_err(|error| error.to_string())?;
        let prepared = PreparedGitWorkspace {
            root_binding: workspace.binding().clone(),
            commit: root.spec.base_commit.clone(),
            policy: GitMaterializationPolicy {
                autocrlf: root.spec.materialization_policy.autocrlf.clone(),
                eol: root.spec.materialization_policy.eol.clone(),
                safecrlf: root.spec.materialization_policy.safecrlf.clone(),
                check_roundtrip_encoding: root
                    .spec
                    .materialization_policy
                    .check_roundtrip_encoding
                    .clone(),
            },
        };
        let scope = integration_scope(&task, &root.spec);
        Ok(StoppedCodingWorkspace {
            workspace,
            prepared,
            scope,
            owner,
        })
    }

    fn read_changes(
        &self,
        request: &ChangesRequest,
        cancellation: &ProcessCancellation,
    ) -> Result<serde_json::Value, String> {
        self.with_stopped_workspace(&request.task_id, |workspace, prepared, scope| {
        let started = Instant::now();
        let timeout = Duration::from_secs(30);
        let changes = list_git_workspace_changes(workspace, prepared, timeout, cancellation)
            .map_err(|error| error.to_string())?;
        let mut result = serde_json::json!({"operation": CODING_CHANGES_OPERATION, "observation_kind": "current_workspace",
            "task_id": request.task_id, "child_session_id": scope["child_session_id"], "child_turn_id": scope["child_turn_id"],
            "parent_attempt_id": scope["parent_attempt_id"], "parent_effect_id": scope["parent_effect_id"], "base_commit": prepared.commit,
            "confirmed_end_sequence": scope["confirmed_end_sequence"],
            "scope": "original H tracked paths and current worktree non-ignored new files; child index excluded"});
        if let Some(path) = &request.path {
            let change = changes.iter().find(|entry| &entry.path == path);
            let relative = WorkspaceRelativePathV1::new(path.clone()).map_err(|error| error.to_string())?;
            let offset = request.byte_offset.unwrap_or(0);
            let count = request.byte_count.unwrap_or(4096);
            let capture = Arc::new(Mutex::new(DiffCapture::new(offset, count)));
            let remaining = || timeout
                .checked_sub(started.elapsed())
                .ok_or("coding change observation timed out");
            let source;
            if let Some(change) = change {
                source = super::integrate::capture_source(workspace, &relative);
                let sink = Arc::clone(&capture);
                read_git_workspace_change(
                    workspace,
                    prepared,
                    change,
                    remaining()?,
                    cancellation,
                    move |bytes| sink.lock().expect("diff capture poisoned").push(&bytes),
                )
                .map_err(|error| error.to_string())?;
            } else {
                // A correction can restore H or remove an earlier addition.
                // Only allow an explicit path already adopted from this child.
                if self.integration_history(scope, &relative)?.is_empty() {
                    return Err("path is not in the current change list".into());
                }
                let original = codepursuit_platform::read_git_workspace_base_entry(
                    workspace, prepared, &relative, remaining()?, cancellation,
                ).map_err(|error| error.to_string())?;
                let restored = super::integrate::capture_source(workspace, &relative)?;
                match (original, restored.bytes.as_deref()) {
                    (Some(_), Some(bytes)) => {
                        result["scope"] = "Previously integrated path, no diff against H. Full current text follows.".into();
                        capture.lock().expect("diff capture poisoned").push(bytes);
                    }
                    (None, None) => {
                        result["scope"] = "The previously integrated addition is now absent in the child.".into();
                    }
                    _ => return Err("path is not in the current change list".into()),
                }
                source = Ok(restored);
            }
            let capture = Arc::try_unwrap(capture)
                .map_err(|_| "diff capture still owned after execution")?
                .into_inner()
                .map_err(|_| "diff capture poisoned")?
                .finish();
            let version = version(scope, &(path, capture.raw_digest));
            if request
                .diff_version
                .as_ref()
                .is_some_and(|expected| expected != &version)
            {
                return Err(
                    "diff_version changed; start a new observation at byte_offset 0".into(),
                );
            }
            if !capture.valid_offset {
                return Err("byte_offset is outside the diff or splits a UTF-8 character".into());
            }
            match source {
                Ok(source) => {
                    if workspace.inspect_expected_base(&relative).map_err(|error| error.to_string())? != source.base {
                        return Err("selected coding file changed during preview; start a new observation".into());
                    }
                    result["source_version"] = serde_json::json!(super::integrate::source_version(scope, path, &source));
                }
                Err(reason) => {
                    result["source_version"] = serde_json::Value::Null;
                    result["integration_unavailable"] = serde_json::json!(reason);
                }
            }
            let next = offset + capture.text.len() as u64;
            result["path"] = serde_json::json!(path);
            result["diff_version"] = serde_json::json!(version);
            result["byte_offset"] = serde_json::json!(offset);
            result["size_bytes"] = serde_json::json!(capture.size_bytes);
            result["next_offset"] = serde_json::json!((next < capture.size_bytes).then_some(next));
            result["utf8_replacements"] = serde_json::json!(capture.utf8_replacements);
            result["text"] = serde_json::json!(capture.text);
        } else {
            let entries: Vec<_> = changes.iter().map(|entry| serde_json::json!({"path": entry.path, "status": entry.status, "old_mode": entry.old_mode, "new_mode": entry.new_mode})).collect();
            let version = version(scope, &entries);
            let offset = if let Some(cursor) = &request.cursor {
                let (expected, offset) = cursor.rsplit_once(':').ok_or("invalid changes cursor")?;
                if expected != version {
                    return Err("changes_version changed; start a new file list".into());
                }
                offset
                    .parse::<usize>()
                    .map_err(|_| "invalid changes cursor")?
            } else {
                0
            };
            if offset > entries.len() {
                return Err("changes cursor is past the file list".into());
            }
            let mut page = Vec::new();
            let mut bytes = 0;
            for entry in &entries[offset..] {
                let size = entry.to_string().len();
                if bytes + size > 32 * 1024 {
                    break;
                }
                bytes += size;
                page.push(entry.clone());
            }
            if page.is_empty() && offset < entries.len() {
                return Err("one change entry exceeds the result page limit".into());
            }
            let next = offset + page.len();
            result["files"] = serde_json::json!(page);
            result["total_files"] = serde_json::json!(entries.len());
            result["changes_version"] = serde_json::json!(version);
            result["next_cursor"] =
                serde_json::json!((next < entries.len()).then(|| format!("{version}:{next}")));
        }
        Ok(result)
        })
    }
}

pub(super) fn integration_scope(
    task: &BackgroundCodingTask,
    root: &impl Serialize,
) -> serde_json::Value {
    serde_json::json!({
        "task_id": task.spec.task_id,
        "child_session_id":task.spec.child_session_id,
        "child_turn_id":task.spec.child_turn_id,
        "confirmed_end_sequence":task.observed_end_sequence,
        "parent_attempt_id":task.spec.attempt_id,
        "parent_effect_id":task.spec.effect_id,
        "root":root,
    })
}

pub(super) fn version(scope: &serde_json::Value, value: &impl Serialize) -> String {
    let mut hash = Sha256::new();
    hash.update(b"codepursuit-coding-changes-v1\0");
    hash.update(scope.to_string());
    hash.update(serde_json::to_vec(value).expect("change metadata serializes"));
    format!("sha256:{:x}", hash.finalize())
}
