use crate::ProductConfig;
use codepursuit_core::WorkspaceRootBindingV1;
use codepursuit_protocol::SessionId;
use codepursuit_storage::{
    BackgroundCodingRootSpec, DeleteChildKind, SqliteJournalError, SqliteRuntimeJournal,
};
use std::path::{Path, PathBuf};

// Keep the entire database name. A distinct suffix also separates new roots
// from legacy directories shared by databases with the same file stem.
pub(crate) fn root(database: &Path, kind: DeleteChildKind) -> PathBuf {
    database.with_added_extension(match kind {
        DeleteChildKind::Research => "research-data",
        DeleteChildKind::Coding => "coding-data",
    })
}

impl ProductConfig {
    pub fn child_database_root(&self, kind: DeleteChildKind) -> PathBuf {
        root(self.database_path(), kind)
    }
}

// Shared children can use a subset of the parent's workspaces. Isolated
// checkouts have a separate identity recorded in their creation grant.
pub(crate) fn workspace_matches(
    database: &Path,
    parent: &SessionId,
    isolated: Option<&BackgroundCodingRootSpec>,
    bindings: &[WorkspaceRootBindingV1],
) -> Result<bool, SqliteJournalError> {
    if let Some(root) = isolated {
        let id = &root.root_identity;
        return Ok(matches!(bindings, [binding]
        if binding.workspace_id().as_str() == root.workspace_id
            && codepursuit_platform::ManagedWorkspace::matches_root_identity(
                binding.root_identity(), id.device, id.inode, id.mode, id.uid,
            )));
    }
    let parent_bindings = SqliteRuntimeJournal::read_session_workspace_bindings(database, parent)?;
    Ok(!bindings.is_empty()
        && bindings
            .iter()
            .all(|binding| parent_bindings.contains(binding)))
}
