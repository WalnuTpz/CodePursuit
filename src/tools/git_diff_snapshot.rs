use super::{NormalizedGitDiffArguments, WorkspaceRelativePathV1};
use codepursuit_core::WorkspaceRootBindingV1;
use codepursuit_platform::{CapturedProcessStream, ProcessCancellation, ProcessExecutionError};
use std::sync::{Arc, Mutex};

pub(super) const MAX_GIT_DIFF_SNAPSHOT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct SnapshotQuery {
    binding: WorkspaceRootBindingV1,
    path: Option<String>,
    base: Option<String>,
    head: Option<String>,
    merge_base: bool,
}

impl SnapshotQuery {
    pub(super) fn new(binding: &WorkspaceRootBindingV1, args: &NormalizedGitDiffArguments) -> Self {
        Self {
            binding: binding.clone(),
            path: args
                .path
                .as_ref()
                .map(WorkspaceRelativePathV1::as_str)
                .map(str::to_owned),
            base: args.base.clone(),
            head: args.head.clone(),
            merge_base: args.merge_base,
        }
    }
}

pub(super) struct GitDiffSnapshot {
    pub(super) query: SnapshotQuery,
    pub(super) id: String,
    pub(super) source_attempt_id: String,
    pub(super) source_effect_id: String,
    pub(super) details: String,
    pub(super) version: String,
    pub(super) text: String,
    pub(super) raw_digest: [u8; 32],
    pub(super) utf8_replacements: u64,
    pub(super) stderr: CapturedProcessStream,
}

#[derive(Default)]
pub(super) struct GitDiffSnapshotCache {
    entry: Mutex<Option<Arc<GitDiffSnapshot>>>,
}

impl GitDiffSnapshotCache {
    pub(super) fn get(
        &self,
        query: &SnapshotQuery,
        version: &str,
        snapshot_id: &str,
        cancellation: &ProcessCancellation,
    ) -> Result<Option<Arc<GitDiffSnapshot>>, ProcessExecutionError> {
        let entry = self
            .entry
            .lock()
            .expect("diff snapshot lock is not poisoned");
        if cancellation.is_cancelled() {
            return Err(ProcessExecutionError::CancelledBeforeStart);
        }
        Ok(entry
            .as_ref()
            .filter(|entry| {
                entry.query == *query && entry.version == version && entry.id == snapshot_id
            })
            .cloned())
    }

    pub(super) fn insert(
        &self,
        snapshot: GitDiffSnapshot,
        cancellation: &ProcessCancellation,
    ) -> bool {
        let old = {
            let mut entry = self
                .entry
                .lock()
                .expect("diff snapshot lock is not poisoned");
            if cancellation.is_cancelled() {
                return false;
            }
            entry.replace(Arc::new(snapshot))
        };
        drop(old);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{
        BuiltinToolExecutor, BuiltinToolPlanner, GIT_DIFF_OPERATION, GitDiffSnapshotMode,
        git_diff_snapshot_id,
    };
    use codepursuit_platform::{HeadTailCapture, ManagedWorkspace};
    use codepursuit_protocol::{EffectOutcome, ModelAttemptId, ToolCallId, WorkspaceId};
    use serde_json::json;

    fn arguments(workspace_id: &WorkspaceId) -> NormalizedGitDiffArguments {
        NormalizedGitDiffArguments {
            workspace_id: workspace_id.clone(),
            staged: false,
            path: Some(WorkspaceRelativePathV1::new("src/file.rs").unwrap()),
            base: Some("a".repeat(40)),
            head: Some("b".repeat(40)),
            merge_base: false,
            byte_offset: 0,
            byte_count: 8,
            diff_version: Some(format!("sha256:{}", "c".repeat(64))),
            snapshot: Some(GitDiffSnapshotMode::Read),
            snapshot_id: Some(git_diff_snapshot_id(
                "attempt\noriginal",
                "effect\"original",
            )),
        }
    }

    fn snapshot(query: SnapshotQuery, version: String) -> GitDiffSnapshot {
        GitDiffSnapshot {
            query,
            id: git_diff_snapshot_id("attempt\noriginal", "effect\"original"),
            source_attempt_id: "attempt\noriginal".to_owned(),
            source_effect_id: "effect\"original".to_owned(),
            details: "workspace_id: snapshot-test\nbaseline: test-base\nhead: test-head\ncomparison: exact\n".to_owned(),
            version,
            text: "0123456789".to_owned(),
            raw_digest: [7; 32],
            utf8_replacements: 0,
            stderr: HeadTailCapture::new(32).finish(),
        }
    }

    fn workspace() -> ManagedWorkspace {
        ManagedWorkspace::open(
            std::env::current_dir().unwrap(),
            WorkspaceId::new("snapshot-test").unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn read_uses_original_observation_and_new_executor_has_no_snapshot() {
        let workspace = workspace();
        let executor = BuiltinToolExecutor::new(&workspace);
        let args = arguments(workspace.binding().workspace_id());
        let query = SnapshotQuery::new(workspace.binding(), &args);
        let version = args.diff_version.clone().unwrap();
        assert!(
            executor
                .git_read_cache
                .diff
                .insert(snapshot(query, version.clone()), &executor.cancellation,)
        );
        let attempt = ModelAttemptId::new("new-attempt").unwrap();
        let input = json!({
            "staged": false, "path": "src/file.rs", "base": "a".repeat(40),
            "head": "b".repeat(40), "byte_offset": 4, "byte_count": 4,
            "diff_version": version, "snapshot": "read", "snapshot_id": args.snapshot_id
        })
        .to_string();
        let intent = BuiltinToolPlanner::new(&workspace)
            .plan_intent(
                &attempt,
                ToolCallId::new("read-call").unwrap(),
                GIT_DIFF_OPERATION,
                &input,
            )
            .unwrap();
        // The SHA values do not name objects: a successful page proves this
        // branch did not try to resolve or execute a Git query.
        let read = executor.execute_intent(&intent).unwrap();
        assert_eq!(read.outcome(), EffectOutcome::Applied);
        let text = read.result().content().as_str();
        assert!(text.contains("output_source: captured\n"));
        assert!(text.contains("source_attempt_id: \"attempt\\noriginal\"\n"));
        assert!(text.contains("source_effect_id: \"effect\\\"original\"\n"));
        assert!(text.contains("termination: exited\nexit_code: Some(0)\n"));
        assert!(text.contains("byte_offset: 4\nreturned_bytes: 4\n"));
        assert!(text.contains("\n\nstdout:\n4567\n\nstderr:\n"));

        let reopened = BuiltinToolExecutor::new(&workspace);
        let missing = reopened.execute_intent(&intent).unwrap();
        assert_eq!(missing.outcome(), EffectOutcome::Failed);
        assert!(
            missing
                .result()
                .content()
                .as_str()
                .contains("snapshot_unavailable")
        );
    }

    #[test]
    fn snapshot_replacement_and_cancel_preserve_the_last_successful_entry() {
        let workspace = workspace();
        let executor = BuiltinToolExecutor::new(&workspace);
        let args = arguments(workspace.binding().workspace_id());
        let original = SnapshotQuery::new(workspace.binding(), &args);
        let version = args.diff_version.clone().unwrap();
        let original_id = args.snapshot_id.clone().unwrap();
        let active = ProcessCancellation::default();
        assert!(
            executor
                .git_read_cache
                .diff
                .insert(snapshot(original.clone(), version.clone()), &active)
        );

        let mut different = arguments(workspace.binding().workspace_id());
        different.path = Some(WorkspaceRelativePathV1::new("other.rs").unwrap());
        let replacement = SnapshotQuery::new(workspace.binding(), &different);
        assert!(
            executor
                .git_read_cache
                .diff
                .get(&replacement, &version, &original_id, &active)
                .unwrap()
                .is_none()
        );
        let cancelled = ProcessCancellation::default();
        cancelled.cancel();
        assert!(
            !executor
                .git_read_cache
                .diff
                .insert(snapshot(replacement.clone(), version.clone()), &cancelled)
        );
        assert!(matches!(
            executor
                .git_read_cache
                .diff
                .get(&original, &version, &original_id, &cancelled),
            Err(ProcessExecutionError::CancelledBeforeStart)
        ));
        assert!(
            executor
                .git_read_cache
                .diff
                .get(&original, &version, &original_id, &active)
                .unwrap()
                .is_some()
        );
        assert!(
            executor
                .git_read_cache
                .diff
                .insert(snapshot(replacement.clone(), version.clone()), &active)
        );
        assert!(
            executor
                .git_read_cache
                .diff
                .get(&original, &version, &original_id, &active)
                .unwrap()
                .is_none()
        );
        assert!(
            executor
                .git_read_cache
                .diff
                .get(&replacement, &version, &original_id, &active)
                .unwrap()
                .is_some()
        );
        assert!(
            executor
                .git_read_cache
                .diff
                .get(
                    &replacement,
                    &format!("sha256:{}", "d".repeat(64)),
                    &original_id,
                    &active
                )
                .unwrap()
                .is_none()
        );
        let mut same_content = snapshot(replacement.clone(), version.clone());
        same_content.source_attempt_id = "later-attempt".to_owned();
        same_content.id = git_diff_snapshot_id(
            &same_content.source_attempt_id,
            &same_content.source_effect_id,
        );
        let replacement_id = same_content.id.clone();
        assert!(executor.git_read_cache.diff.insert(same_content, &active));
        assert!(
            executor
                .git_read_cache
                .diff
                .get(&replacement, &version, &original_id, &active)
                .unwrap()
                .is_none()
        );
        assert!(
            executor
                .git_read_cache
                .diff
                .get(&replacement, &version, &replacement_id, &active)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn snapshot_planner_requires_fixed_commits_version_and_capture_source() {
        let workspace = workspace();
        let planner = BuiltinToolPlanner::new(&workspace);
        let attempt = ModelAttemptId::new("snapshot-attempt").unwrap();
        let plan = |value: serde_json::Value| {
            planner.plan_intent(
                &attempt,
                ToolCallId::new("call").unwrap(),
                GIT_DIFF_OPERATION,
                &value.to_string(),
            )
        };
        let head = "b".repeat(40);
        assert!(
            plan(json!({"staged":false,"head":"HEAD","empty_tree":true,"snapshot":"capture"}))
                .is_err()
        );
        assert!(
            plan(json!({"staged":false,"head":head,"empty_tree":true,"snapshot":"read"})).is_err()
        );
        let version = format!("sha256:{}", "c".repeat(64));
        let id = format!("sha256:{}", "d".repeat(64));
        assert!(plan(json!({"staged":false,"head":"b".repeat(40),"empty_tree":true,"snapshot":"read","diff_version":version})).is_err());
        assert!(plan(json!({"staged":false,"head":"b".repeat(40),"empty_tree":true,"snapshot":"capture","snapshot_id":id})).is_err());
        assert!(plan(json!({"staged":false,"snapshot_id":"sha256:bad"})).is_err());
        let capture = plan(
            json!({"staged":false,"head":"b".repeat(40),"empty_tree":true,"snapshot":"capture"}),
        )
        .unwrap();
        let err = BuiltinToolExecutor::new(&workspace)
            .execute_intent(&capture)
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("requires a source attempt context")
        );
        let normal = plan(json!({"staged":false})).unwrap();
        let arguments: serde_json::Value =
            serde_json::from_str(normal.normalized_arguments()).unwrap();
        assert!(arguments.get("snapshot").is_none());
        assert!(arguments.get("snapshot_id").is_none());
    }
}
