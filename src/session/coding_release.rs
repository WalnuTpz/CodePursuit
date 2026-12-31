use super::*;
use crate::coding_workspace::{
    ReleasePreview, release_preview, remove_checked, restore_unstarted_release,
};
use codepursuit_storage::{BackgroundCodingTask, read_stopped_coding_descriptor};
use sha2::{Digest, Sha256};

fn discard_token(task: &BackgroundCodingTask, preview: &ReleasePreview) -> String {
    // The original root owner stays the same across continuations.
    let mut hash = Sha256::new();
    hash.update(b"codepursuit-user-discard-v1\0");
    hash.update(preview.token.as_bytes());
    hash.update(task.spec.task_id.as_bytes());
    format!("{:x}", hash.finalize())
}

impl SessionRuntime {
    pub(crate) fn release_background_coding_task(
        &mut self,
        task_id: &str,
    ) -> Result<bool, SessionRuntimeError> {
        self.release_background_coding_task_with_discard(task_id, None)
    }

    pub(crate) fn release_background_coding_task_with_discard(
        &mut self,
        task_id: &str,
        discard_token: Option<&str>,
    ) -> Result<bool, SessionRuntimeError> {
        let task = self.journal.background_coding_task(task_id)?;
        self.release_coding_workspace(&task.spec.child_session_id, Some(&task), discard_token)
    }

    pub(crate) fn release_background_coding_root(
        &mut self,
        child_session_id: &str,
    ) -> Result<bool, SessionRuntimeError> {
        // A tool invocation never carries the user's discard confirmation, even in Full mode.
        self.release_coding_workspace(child_session_id, None, None)
    }

    fn release_coding_workspace(
        &mut self,
        child_session_id: &str,
        requested: Option<&BackgroundCodingTask>,
        confirmation: Option<&str>,
    ) -> Result<bool, SessionRuntimeError> {
        use codepursuit_storage::{
            BackgroundCodingRootLifetime, BackgroundCodingSetupPhase, DeleteChildKind,
        };
        let conflict = |detail: String| {
            SessionRuntimeError::Storage(SqliteJournalError::BackgroundCodingTaskConflict {
                task_id: requested
                    .map_or(child_session_id, |task| &task.spec.task_id)
                    .to_owned(),
                detail,
            })
        };
        let child = crate::coding_child::canonical_coding_child_session_id(child_session_id)
            .map_err(|error| conflict(error.to_string()))?;
        let root = self.journal.background_coding_root(child_session_id)?;
        if root.lifetime == BackgroundCodingRootLifetime::Released {
            return Ok(false);
        }
        crate::coding_workspace::validate_coding_workspace_owner(&self.database_path, &root.spec)
            .map_err(|error| conflict(error.to_string()))?;
        if !matches!(
            root.lifetime,
            BackgroundCodingRootLifetime::Retained | BackgroundCodingRootLifetime::ReleasePending
        ) {
            return Err(conflict(format!(
                "coding workspace is {}",
                root.lifetime.as_str()
            )));
        }
        if self
            .coding_child_registry
            .as_ref()
            .is_some_and(|registry| registry.coding_tasks().owns_child(child_session_id))
        {
            return Err(conflict(
                "coding worker is still active; stop it before release".to_owned(),
            ));
        }
        let database = crate::child_data::root(
            &self.database_path,
            codepursuit_storage::DeleteChildKind::Coding,
        )
        .join(format!(
            "{}.db",
            crate::coding_child::coding_child_identity_from_id(&child)
        ));
        let metadata = match std::fs::symlink_metadata(&database) {
            Ok(metadata) if metadata.file_type().is_file() => Some(metadata),
            Ok(_) => {
                return Err(conflict(
                    "coding child database is not a regular file".to_owned(),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(conflict(format!(
                    "could not inspect coding child database: {error}"
                )));
            }
        };
        let _child_owner = if metadata.is_some() {
            let owner = acquire_owner_lock(&database)?;
            let descriptor =
                SqliteRuntimeJournal::read_session_descriptor(&database, child.clone())?;
            crate::coding_child::validate_isolated_coding_grant(
                &child,
                self.projection().session_id(),
                &descriptor,
                &root.spec,
            )
            .map_err(|error| conflict(error.to_string()))?;
            let scope = SqliteRuntimeJournal::delete_child_scope(
                &database,
                DeleteChildKind::Coding,
                &child,
                self.projection().session_id(),
            )?;
            if !scope.unresolved.is_empty() {
                return Err(conflict(format!(
                    "coding child has unresolved work: {:?}",
                    scope.unresolved
                )));
            }
            Some(owner)
        } else {
            if root.setup_phase == BackgroundCodingSetupPhase::ChildBound {
                return Err(conflict(
                    "the bound coding child database is missing".to_owned(),
                ));
            }
            None
        };
        let current = self
            .journal
            .latest_background_coding_task(child_session_id)?
            .ok_or_else(|| conflict("no task owns this coding workspace".to_owned()))?;
        let latest = &current.spec.task_id;
        if let Some(task) = requested {
            if task.observed_end_sequence.is_some() {
                read_stopped_coding_descriptor(&database, task).map_err(|error| {
                    conflict(format!(
                        "{error}. Review the current task with /tasks release {latest}"
                    ))
                })?;
            }
            if task.spec.task_id != *latest {
                return Err(conflict(format!(
                    "This workspace was continued. Review /tasks release {latest}"
                )));
            }
        }
        // A retry after a crash and an edit during release need the same
        // check under both locks. A partially deleted tree cannot be resumed.
        let restore = |runtime: &mut Self, pending: &codepursuit_storage::BackgroundCodingRoot| {
            if restore_unstarted_release(&runtime.database_path, pending)
                .map_err(|error| conflict(format!("Could not restore task {latest}: {error}")))?
            {
                runtime
                    .journal
                    .cancel_background_coding_root_release(child_session_id)
                    .map_err(|error| runtime.coding_task_storage_error(error))?;
            }
            Ok::<(), SessionRuntimeError>(())
        };
        if root.lifetime == BackgroundCodingRootLifetime::ReleasePending {
            restore(self, &root)?;
        }
        let preview = release_preview(&self.database_path, &root)
            .map_err(|error| conflict(format!("Could not inspect task {latest}: {error}")))?;
        match (&preview, requested) {
            (Some(_), None) => {
                return Err(conflict(format!(
                    "Task {latest} has work that may be lost. Only the user can discard it. Ask them to review /tasks release {latest}."
                )));
            }
            (Some(preview), Some(task)) => {
                let token = discard_token(task, preview);
                if confirmation != Some(token.as_str()) {
                    let stale = if confirmation.is_some() {
                        "The discard confirmation is stale or belongs to another task. "
                    } else {
                        ""
                    };
                    return Err(conflict(format!(
                        "{stale}{} To discard this version, run /tasks release {latest} --discard {token}",
                        preview.summary
                    )));
                }
            }
            (None, _) if confirmation.is_some() => {
                return Err(conflict(format!(
                    "The workspace changed. Review /tasks release {latest} again."
                )));
            }
            (None, _) => {}
        }
        let pending = self
            .journal
            .mark_background_coding_root_release_pending(child_session_id)
            .map_err(|error| self.coding_task_storage_error(error))?;
        let removed = match remove_checked(
            &self.database_path,
            &pending,
            preview.as_ref().map(|p| p.token.as_str()),
        ) {
            Ok(removed) => removed,
            Err(error) => {
                restore(self, &pending)?;
                return Err(conflict(format!(
                    "Could not release coding workspace: {error} Review /tasks release {latest}."
                )));
            }
        };
        self.journal
            .mark_background_coding_root_released(child_session_id)
            .map_err(|error| self.coding_task_storage_error(error))?;
        Ok(removed)
    }
}
