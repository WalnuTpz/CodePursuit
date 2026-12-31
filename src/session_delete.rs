use crate::child_data::root as child_root;
use crate::coding_child::{validate_coding_child_grant, validate_isolated_coding_grant};
use crate::coding_workspace::{
    release_preview, remove_coding_workspace, validate_coding_workspace_owner,
};
use crate::config_file::{ConfigFileError, load_product_config};
use crate::data_directory::sibling_cas_root;
use crate::session::{SessionOwnerLock, SessionRuntimeError, acquire_owner_lock};
use codepursuit_protocol::SessionId;
use codepursuit_storage::{
    BackgroundCodingRootLifetime, BackgroundCodingRootSpec, BackgroundCodingSetupPhase,
    DeleteChildDatabaseInfo, DeleteChildKind, DeleteChildRef, DeleteChildReference,
    DeleteUnresolvedKind, DeleteUnresolvedSummary, PendingChildCandidate,
    PendingCodingRootCandidate, PendingSessionDelete, SessionDeletePreview as StoragePreview,
    SessionDeleteScope, SqliteJournalError, SqliteRuntimeJournal, unlink_bound_cas_candidate,
};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionDeleteRequest {
    Preview {
        session_id: SessionId,
    },
    Apply {
        session_id: SessionId,
        confirm_scope: String,
        discard_unresolved: bool,
    },
    Retry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionDeleteStatus {
    Preview,
    Blocked,
    Deleted,
    CleanupPending,
    NoPending,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionDeleteReport {
    pub status: SessionDeleteStatus,
    pub selected_session_id: Option<String>,
    /// The planned closure for preview/blocked reports and the committed
    /// closure for deletion reports.
    pub selected_session_ids: Vec<String>,
    pub counts: BTreeMap<String, u64>,
    pub child_research_ids: Vec<String>,
    pub child_coding_ids: Vec<String>,
    pub cas_candidates: u64,
    pub cas_candidate_bytes: u64,
    pub unresolved_counts: BTreeMap<String, u64>,
    pub configured_default_deleted: bool,
    pub scope_token: Option<String>,
    pub pending_operation_id: Option<String>,
    pub cleanup_completed_count: u64,
    pub cleanup_retained_count: u64,
    pub blockers: Vec<String>,
    pub message: Option<String>,
}

impl SessionDeleteReport {
    fn empty(status: SessionDeleteStatus) -> Self {
        Self {
            status,
            selected_session_id: None,
            selected_session_ids: Vec::new(),
            counts: BTreeMap::new(),
            child_research_ids: Vec::new(),
            child_coding_ids: Vec::new(),
            cas_candidates: 0,
            cas_candidate_bytes: 0,
            unresolved_counts: BTreeMap::new(),
            configured_default_deleted: false,
            scope_token: None,
            pending_operation_id: None,
            cleanup_completed_count: 0,
            cleanup_retained_count: 0,
            blockers: Vec::new(),
            message: None,
        }
    }
}

#[derive(Debug)]
pub enum SessionDeleteError {
    Config(String),
    Io {
        action: &'static str,
        path: PathBuf,
        detail: String,
    },
    Owner(String),
    OwnerBusy,
    Storage(String),
    InvalidLayout(String),
}

impl fmt::Display for SessionDeleteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(detail) => write!(formatter, "could not load configuration: {detail}"),
            Self::Io {
                action,
                path,
                detail,
            } => {
                write!(formatter, "could not {action} {}: {detail}", path.display())
            }
            Self::Owner(detail) => write!(formatter, "Session owner lock failed: {detail}"),
            Self::OwnerBusy => formatter.write_str("a selected Session owner is busy"),
            Self::Storage(detail) => write!(formatter, "Session deletion storage failed: {detail}"),
            Self::InvalidLayout(detail) => formatter.write_str(detail),
        }
    }
}

impl Error for SessionDeleteError {}

fn io_error(action: &'static str, path: &Path, source: io::Error) -> SessionDeleteError {
    SessionDeleteError::Io {
        action,
        path: path.to_path_buf(),
        detail: source.to_string(),
    }
}

fn current_directory() -> Result<PathBuf, SessionDeleteError> {
    std::env::current_dir()
        .map_err(|source| io_error("resolve the current directory for", Path::new("."), source))
}

fn absolute_path(path: &Path, cwd: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

fn require_regular_file(path: &Path) -> Result<(), SessionDeleteError> {
    let metadata =
        fs::symlink_metadata(path).map_err(|source| io_error("inspect", path, source))?;
    if !metadata.file_type().is_file() {
        return Err(SessionDeleteError::InvalidLayout(format!(
            "Session deletion requires a regular database file: {}",
            path.display()
        )));
    }
    Ok(())
}

fn child_id_prefix(kind: DeleteChildKind) -> &'static str {
    match kind {
        DeleteChildKind::Research => "research-",
        DeleteChildKind::Coding => "coding-",
    }
}

fn child_database_path(
    database: &Path,
    kind: DeleteChildKind,
    id: &SessionId,
) -> Result<PathBuf, SessionDeleteError> {
    let suffix = id
        .as_str()
        .strip_prefix(child_id_prefix(kind))
        .ok_or_else(|| {
            SessionDeleteError::InvalidLayout("child Session ID has the wrong kind".to_owned())
        })?;
    let expected = match kind {
        DeleteChildKind::Research => 64,
        DeleteChildKind::Coding => 24,
    };
    if suffix.len() != expected
        || !suffix
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(SessionDeleteError::InvalidLayout(
            "child Session ID is not canonical".to_owned(),
        ));
    }
    Ok(child_root(database, kind).join(format!("{suffix}.db")))
}

// A missing child can mean cleanup already unlinked it. Check only its exact
// legacy paths. Cleanup can also stop between unlinking the DB and its blobs.
fn check_legacy_child(
    database: &Path,
    kind: DeleteChildKind,
    id: &SessionId,
) -> Result<(), SessionDeleteError> {
    let path = child_database_path(database, kind, id)?;
    let name = path.file_name().expect("canonical child database filename");
    let child_in = |root: &Path| match fs::symlink_metadata(root) {
        Ok(metadata) if metadata.is_dir() => Ok(Some(root.join(name))),
        Ok(metadata) if metadata.is_file() => Ok(None),
        Ok(_) => Err(SessionDeleteError::InvalidLayout(format!(
            "Cannot verify child {}. {} is not a real directory.",
            id.as_str(),
            root.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(io_error("inspect child directory", root, source)),
    };
    let exists = |entry: &Path| match fs::symlink_metadata(entry) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(io_error("inspect child data", entry, source)),
    };
    let current_exists = match child_in(path.parent().expect("child database directory"))? {
        Some(current) => exists(&current)?,
        None => false,
    };
    // Two databases can have the same child ID but different histories.
    let legacy = database.with_extension(kind.as_str());
    if let Some(child) = child_in(&legacy)?
        && (exists(&child)? || (!current_exists && exists(&sibling_cas_root(&child))?))
    {
        return Err(SessionDeleteError::InvalidLayout(format!(
            "Child {} has a matching database or CAS in the shared legacy directory {}. Keep the originals and verify which project owns the files before retrying.",
            id.as_str(),
            legacy.display()
        )));
    }
    Ok(())
}

fn child_cas_root(
    database: &Path,
    kind: DeleteChildKind,
    id: &SessionId,
) -> Result<PathBuf, SessionDeleteError> {
    Ok(sibling_cas_root(&child_database_path(database, kind, id)?))
}

fn sync_child_database_directory(database_path: &Path) -> io::Result<()> {
    let directory = database_path.parent().unwrap_or_else(|| Path::new("."));
    match fs::symlink_metadata(directory) {
        Ok(metadata) if metadata.file_type().is_dir() => File::open(directory)?.sync_all(),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "child database parent is not a real directory",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let Some(parent) = directory
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            else {
                return Ok(());
            };
            File::open(parent)?.sync_all()
        }
        Err(error) => Err(error),
    }
}

fn remove_child_sqlite_sidecars(database_path: &Path, verified_database: bool) -> io::Result<u64> {
    let mut removed = 0_u64;
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = database_path.as_os_str().to_os_string();
        sidecar.push(suffix);
        let sidecar = PathBuf::from(sidecar);
        match fs::symlink_metadata(&sidecar) {
            Ok(metadata) if verified_database && metadata.file_type().is_file() => {
                fs::remove_file(sidecar)?;
                removed += 1;
            }
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "Cannot verify the SQLite sidecar at {}. Preserve it separately before retrying.",
                        sidecar.display()
                    ),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(removed)
}

#[derive(Debug)]
struct ChildDatabaseEntry {
    kind: DeleteChildKind,
    path: PathBuf,
    id_from_name: Option<SessionId>,
    regular: bool,
}

#[derive(Default)]
struct ChildDirectoryFacts {
    unclassified_entries: u64,
    entries: Vec<ChildDatabaseEntry>,
}

/// Walk only the two immediate child roots. The main database's durable child
/// references and each database's persisted grant determine ownership; names
/// only locate a candidate for inspection.
fn inspect_child_roots(
    database: &Path,
    deferred_coding_children: &HashMap<SessionId, String>,
) -> Result<ChildDirectoryFacts, SessionDeleteError> {
    let mut facts = ChildDirectoryFacts::default();
    for kind in [DeleteChildKind::Research, DeleteChildKind::Coding] {
        let root = child_root(database, kind);
        let metadata = match fs::symlink_metadata(&root) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(source) => return Err(io_error("inspect child database directory", &root, source)),
        };
        if !metadata.file_type().is_dir() {
            return Err(SessionDeleteError::InvalidLayout(format!(
                "child database root is not a real directory: {}",
                root.display()
            )));
        }

        let entries = fs::read_dir(&root)
            .map_err(|source| io_error("read child database directory", &root, source))?;
        for entry in entries {
            let entry = entry
                .map_err(|source| io_error("read child database directory entry", &root, source))?;
            let name = entry.file_name();
            let Some(name_text) = name.to_str() else {
                facts.unclassified_entries += 1;
                continue;
            };
            if !name_text.ends_with(".db") {
                if !known_child_sidecar(name_text) {
                    facts.unclassified_entries += 1;
                }
                continue;
            }
            let file_stem = name_text.strip_suffix(".db").unwrap_or_default();
            let candidate_id = format!("{}{file_stem}", child_id_prefix(kind));
            let id_from_name = canonical_child_id(kind, &candidate_id);
            if kind == DeleteChildKind::Coding
                && id_from_name
                    .as_ref()
                    .is_some_and(|id| deferred_coding_children.contains_key(id))
            {
                continue;
            }
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)
                .map_err(|source| io_error("inspect child database entry", &path, source))?;
            facts.entries.push(ChildDatabaseEntry {
                kind,
                path,
                id_from_name,
                regular: metadata.file_type().is_file(),
            });
        }
    }
    facts
        .entries
        .sort_by(|left, right| (left.kind, &left.path).cmp(&(right.kind, &right.path)));
    Ok(facts)
}

fn known_child_sidecar(name: &str) -> bool {
    name.ends_with(".db.owner.lock")
        || name.ends_with(".db-wal")
        || name.ends_with(".db-shm")
        || name.ends_with(".db-journal")
        || name.ends_with(".db.cas")
}

fn canonical_child_id(kind: DeleteChildKind, value: &str) -> Option<SessionId> {
    let suffix = value.strip_prefix(child_id_prefix(kind))?;
    let expected = match kind {
        DeleteChildKind::Research => 64,
        DeleteChildKind::Coding => 24,
    };
    if suffix.len() != expected
        || !suffix
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    SessionId::new(value.to_owned()).ok()
}

fn descriptor_parent(descriptor: &codepursuit_storage::SessionDescriptor) -> Option<SessionId> {
    let value: Value = serde_json::from_str(descriptor.configuration_snapshot()).ok()?;
    SessionId::new(value.get("parent_session_id")?.as_str()?.to_owned()).ok()
}

fn info_has_selected_grant(
    info: &DeleteChildDatabaseInfo,
    kind: DeleteChildKind,
    selected: &HashSet<SessionId>,
    referenced: &HashSet<(DeleteChildKind, SessionId)>,
    coding_roots: &[PendingCodingRootCandidate],
) -> bool {
    if info.roots.len() != 1 {
        return false;
    }
    let root = &info.roots[0];
    let Some(descriptor) = root.descriptor.as_ref() else {
        return false;
    };
    let Some(parent) = descriptor_parent(descriptor) else {
        return false;
    };
    selected.contains(&parent)
        && child_grant_matches(
            kind,
            &root.session_id,
            &parent,
            descriptor,
            referenced.contains(&(kind, root.session_id.clone())),
            coding_root_spec(coding_roots, &parent, &root.session_id),
        )
}

fn coding_root_spec<'a>(
    roots: &'a [PendingCodingRootCandidate],
    parent: &SessionId,
    child: &SessionId,
) -> Option<&'a BackgroundCodingRootSpec> {
    roots
        .iter()
        .find(|candidate| {
            candidate.parent_session_id == *parent
                && candidate.root.spec.child_session_id == child.as_str()
        })
        .map(|candidate| &candidate.root.spec)
}

fn lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push(char::from(HEX[usize::from(byte >> 4)]));
        text.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    text
}

/// Validate only the durable identity grant needed to classify the external
/// database. The full descriptor remains private and is never reported.
fn child_grant_matches(
    kind: DeleteChildKind,
    child_id: &SessionId,
    parent_id: &SessionId,
    descriptor: &codepursuit_storage::SessionDescriptor,
    has_parent_reference: bool,
    coding_root: Option<&BackgroundCodingRootSpec>,
) -> bool {
    if canonical_child_id(kind, child_id.as_str()) != Some(child_id.clone()) {
        return false;
    }
    let Ok(value) = serde_json::from_str::<Value>(descriptor.configuration_snapshot()) else {
        return false;
    };
    if value.get("parent_session_id").and_then(Value::as_str) != Some(parent_id.as_str()) {
        return false;
    }
    match kind {
        DeleteChildKind::Coding => match coding_root {
            Some(root) => {
                validate_isolated_coding_grant(child_id, parent_id, descriptor, root).is_ok()
            }
            None => validate_coding_child_grant(child_id, parent_id, descriptor).is_ok(),
        },
        DeleteChildKind::Research => {
            let parent_intent = value.get("parent_intent").and_then(Value::as_str);
            if parent_intent == Some("local-review") {
                // Direct reviews persist the authoritative child ID in their
                // parent ReviewStarted barrier; the descriptor carries no
                // review task from which to recompute the hash.
                has_parent_reference
                    && value
                        .get("parent_review_turn_id")
                        .and_then(Value::as_str)
                        .is_some()
                    && value
                        .get("grant")
                        .and_then(|grant| grant.get("origin"))
                        .and_then(Value::as_str)
                        == Some("direct_local_review")
            } else {
                let Some(attempt) = value.get("parent_attempt_id").and_then(Value::as_str) else {
                    return false;
                };
                let Some(intent) = parent_intent else {
                    return false;
                };
                if codepursuit_core::IntentDigest::new(intent.to_owned()).is_err() {
                    return false;
                }
                let Ok(identity_bytes) = serde_json::to_vec(&(parent_id.as_str(), attempt, intent))
                else {
                    return false;
                };
                child_id.as_str()
                    == format!("research-{}", lower_hex(&Sha256::digest(identity_bytes)))
                    && intent.starts_with("sha256:")
            }
        }
    }
}

// Check under both owner locks while the parent still exists. Physical
// cleanup and retries use the child database identity saved at commit.
fn check_child_workspace(
    database: &Path,
    parent: &SessionId,
    path: &Path,
    child: &SessionId,
    isolated: Option<&BackgroundCodingRootSpec>,
) -> Result<(), SessionDeleteError> {
    let storage = |error: SqliteJournalError| SessionDeleteError::Storage(error.to_string());
    let bindings =
        SqliteRuntimeJournal::read_session_workspace_bindings(path, child).map_err(storage)?;
    if !crate::child_data::workspace_matches(database, parent, isolated, &bindings)
        .map_err(storage)?
    {
        return Err(SessionDeleteError::InvalidLayout(format!(
            "Cannot verify the workspace binding of child {} against Session {}. Keep the child database and verify which project owns it before retrying.",
            child.as_str(),
            parent.as_str()
        )));
    }
    Ok(())
}

type ChildRefKey = (DeleteChildKind, SessionId, SessionId);

struct ResolvedChildren {
    children: Vec<DeleteChildRef>,
    _locks: Vec<std::sync::Arc<SessionOwnerLock>>,
    locked_ids: HashSet<(DeleteChildKind, SessionId)>,
    selected_ids: HashSet<(DeleteChildKind, SessionId)>,
    surviving_ids: HashSet<(DeleteChildKind, SessionId)>,
    unclassified_entries: u64,
    deferred_coding_reasons: HashMap<SessionId, String>,
}

fn descriptor_for_root<'a>(
    info: &'a DeleteChildDatabaseInfo,
    expected_id: &SessionId,
) -> Option<&'a codepursuit_storage::SessionDescriptor> {
    let mut roots = info.roots.iter();
    let root = roots.next()?;
    if root.session_id != *expected_id || roots.next().is_some() {
        return None;
    }
    root.descriptor.as_ref()
}

fn scope_ref_key(reference: &DeleteChildReference) -> ChildRefKey {
    (
        reference.kind,
        reference.child_session_id.clone(),
        reference.parent_session_id.clone(),
    )
}

fn child_path_key(kind: DeleteChildKind, id: &SessionId) -> (DeleteChildKind, SessionId) {
    (kind, id.clone())
}

fn absent_child_ref(kind: DeleteChildKind, id: &SessionId, parent: &SessionId) -> DeleteChildRef {
    DeleteChildRef {
        parent_session_id: parent.clone(),
        kind,
        id: id.clone(),
        expected_scope: "absent-v1".to_owned(),
        unresolved: Vec::new(),
        database_id: None,
        cas_store_id: None,
        cas_candidates: Vec::new(),
    }
}

fn retained_reference_ref(reference: &DeleteChildReference) -> DeleteChildRef {
    retained_reference_ref_parts(
        reference.kind,
        &reference.child_session_id,
        &reference.parent_session_id,
    )
}

fn retained_reference_ref_parts(
    kind: DeleteChildKind,
    id: &SessionId,
    parent: &SessionId,
) -> DeleteChildRef {
    DeleteChildRef {
        parent_session_id: parent.clone(),
        kind,
        id: id.clone(),
        expected_scope: "retained-reference-v1".to_owned(),
        unresolved: Vec::new(),
        database_id: None,
        cas_store_id: None,
        cas_candidates: Vec::new(),
    }
}

fn resolve_children(
    database: &Path,
    scope: &SessionDeleteScope,
) -> Result<ResolvedChildren, SessionDeleteError> {
    let selected_sessions = scope
        .selected_sessions
        .iter()
        .map(|summary| summary.session_id.clone())
        .collect::<HashSet<_>>();
    let selected_main_refs = scope
        .selected_child_refs
        .iter()
        .map(scope_ref_key)
        .collect::<HashSet<_>>();
    let selected_reference_ids = scope
        .selected_child_refs
        .iter()
        .map(|reference| (reference.kind, reference.child_session_id.clone()))
        .collect::<HashSet<_>>();
    let surviving_reference_ids = scope
        .surviving_child_refs
        .iter()
        .map(|reference| (reference.kind, reference.child_session_id.clone()))
        .collect::<HashSet<_>>();
    let mut deferred_coding_children = HashMap::new();
    for root in &scope.coding_roots {
        if let Some(reason) = coding_root_cleanup_blocker(database, root) {
            let child = SessionId::new(root.root.spec.child_session_id.clone())
                .map_err(|error| SessionDeleteError::InvalidLayout(error.to_string()))?;
            deferred_coding_children.insert(child, reason);
        }
    }
    let mut facts = inspect_child_roots(database, &deferred_coding_children)?;
    let mut target_grants = HashMap::<ChildRefKey, PathBuf>::new();
    let mut retained_grants = HashSet::<ChildRefKey>::new();
    let mut outside_grant_ids = HashSet::<(DeleteChildKind, SessionId)>::new();
    let mut blocked = Vec::new();

    for entry in &facts.entries {
        if !entry.regular {
            if entry
                .id_from_name
                .as_ref()
                .is_some_and(|id| selected_reference_ids.contains(&(entry.kind, id.clone())))
            {
                blocked.push(format!(
                    "selected child database {} is not a regular file",
                    entry.id_from_name.as_ref().unwrap().as_str()
                ));
            } else {
                facts.unclassified_entries += 1;
            }
            continue;
        }
        let info =
            match SqliteRuntimeJournal::inspect_delete_child_database(&entry.path) {
                Ok(info) => info,
                Err(_) => {
                    if entry.id_from_name.as_ref().is_some_and(|id| {
                        selected_reference_ids.contains(&(entry.kind, id.clone()))
                    }) {
                        blocked.push(format!(
                            "selected child database {} has unreadable ownership metadata",
                            entry.id_from_name.as_ref().unwrap().as_str()
                        ));
                    } else {
                        facts.unclassified_entries += 1;
                    }
                    continue;
                }
            };
        let Some(named_id) = entry.id_from_name.as_ref() else {
            let target_owned = info_has_selected_grant(
                &info,
                entry.kind,
                &selected_sessions,
                &selected_reference_ids,
                &scope.coding_roots,
            );
            if target_owned {
                blocked
                    .push("a target-owned child database has a noncanonical filename".to_owned());
            } else {
                facts.unclassified_entries += 1;
            }
            continue;
        };
        let Some(root) = info.roots.first() else {
            if selected_reference_ids.contains(&(entry.kind, named_id.clone()))
                || info_has_selected_grant(
                    &info,
                    entry.kind,
                    &selected_sessions,
                    &selected_reference_ids,
                    &scope.coding_roots,
                )
            {
                blocked.push(format!(
                    "selected child database {} has no root Session",
                    named_id.as_str()
                ));
            } else {
                facts.unclassified_entries += 1;
            }
            continue;
        };
        let Some(descriptor) = root.descriptor.as_ref() else {
            let target_owned = info_has_selected_grant(
                &info,
                entry.kind,
                &selected_sessions,
                &selected_reference_ids,
                &scope.coding_roots,
            );
            if target_owned
                || selected_reference_ids.contains(&(entry.kind, named_id.clone()))
                || selected_reference_ids.contains(&(entry.kind, root.session_id.clone()))
            {
                blocked.push(format!(
                    "selected child database {} has no readable parent grant",
                    named_id.as_str()
                ));
            } else {
                facts.unclassified_entries += 1;
            }
            continue;
        };
        let Some(parent_id) = descriptor_parent(descriptor) else {
            if selected_reference_ids.contains(&(entry.kind, named_id.clone()))
                || selected_reference_ids.contains(&(entry.kind, root.session_id.clone()))
            {
                blocked.push(format!(
                    "selected child database {} has no readable parent grant",
                    named_id.as_str()
                ));
            } else {
                facts.unclassified_entries += 1;
            }
            continue;
        };

        let referenced = selected_reference_ids.contains(&(entry.kind, named_id.clone()))
            || selected_reference_ids.contains(&(entry.kind, root.session_id.clone()))
            || surviving_reference_ids.contains(&(entry.kind, named_id.clone()))
            || surviving_reference_ids.contains(&(entry.kind, root.session_id.clone()));
        if root.session_id != *named_id || info.roots.len() != 1 {
            if info_has_selected_grant(
                &info,
                entry.kind,
                &selected_sessions,
                &selected_reference_ids,
                &scope.coding_roots,
            ) || selected_reference_ids.contains(&(entry.kind, named_id.clone()))
                || selected_reference_ids.contains(&(entry.kind, root.session_id.clone()))
            {
                blocked.push(format!(
                    "selected child database {} has an inconsistent root Session or filename",
                    named_id.as_str()
                ));
            } else {
                facts.unclassified_entries += 1;
            }
            continue;
        }
        let grant_matches = child_grant_matches(
            entry.kind,
            named_id,
            &parent_id,
            descriptor,
            referenced,
            coding_root_spec(&scope.coding_roots, &parent_id, named_id),
        );
        if !grant_matches {
            if selected_reference_ids.contains(&(entry.kind, named_id.clone())) {
                blocked.push(format!(
                    "selected child database {} has an inconsistent parent grant",
                    named_id.as_str()
                ));
            } else {
                facts.unclassified_entries += 1;
            }
            continue;
        }

        let key = (entry.kind, named_id.clone(), parent_id.clone());
        if selected_sessions.contains(&parent_id) {
            if surviving_reference_ids.contains(&(entry.kind, named_id.clone())) {
                retained_grants.insert(key);
            } else {
                target_grants.insert(key, entry.path.clone());
            }
        } else if referenced {
            outside_grant_ids.insert((entry.kind, named_id.clone()));
        } else {
            facts.unclassified_entries += 1;
        }
    }

    if !blocked.is_empty() {
        return Err(SessionDeleteError::InvalidLayout(blocked.join("; ")));
    }

    let mut selected_keys = selected_main_refs.clone();
    selected_keys.extend(target_grants.keys().cloned());
    selected_keys.extend(retained_grants);
    let mut selected_ids = HashSet::new();
    for (kind, id, _) in &selected_keys {
        selected_ids.insert((*kind, id.clone()));
    }
    let mut surviving_ids = scope
        .surviving_child_refs
        .iter()
        .map(|reference| child_path_key(reference.kind, &reference.child_session_id))
        .collect::<HashSet<_>>();
    surviving_ids.extend(outside_grant_ids);
    surviving_ids.extend(
        deferred_coding_children
            .keys()
            .cloned()
            .map(|child| (DeleteChildKind::Coding, child)),
    );

    let mut exclusive_grants = target_grants
        .iter()
        .filter(|((kind, id, _), _)| !surviving_ids.contains(&child_path_key(*kind, id)))
        .map(|(key, path)| (key.clone(), path.clone()))
        .collect::<Vec<_>>();
    exclusive_grants.sort_by(|left, right| left.1.cmp(&right.1));
    let locked_ids = exclusive_grants
        .iter()
        .map(|((kind, id, _), _)| (*kind, id.clone()))
        .collect::<HashSet<_>>();

    let mut locks = Vec::with_capacity(exclusive_grants.len());
    for (_, path) in &exclusive_grants {
        locks.push(acquire_owner_lock(path).map_err(|error| match error {
            SessionRuntimeError::OwnerBusy { .. } => SessionDeleteError::OwnerBusy,
            other => SessionDeleteError::Owner(other.to_string()),
        })?);
    }

    let mut children = HashMap::<ChildRefKey, DeleteChildRef>::new();
    for reference in &scope.selected_child_refs {
        check_legacy_child(database, reference.kind, &reference.child_session_id)?;
        let key = scope_ref_key(reference);
        if reference.kind == DeleteChildKind::Coding
            && deferred_coding_children.contains_key(&reference.child_session_id)
        {
            children.insert(key, retained_reference_ref(reference));
            continue;
        }
        let path = child_database_path(database, reference.kind, &reference.child_session_id)?;
        let absent = match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_file() => false,
            Ok(_) => {
                return Err(SessionDeleteError::InvalidLayout(format!(
                    "selected child database {} is not a regular file",
                    reference.child_session_id.as_str()
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => true,
            Err(source) => return Err(io_error("inspect selected child database", &path, source)),
        };
        children.insert(
            key,
            if absent {
                absent_child_ref(
                    reference.kind,
                    &reference.child_session_id,
                    &reference.parent_session_id,
                )
            } else {
                retained_reference_ref(reference)
            },
        );
    }
    for reference in &scope.surviving_child_refs {
        children
            .entry(scope_ref_key(reference))
            .or_insert_with(|| retained_reference_ref(reference));
    }
    for (kind, id, parent) in &selected_keys {
        children
            .entry((*kind, id.clone(), parent.clone()))
            .or_insert_with(|| retained_reference_ref_parts(*kind, id, parent));
    }

    for (key, path) in exclusive_grants {
        let (kind, id, parent) = key.clone();
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_file() => {}
            Ok(_) => {
                return Err(SessionDeleteError::InvalidLayout(format!(
                    "selected child database {} is not a regular file",
                    id.as_str()
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                children.insert(key, absent_child_ref(kind, &id, &parent));
                continue;
            }
            Err(source) => return Err(io_error("inspect selected child database", &path, source)),
        }
        let info = SqliteRuntimeJournal::inspect_delete_child_database(&path)
            .map_err(|error| SessionDeleteError::Storage(error.to_string()))?;
        let descriptor = descriptor_for_root(&info, &id).ok_or_else(|| {
            SessionDeleteError::InvalidLayout(format!(
                "selected child database {} has an inconsistent root Session",
                id.as_str()
            ))
        })?;
        let isolated = coding_root_spec(&scope.coding_roots, &parent, &id);
        if !child_grant_matches(kind, &id, &parent, descriptor, true, isolated) {
            return Err(SessionDeleteError::InvalidLayout(format!(
                "selected child database {} has an inconsistent parent grant",
                id.as_str()
            )));
        }
        check_child_workspace(database, &parent, &path, &id, isolated)?;
        let child_scope = SqliteRuntimeJournal::delete_child_scope(&path, kind, &id, &parent)
            .map_err(|error| match error {
                SqliteJournalError::SessionDeletePending => SessionDeleteError::InvalidLayout(
                    format!(
                        "child database {} has pending cleanup; first use a config pointing to that child database with `codepursuit sessions delete --config <child-config.json> --retry`, then retry the parent deletion",
                        id.as_str()
                    ),
                ),
                error => SessionDeleteError::Storage(error.to_string()),
            })?;
        children.insert(key, child_scope);
    }

    Ok(ResolvedChildren {
        children: children.into_values().collect(),
        _locks: locks,
        locked_ids,
        selected_ids,
        surviving_ids,
        unclassified_entries: facts.unclassified_entries,
        deferred_coding_reasons: deferred_coding_children,
    })
}

fn unresolved_name(kind: DeleteUnresolvedKind) -> &'static str {
    match kind {
        DeleteUnresolvedKind::ActiveTurn => "active_turn",
        DeleteUnresolvedKind::RecoveryRequired => "recovery_required",
        DeleteUnresolvedKind::UnknownOutcome => "unknown_outcome",
        DeleteUnresolvedKind::UnsettledMutation => "unsettled_mutation",
        DeleteUnresolvedKind::PendingGoalRequest => "pending_goal_request",
        DeleteUnresolvedKind::BackgroundResearch => "background_research",
        DeleteUnresolvedKind::BackgroundProcess => "background_process",
        DeleteUnresolvedKind::BackgroundCoding => "background_coding",
    }
}

fn aggregate_unresolved(summaries: &[DeleteUnresolvedSummary]) -> BTreeMap<String, u64> {
    let mut counts = BTreeMap::new();
    for summary in summaries {
        let name = unresolved_name(summary.kind).to_owned();
        let count = counts.entry(name).or_insert(0_u64);
        *count += summary.count;
    }
    counts
}

fn coding_result_blockers(
    database: &Path,
    scope: &SessionDeleteScope,
    exclusive_children: &[String],
) -> Vec<String> {
    let mut blockers = Vec::new();
    for roots in scope
        .coding_roots
        .chunk_by(|a, b| a.parent_session_id == b.parent_session_id)
    {
        let parent = &roots[0].parent_session_id;
        let mut journal = None;
        for candidate in roots {
            let child = &candidate.root.spec.child_session_id;
            if exclusive_children.binary_search(child).is_err() {
                continue;
            }
            let summary = match release_preview(database, &candidate.root) {
                Ok(None) => continue,
                Ok(Some(preview)) => preview.summary,
                Err(error) => {
                    blockers.push(coding_root_blocker(
                        candidate,
                        &format!("could not inspect files before deletion: {error}"),
                    ));
                    continue;
                }
            };
            // A continuation may have been cancelled before its child turn started.
            let latest = journal
                .get_or_insert_with(|| {
                    SqliteRuntimeJournal::open_read_only(database, parent.clone())
                })
                .as_ref()
                .map_err(ToString::to_string)
                .and_then(|journal| {
                    journal
                        .latest_background_coding_task(child)
                        .map_err(|error| error.to_string())
                });
            let action = match latest {
                Ok(Some(task)) => format!(
                    "Save and verify the files first. In the parent Session, run /tasks release {} for the latest task, then preview deletion again.",
                    task.spec.task_id
                ),
                Ok(None) => "No task owns this workspace.".to_owned(),
                Err(error) => format!("Could not identify the latest task: {error}"),
            };
            blockers.push(format!(
                "Session {}, coding child {child}: {action} {summary}",
                parent.as_str()
            ));
        }
    }
    blockers
}

fn report_for_preview(
    database: &Path,
    preview: &StoragePreview,
    session_id: &SessionId,
    configured_session: &SessionId,
    children: &ResolvedChildren,
    status: SessionDeleteStatus,
) -> SessionDeleteReport {
    let mut report = SessionDeleteReport::empty(status);
    report.selected_session_id = Some(session_id.as_str().to_owned());
    report.selected_session_ids = preview
        .scope
        .selected_sessions
        .iter()
        .map(|summary| summary.session_id.as_str().to_owned())
        .collect();
    report.configured_default_deleted = report
        .selected_session_ids
        .iter()
        .any(|selected| selected == configured_session.as_str());
    report.counts = preview.scope.record_counts.clone();
    if !preview.scope.coding_roots.is_empty() {
        report.message = Some(
            preview
                .scope
                .coding_roots
                .iter()
                .map(|candidate| {
                    let reason = SessionId::new(candidate.root.spec.child_session_id.clone())
                        .ok()
                        .and_then(|child| children.deferred_coding_reasons.get(&child))
                        .map(|reason| format!("; retained: {reason}"))
                        .unwrap_or_default();
                    format!(
                        "coding workspace {} in {} (phase {}, lifetime {}){reason}",
                        candidate.root.spec.child_session_id,
                        candidate.root.spec.owner_container_path,
                        candidate.root.setup_phase.as_str(),
                        candidate.root.lifetime.as_str()
                    )
                })
                .collect::<Vec<_>>()
                .join("; "),
        );
    }
    report.counts.insert(
        "selected_sessions".to_owned(),
        report.selected_session_ids.len() as u64,
    );
    report.counts.insert(
        "unclassified_child_entries".to_owned(),
        children.unclassified_entries,
    );
    let exclusive = children
        .selected_ids
        .difference(&children.surviving_ids)
        .cloned()
        .collect::<HashSet<_>>();
    for (kind, id) in &exclusive {
        match kind {
            DeleteChildKind::Research => report.child_research_ids.push(id.as_str().to_owned()),
            DeleteChildKind::Coding => report.child_coding_ids.push(id.as_str().to_owned()),
        }
    }
    report.child_research_ids.sort();
    report.child_coding_ids.sort();
    report.blockers = coding_result_blockers(database, &preview.scope, &report.child_coding_ids);
    report.counts.insert(
        "exclusive_research_databases".to_owned(),
        report.child_research_ids.len() as u64,
    );
    report.counts.insert(
        "exclusive_coding_databases".to_owned(),
        report.child_coding_ids.len() as u64,
    );
    report.cas_candidates = preview.scope.reclaimable_blobs.len() as u64
        + preview
            .children
            .iter()
            .filter(|child| exclusive.contains(&(child.kind, child.id.clone())))
            .map(|child| child.cas_candidates.len() as u64)
            .sum::<u64>();
    report.cas_candidate_bytes = preview.reclaimable_bytes;
    report.unresolved_counts = aggregate_unresolved(&preview.unresolved);
    report.scope_token = Some(preview.scope_token.clone());
    report
}

fn empty_blocked(
    session_id: Option<&SessionId>,
    blocker: impl Into<String>,
) -> SessionDeleteReport {
    let mut report = SessionDeleteReport::empty(SessionDeleteStatus::Blocked);
    report.selected_session_id = session_id.map(|id| id.as_str().to_owned());
    report.configured_default_deleted = false;
    report.blockers.push(blocker.into());
    report
}

// The storage-side API is intentionally used here instead of reopening a
// Product: maintenance must not resolve Workspace, credentials, or Provider.
pub fn delete_sessions(
    config_path: &Path,
    request: SessionDeleteRequest,
) -> Result<SessionDeleteReport, SessionDeleteError> {
    let cwd = current_directory()?;
    let config_path = absolute_path(config_path, &cwd);
    let config = load_product_config(&config_path)
        .map_err(|error: ConfigFileError| SessionDeleteError::Config(error.to_string()))?;
    let database = absolute_path(config.database_path(), &cwd);
    require_regular_file(&database)?;
    let requested_session = match &request {
        SessionDeleteRequest::Preview { session_id }
        | SessionDeleteRequest::Apply { session_id, .. } => Some(session_id),
        SessionDeleteRequest::Retry => None,
    };
    let _main_lock = match acquire_owner_lock(&database) {
        Ok(lock) => lock,
        Err(SessionRuntimeError::OwnerBusy { .. }) => {
            return Ok(empty_blocked(
                requested_session,
                "the main Session database is busy",
            ));
        }
        Err(error) => return Err(SessionDeleteError::Owner(error.to_string())),
    };

    match request {
        SessionDeleteRequest::Retry => retry_pending(&database, config.session_id()),
        SessionDeleteRequest::Preview { session_id } => {
            preview(&database, config.session_id(), session_id)
        }
        SessionDeleteRequest::Apply {
            session_id,
            confirm_scope,
            discard_unresolved,
        } => apply(
            &database,
            config.session_id(),
            session_id,
            &confirm_scope,
            discard_unresolved,
        ),
    }
}

fn preview(
    database: &Path,
    configured_session: &SessionId,
    session_id: SessionId,
) -> Result<SessionDeleteReport, SessionDeleteError> {
    if let Some(pending) = SqliteRuntimeJournal::pending_session_delete(database)
        .map_err(|error| SessionDeleteError::Storage(error.to_string()))?
    {
        return Ok(report_for_pending(&pending, configured_session));
    }
    match current_preview(database, &session_id) {
        Ok((preview, children)) => Ok(report_for_preview(
            database,
            &preview,
            &session_id,
            configured_session,
            &children,
            SessionDeleteStatus::Preview,
        )),
        Err(SessionDeleteError::OwnerBusy) => Ok(empty_blocked(
            Some(&session_id),
            "a child Session database is busy",
        )),
        Err(SessionDeleteError::InvalidLayout(message)) => {
            Ok(empty_blocked(Some(&session_id), message))
        }
        Err(error) => Err(error),
    }
}

fn apply(
    database: &Path,
    configured_session: &SessionId,
    session_id: SessionId,
    confirm_scope: &str,
    discard_unresolved: bool,
) -> Result<SessionDeleteReport, SessionDeleteError> {
    if let Some(pending) = SqliteRuntimeJournal::pending_session_delete(database)
        .map_err(|error| SessionDeleteError::Storage(error.to_string()))?
    {
        return Ok(report_for_pending(&pending, configured_session));
    }
    let (preview, children) = match current_preview(database, &session_id) {
        Ok(plan) => plan,
        Err(SessionDeleteError::OwnerBusy) => {
            return Ok(empty_blocked(
                Some(&session_id),
                "a child Session database is busy",
            ));
        }
        Err(SessionDeleteError::InvalidLayout(message)) => {
            return Ok(empty_blocked(Some(&session_id), message));
        }
        Err(error) => return Err(error),
    };
    let mut report = report_for_preview(
        database,
        &preview,
        &session_id,
        configured_session,
        &children,
        SessionDeleteStatus::Blocked,
    );
    // A deletion token covers database records. It cannot authorize discarding child files.
    if !report.blockers.is_empty() {
        return Ok(report);
    }
    if preview.scope_token != confirm_scope {
        report
            .blockers
            .push("the confirmation token is stale".to_owned());
        report.message = Some("review the current scope and confirm its fresh token".to_owned());
        return Ok(report);
    }
    if !discard_unresolved && !preview.unresolved.is_empty() {
        report.blockers.push(
            "the selected scope contains unresolved history; explicit discard consent is required"
                .to_owned(),
        );
        report.message = Some(
            "reapply with --discard-unresolved and this exact scope token to discard the listed recovery history"
                .to_owned(),
        );
        return Ok(report);
    }

    let pending = match SqliteRuntimeJournal::apply_session_delete(
        database,
        &session_id,
        &children.children,
        confirm_scope,
        discard_unresolved,
    ) {
        Ok(pending) => pending,
        Err(SqliteJournalError::SessionDeleteScopeStale) => {
            drop(children);
            return fresh_blocked_plan(
                database,
                configured_session,
                &session_id,
                "the selected scope changed while deletion was being confirmed",
            );
        }
        Err(SqliteJournalError::SessionDeleteHasUnresolvedWork { .. }) => {
            drop(children);
            return fresh_blocked_plan(
                database,
                configured_session,
                &session_id,
                "the selected scope gained unresolved history before deletion",
            );
        }
        Err(SqliteJournalError::SessionDeleteCommitOutcomeUnknown {
            operation_id,
            detail,
        }) => {
            let Some(pending) = SqliteRuntimeJournal::pending_session_delete(database)
                .map_err(|error| SessionDeleteError::Storage(error.to_string()))?
                .filter(|pending| pending.operation_id == operation_id)
            else {
                return Err(SessionDeleteError::Storage(format!(
                    "deletion commit outcome is unknown for operation {operation_id}: {detail}"
                )));
            };
            report.message = Some(format!(
                "logical deletion committed; physical cleanup will continue ({detail})"
            ));
            let final_report = complete_cleanup(
                database,
                configured_session,
                pending,
                report,
                &children.locked_ids,
                None,
                &HashSet::new(),
            );
            drop(children);
            return Ok(final_report);
        }
        Err(error) => return Err(SessionDeleteError::Storage(error.to_string())),
    };
    report.status = SessionDeleteStatus::CleanupPending;
    report.selected_session_ids = pending
        .deleted_sessions
        .iter()
        .map(|id| id.as_str().to_owned())
        .collect();
    report.pending_operation_id = Some(pending.operation_id.clone());
    let final_report = complete_cleanup(
        database,
        configured_session,
        pending,
        report,
        &children.locked_ids,
        None,
        &HashSet::new(),
    );
    drop(children);
    Ok(final_report)
}

fn current_preview(
    database: &Path,
    session_id: &SessionId,
) -> Result<(StoragePreview, ResolvedChildren), SessionDeleteError> {
    let scope = SqliteRuntimeJournal::delete_scope(database, session_id)
        .map_err(|error| SessionDeleteError::Storage(error.to_string()))?;
    let children = resolve_children(database, &scope)?;
    let preview = SqliteRuntimeJournal::preview_session_delete(scope, &children.children)
        .map_err(|error| SessionDeleteError::Storage(error.to_string()))?;
    Ok((preview, children))
}

fn fresh_blocked_plan(
    database: &Path,
    configured_session: &SessionId,
    session_id: &SessionId,
    reason: &str,
) -> Result<SessionDeleteReport, SessionDeleteError> {
    let mut report = match current_preview(database, session_id) {
        Ok((preview, children)) => report_for_preview(
            database,
            &preview,
            session_id,
            configured_session,
            &children,
            SessionDeleteStatus::Blocked,
        ),
        Err(SessionDeleteError::OwnerBusy) => empty_blocked(
            Some(session_id),
            "a child Session database is busy while refreshing the scope",
        ),
        Err(SessionDeleteError::InvalidLayout(message)) => empty_blocked(Some(session_id), message),
        Err(error) => return Err(error),
    };
    if report.blockers.is_empty() {
        report.message = Some("review the current scope and confirm its fresh token".to_owned());
    }
    report.blockers.push(reason.to_owned());
    Ok(report)
}

fn report_for_pending(
    pending: &PendingSessionDelete,
    configured_session: &SessionId,
) -> SessionDeleteReport {
    let mut report = SessionDeleteReport::empty(SessionDeleteStatus::CleanupPending);
    report.selected_session_ids = pending
        .deleted_sessions
        .iter()
        .map(|id| id.as_str().to_owned())
        .collect();
    report.configured_default_deleted = pending
        .deleted_sessions
        .iter()
        .any(|id| id == configured_session);
    report.pending_operation_id = Some(pending.operation_id.clone());
    report.cas_candidates = pending.cas_candidates.len() as u64
        + pending
            .child_candidates
            .iter()
            .map(|child| child.cas_candidates.len() as u64)
            .sum::<u64>();
    report.cas_candidate_bytes = pending
        .cas_candidates
        .iter()
        .chain(
            pending
                .child_candidates
                .iter()
                .flat_map(|child| child.cas_candidates.iter()),
        )
        .map(|candidate| candidate.size_bytes)
        .sum::<u64>();
    for child in &pending.child_candidates {
        match child.kind {
            DeleteChildKind::Research => {
                report.child_research_ids.push(child.id.as_str().to_owned())
            }
            DeleteChildKind::Coding => report.child_coding_ids.push(child.id.as_str().to_owned()),
        }
    }
    for root in &pending.coding_roots {
        if let Some(reason) = &root.retained_reason {
            report.blockers.push(coding_root_blocker(root, reason));
        }
    }
    for child in &pending.child_candidates {
        if let Some(root) = &child.coding_root
            && !pending.coding_roots.iter().any(|pending_root| {
                pending_root.parent_session_id == root.parent_session_id
                    && pending_root.root.spec.child_session_id == root.root.spec.child_session_id
            })
            && let Some(reason) = &root.retained_reason
        {
            report.blockers.push(coding_root_blocker(root, reason));
        }
    }
    report.message =
        Some("a previous logical deletion still has physical cleanup pending".to_owned());
    report
}

fn coding_root_blocker(candidate: &PendingCodingRootCandidate, reason: &str) -> String {
    format!(
        "coding workspace {} in {} (phase {}): {reason}",
        candidate.root.spec.child_session_id,
        candidate.root.spec.owner_container_path,
        candidate.root.setup_phase.as_str()
    )
}

fn retain_coding_root(
    database: &Path,
    pending: &mut PendingSessionDelete,
    report: &mut SessionDeleteReport,
    candidate: &PendingCodingRootCandidate,
    reason: &str,
) {
    report.blockers.push(coding_root_blocker(candidate, reason));
    match SqliteRuntimeJournal::retain_pending_coding_root(
        database,
        &pending.operation_id,
        &candidate.parent_session_id,
        &candidate.root.spec.child_session_id,
        reason,
    ) {
        Ok(updated) => {
            report.cleanup_retained_count += 1;
            *pending = updated;
        }
        Err(error) => report.blockers.push(format!(
            "could not persist the retained coding workspace reason: {error}"
        )),
    }
}

fn coding_root_unsettled_reason(candidate: &PendingCodingRootCandidate) -> Option<String> {
    if candidate.has_unsettled_task {
        return Some(candidate.retained_reason.clone().unwrap_or_else(|| {
            "the original coding task is unsettled and its worker stop is unconfirmed".to_owned()
        }));
    }
    if candidate.root.lifetime == BackgroundCodingRootLifetime::OutcomeUnknown {
        return Some(
            "coding workspace outcome is unknown; worker and file effects require resolution"
                .to_owned(),
        );
    }
    if candidate.root.lifetime == BackgroundCodingRootLifetime::Preparing {
        return Some("coding workspace is still preparing; worker stop is unconfirmed".to_owned());
    }
    None
}

fn coding_root_cleanup_blocker(
    database: &Path,
    candidate: &PendingCodingRootCandidate,
) -> Option<String> {
    if let Some(reason) = coding_root_unsettled_reason(candidate) {
        return Some(reason);
    }
    if candidate.root.lifetime == BackgroundCodingRootLifetime::Released {
        return None;
    }
    validate_coding_workspace_owner(database, &candidate.root.spec)
        .err()
        .map(|error| format!("workspace ownership cannot be verified: {error}"))
}

fn check_child_cleanup_scope(
    path: &Path,
    saved: &PendingChildCandidate,
    parent: &SessionId,
) -> Result<(), String> {
    let scope = SqliteRuntimeJournal::delete_child_scope(path, saved.kind, &saved.id, parent)
        .map_err(|error| format!("could not inspect child effects: {error}"))?;
    if saved.coding_root.is_some() {
        let unresolved = scope
            .unresolved
            .iter()
            .filter(|item| item.kind != DeleteUnresolvedKind::PendingGoalRequest)
            .map(|item| format!("{}={}", unresolved_name(item.kind), item.count))
            .collect::<Vec<_>>();
        if !unresolved.is_empty() {
            return Err(format!(
                "the child has unresolved effects or work: {}",
                unresolved.join(", ")
            ));
        }
    }
    if saved.cas_store_id.is_none() && scope.cas_store_id.is_some() {
        // A nested deletion may have finished and left only an empty store.
        // A new attachment can already be published before it enters a draft.
        let objects = sibling_cas_root(path).join("objects");
        if fs::read_dir(&objects)
            .and_then(|mut entries| entries.next().transpose())
            .map_err(|error| format!("Cannot inspect {}: {error}", objects.display()))?
            .is_some()
        {
            return Err(format!(
                "New content remains in {}. Keep the child database and check the new files before retrying.",
                objects.display()
            ));
        }
    }
    if saved.expected_scope != scope.expected_scope
        || (saved.cas_store_id.is_some() && saved.cas_store_id != scope.cas_store_id)
    {
        return Err(format!(
            "Child database {} no longer matches the deletion preview. Keep a separate copy of the new work and restore the confirmed child state before retrying.",
            saved.id.as_str()
        ));
    }
    Ok(())
}

fn coding_child_cleanup_ready(
    database: &Path,
    pending: &PendingSessionDelete,
    candidate: &PendingCodingRootCandidate,
    locked_child_ids: &HashSet<(DeleteChildKind, SessionId)>,
) -> Result<(), String> {
    if let Some(reason) = coding_root_cleanup_blocker(database, candidate) {
        return Err(reason);
    }
    let child = SessionId::new(candidate.root.spec.child_session_id.clone())
        .map_err(|error| error.to_string())?;
    let path = child_database_path(database, DeleteChildKind::Coding, &child)
        .map_err(|error| error.to_string())?;
    let saved_child = pending
        .child_candidates
        .iter()
        .find(|saved| saved.kind == DeleteChildKind::Coding && saved.id == child);
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if candidate.root.lifetime != BackgroundCodingRootLifetime::Released
                && (candidate.root.setup_phase == BackgroundCodingSetupPhase::ChildBound
                    || saved_child.is_some_and(|saved| saved.database_id.is_some()))
            {
                return Err(
                    "the previously bound child database is missing; its effects cannot be checked"
                        .to_owned(),
                );
            }
            Ok(())
        }
        Err(error) => Err(format!("could not inspect the child database: {error}")),
        Ok(metadata) if !metadata.file_type().is_file() => {
            Err("the child database is not a regular file".to_owned())
        }
        Ok(_) => {
            if !locked_child_ids.contains(&(DeleteChildKind::Coding, child.clone())) {
                return Err("the child database owner lock is not held".to_owned());
            }
            let saved_child = saved_child
                .ok_or_else(|| "the child database has no saved deletion candidate".to_owned())?;
            if !saved_child.coding_root.as_ref().is_some_and(|saved| {
                saved.parent_session_id == candidate.parent_session_id
                    && saved.root.spec == candidate.root.spec
            }) {
                return Err("the saved child does not match the original coding root".to_owned());
            }
            let info = SqliteRuntimeJournal::inspect_delete_child_database(&path)
                .map_err(|error| format!("could not inspect the child database: {error}"))?;
            let descriptor = descriptor_for_root(&info, &child)
                .ok_or_else(|| "the child database root or descriptor changed".to_owned())?;
            if saved_child.database_id.as_deref() != Some(info.database_id.as_str())
                || !child_grant_matches(
                    DeleteChildKind::Coding,
                    &child,
                    &candidate.parent_session_id,
                    descriptor,
                    true,
                    Some(&candidate.root.spec),
                )
            {
                return Err(
                    "the child database identity or original coding grant changed".to_owned(),
                );
            }
            check_child_cleanup_scope(&path, saved_child, &candidate.parent_session_id)
        }
    }
}

fn retain_coding_root_for_child(
    database: &Path,
    pending: &mut PendingSessionDelete,
    report: &mut SessionDeleteReport,
    kind: DeleteChildKind,
    child: &SessionId,
    reason: &str,
) {
    if kind != DeleteChildKind::Coding {
        return;
    }
    if let Some(root) = pending
        .coding_roots
        .iter()
        .find(|root| root.root.spec.child_session_id == child.as_str())
        .cloned()
        .or_else(|| {
            pending
                .child_candidates
                .iter()
                .find(|candidate| candidate.kind == kind && candidate.id == *child)
                .and_then(|candidate| candidate.coding_root.clone())
        })
    {
        retain_coding_root(database, pending, report, &root, reason);
    }
}

fn retry_pending(
    database: &Path,
    configured_session: &SessionId,
) -> Result<SessionDeleteReport, SessionDeleteError> {
    let Some(mut pending) = SqliteRuntimeJournal::pending_session_delete(database)
        .map_err(|error| SessionDeleteError::Storage(error.to_string()))?
    else {
        return Ok(SessionDeleteReport::empty(SessionDeleteStatus::NoPending));
    };
    let mut report = report_for_pending(&pending, configured_session);
    for candidate in &pending.child_candidates {
        if candidate.database_id.is_some()
            && let Err(error) = check_legacy_child(database, candidate.kind, &candidate.id)
        {
            report.message = Some(format!("Cleanup remains pending. {error}"));
            return Ok(report);
        }
    }
    let references = match SqliteRuntimeJournal::current_child_references(database) {
        Ok(references) => references,
        Err(error) => {
            report.message = Some(format!(
                "could not verify surviving child references; cleanup remains pending: {error}"
            ));
            return Ok(report);
        }
    };
    let surviving = references
        .iter()
        .map(|reference| (reference.kind, reference.child_session_id.clone()))
        .collect::<HashSet<_>>();
    // Retry checks these roots again. A saved reason may describe files already moved to safety.
    report.blockers.clear();
    let mut candidate_paths = HashMap::<(DeleteChildKind, SessionId), PathBuf>::new();
    let mut preblocked_coding = HashSet::<SessionId>::new();
    for candidate in pending.child_candidates.clone() {
        if surviving.contains(&(candidate.kind, candidate.id.clone())) {
            continue;
        }
        if let Some(root) = &candidate.coding_root
            && let Some(reason) = coding_root_cleanup_blocker(database, root)
        {
            retain_coding_root(database, &mut pending, &mut report, root, &reason);
            preblocked_coding.insert(candidate.id.clone());
            continue;
        }
        let path = match child_database_path(database, candidate.kind, &candidate.id) {
            Ok(path) => path,
            Err(error) => {
                retain_coding_root_for_child(
                    database,
                    &mut pending,
                    &mut report,
                    candidate.kind,
                    &candidate.id,
                    &error.to_string(),
                );
                report.message = Some(format!("cleanup remains pending: {error}"));
                return Ok(report);
            }
        };
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_file() => {
                candidate_paths.insert((candidate.kind, candidate.id.clone()), path);
            }
            Ok(_) => {
                let reason = format!(
                    "child database {} is not a regular file",
                    candidate.id.as_str()
                );
                retain_coding_root_for_child(
                    database,
                    &mut pending,
                    &mut report,
                    candidate.kind,
                    &candidate.id,
                    &reason,
                );
                report.message = Some(format!(
                    "child database {} is not a regular file; cleanup remains pending",
                    candidate.id.as_str()
                ));
                return Ok(report);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                let reason = format!(
                    "could not inspect child database {}: {error}",
                    candidate.id.as_str()
                );
                retain_coding_root_for_child(
                    database,
                    &mut pending,
                    &mut report,
                    candidate.kind,
                    &candidate.id,
                    &reason,
                );
                report.message = Some(format!(
                    "could not inspect child database {}; cleanup remains pending: {error}",
                    candidate.id.as_str()
                ));
                return Ok(report);
            }
        }
    }
    let mut ordered_paths = candidate_paths.iter().collect::<Vec<_>>();
    ordered_paths.sort_by(|left, right| left.1.cmp(right.1));
    let mut locks = Vec::with_capacity(candidate_paths.len());
    for (key, path) in ordered_paths {
        match acquire_owner_lock(path) {
            Ok(lock) => locks.push(lock),
            Err(SessionRuntimeError::OwnerBusy { .. }) => {
                let reason = format!("child database {} owner is busy", key.1.as_str());
                retain_coding_root_for_child(
                    database,
                    &mut pending,
                    &mut report,
                    key.0,
                    &key.1,
                    &reason,
                );
                report.message = Some(format!(
                    "child database {} is busy; cleanup remains pending",
                    key.1.as_str()
                ));
                return Ok(report);
            }
            Err(error) => {
                let reason = format!("could not lock child database {}: {error}", key.1.as_str());
                retain_coding_root_for_child(
                    database,
                    &mut pending,
                    &mut report,
                    key.0,
                    &key.1,
                    &reason,
                );
                report.message = Some(format!(
                    "could not lock child database {}; cleanup remains pending: {error}",
                    key.1.as_str()
                ));
                return Ok(report);
            }
        }
    }
    let locked_ids = candidate_paths.keys().cloned().collect::<HashSet<_>>();
    let report = complete_cleanup(
        database,
        configured_session,
        pending,
        report,
        &locked_ids,
        Some(&references),
        &preblocked_coding,
    );
    drop(locks);
    Ok(report)
}

fn complete_cleanup(
    database: &Path,
    configured_session: &SessionId,
    mut pending: PendingSessionDelete,
    mut report: SessionDeleteReport,
    locked_child_ids: &HashSet<(DeleteChildKind, SessionId)>,
    known_child_references: Option<&[DeleteChildReference]>,
    preblocked_coding: &HashSet<SessionId>,
) -> SessionDeleteReport {
    report.status = SessionDeleteStatus::CleanupPending;
    report.selected_session_ids = pending
        .deleted_sessions
        .iter()
        .map(|id| id.as_str().to_owned())
        .collect();
    report.configured_default_deleted = pending
        .deleted_sessions
        .iter()
        .any(|id| id == configured_session);
    report.pending_operation_id = Some(pending.operation_id.clone());

    let references = match known_child_references {
        Some(references) => Ok(references.to_vec()),
        None => SqliteRuntimeJournal::current_child_references(database),
    };
    match references {
        Ok(references) => {
            let surviving = references
                .iter()
                .map(|reference| (reference.kind, reference.child_session_id.clone()))
                .collect::<HashSet<_>>();
            let mut blocked_coding = preblocked_coding.clone();
            let mut verified_coding = HashSet::<SessionId>::new();
            for root in pending.coding_roots.clone() {
                let child = match SessionId::new(root.root.spec.child_session_id.clone()) {
                    Ok(child) => child,
                    Err(error) => {
                        retain_coding_root(
                            database,
                            &mut pending,
                            &mut report,
                            &root,
                            &format!("invalid original child identity: {error}"),
                        );
                        continue;
                    }
                };
                if blocked_coding.contains(&child) {
                    continue;
                }
                if surviving.contains(&(DeleteChildKind::Coding, child.clone())) {
                    retain_coding_root(
                        database,
                        &mut pending,
                        &mut report,
                        &root,
                        "a surviving Session still references this coding child",
                    );
                    blocked_coding.insert(child);
                    continue;
                }
                if let Err(reason) =
                    coding_child_cleanup_ready(database, &pending, &root, locked_child_ids)
                {
                    retain_coding_root(database, &mut pending, &mut report, &root, &reason);
                    blocked_coding.insert(child);
                    continue;
                }
                verified_coding.insert(child.clone());
                let removed = if root.root.lifetime == BackgroundCodingRootLifetime::Released {
                    Ok(false)
                } else {
                    remove_coding_workspace(database, &root.root)
                };
                match removed {
                    Ok(_) => match SqliteRuntimeJournal::complete_pending_coding_root_cleanup(
                        database,
                        &pending.operation_id,
                        &root.parent_session_id,
                        child.as_str(),
                    ) {
                        Ok(updated) => {
                            pending = updated;
                            report.cleanup_completed_count += 1;
                        }
                        Err(error) => {
                            retain_coding_root(
                                database,
                                &mut pending,
                                &mut report,
                                &root,
                                &format!(
                                    "workspace cleanup was performed, but its durable confirmation failed: {error}"
                                ),
                            );
                            blocked_coding.insert(child);
                        }
                    },
                    Err(error) => {
                        retain_coding_root(
                            database,
                            &mut pending,
                            &mut report,
                            &root,
                            &format!(
                                "Workspace cleanup stopped. {error} The parent Session was deleted. \
                                 The remaining directory may be incomplete. If it contains new work, \
                                 verify a separate copy, then move the listed changes outside the \
                                 workspace before running sessions delete --retry."
                            ),
                        );
                        blocked_coding.insert(child);
                    }
                }
            }
            for candidate in pending.child_candidates.clone() {
                if candidate.kind == DeleteChildKind::Coding
                    && blocked_coding.contains(&candidate.id)
                {
                    continue;
                }
                if surviving.contains(&(candidate.kind, candidate.id.clone())) {
                    match SqliteRuntimeJournal::update_pending_child(
                        database,
                        &pending.operation_id,
                        candidate.kind,
                        &candidate.id,
                    ) {
                        Ok(updated) => {
                            report.cleanup_retained_count +=
                                1 + candidate.cas_candidates.len() as u64;
                            pending = updated;
                        }
                        Err(error) => {
                            report.message = Some(format!(
                                "could not record a surviving child reference; cleanup remains pending: {error}"
                            ));
                        }
                    }
                    continue;
                }
                let path = match child_database_path(database, candidate.kind, &candidate.id) {
                    Ok(path) => path,
                    Err(error) => {
                        retain_coding_root_for_child(
                            database,
                            &mut pending,
                            &mut report,
                            candidate.kind,
                            &candidate.id,
                            &error.to_string(),
                        );
                        report.message = Some(format!("cleanup remains pending: {error}"));
                        continue;
                    }
                };
                if candidate.database_id.is_none() {
                    match fs::symlink_metadata(&path) {
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {
                            match SqliteRuntimeJournal::update_pending_child(
                                database,
                                &pending.operation_id,
                                candidate.kind,
                                &candidate.id,
                            ) {
                                Ok(updated) => {
                                    report.cleanup_completed_count += 1;
                                    pending = updated;
                                }
                                Err(error) => {
                                    report.message = Some(format!(
                                        "could not record completed missing child; cleanup remains pending: {error}"
                                    ))
                                }
                            }
                        }
                        Ok(_) => {
                            if let Some(root) = &candidate.coding_root {
                                retain_coding_root(
                                    database,
                                    &mut pending,
                                    &mut report,
                                    root,
                                    "a child database appeared after the original was recorded absent",
                                );
                                continue;
                            }
                            if let Ok(updated) = SqliteRuntimeJournal::update_pending_child(
                                database,
                                &pending.operation_id,
                                candidate.kind,
                                &candidate.id,
                            ) {
                                report.cleanup_retained_count += 1;
                                pending = updated;
                            } else {
                                report.message = Some(
                                    "a new child database appeared at an absent candidate path; cleanup remains pending"
                                        .to_owned(),
                                );
                            }
                        }
                        Err(error) => {
                            let reason = format!(
                                "could not inspect child database {}: {error}",
                                candidate.id.as_str()
                            );
                            retain_coding_root_for_child(
                                database,
                                &mut pending,
                                &mut report,
                                candidate.kind,
                                &candidate.id,
                                &reason,
                            );
                            report.message = Some(format!(
                                "could not inspect child database {}; cleanup remains pending: {error}",
                                candidate.id.as_str()
                            ));
                        }
                    }
                    continue;
                }

                let exists = match fs::symlink_metadata(&path) {
                    Ok(metadata) if metadata.file_type().is_file() => true,
                    Ok(_) => {
                        let reason = format!(
                            "child database {} is not a regular file",
                            candidate.id.as_str()
                        );
                        retain_coding_root_for_child(
                            database,
                            &mut pending,
                            &mut report,
                            candidate.kind,
                            &candidate.id,
                            &reason,
                        );
                        report.message = Some(format!(
                            "child database {} is not a regular file; cleanup remains pending",
                            candidate.id.as_str()
                        ));
                        continue;
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                    Err(error) => {
                        let reason = format!(
                            "could not inspect child database {}: {error}",
                            candidate.id.as_str()
                        );
                        retain_coding_root_for_child(
                            database,
                            &mut pending,
                            &mut report,
                            candidate.kind,
                            &candidate.id,
                            &reason,
                        );
                        report.message = Some(format!(
                            "could not inspect child database {}; cleanup remains pending: {error}",
                            candidate.id.as_str()
                        ));
                        continue;
                    }
                };
                if exists {
                    if !locked_child_ids.contains(&(candidate.kind, candidate.id.clone())) {
                        let reason = format!(
                            "child database {} has no held owner lock",
                            candidate.id.as_str()
                        );
                        retain_coding_root_for_child(
                            database,
                            &mut pending,
                            &mut report,
                            candidate.kind,
                            &candidate.id,
                            &reason,
                        );
                        report.message = Some(format!(
                            "child database {} has no held owner lock; cleanup remains pending",
                            candidate.id.as_str()
                        ));
                        continue;
                    }
                    let info = match SqliteRuntimeJournal::inspect_delete_child_database(&path) {
                        Ok(info) => info,
                        Err(error) => {
                            let reason = format!(
                                "could not verify child database {}: {error}",
                                candidate.id.as_str()
                            );
                            retain_coding_root_for_child(
                                database,
                                &mut pending,
                                &mut report,
                                candidate.kind,
                                &candidate.id,
                                &reason,
                            );
                            report.message = Some(format!(
                                "could not verify child database {}; cleanup remains pending: {error}",
                                candidate.id.as_str()
                            ));
                            continue;
                        }
                    };
                    let Some(descriptor) = descriptor_for_root(&info, &candidate.id) else {
                        let reason =
                            format!("child database {} identity changed", candidate.id.as_str());
                        retain_coding_root_for_child(
                            database,
                            &mut pending,
                            &mut report,
                            candidate.kind,
                            &candidate.id,
                            &reason,
                        );
                        report.message = Some(format!(
                            "child database {} identity changed; cleanup remains pending",
                            candidate.id.as_str()
                        ));
                        continue;
                    };
                    let Some(parent) = descriptor_parent(descriptor) else {
                        let reason = format!(
                            "child database {} has no valid grant",
                            candidate.id.as_str()
                        );
                        retain_coding_root_for_child(
                            database,
                            &mut pending,
                            &mut report,
                            candidate.kind,
                            &candidate.id,
                            &reason,
                        );
                        report.message = Some(format!(
                            "child database {} has no valid grant; cleanup remains pending",
                            candidate.id.as_str()
                        ));
                        continue;
                    };
                    if info.database_id != candidate.database_id.as_deref().unwrap_or_default()
                        || !pending.deleted_sessions.contains(&parent)
                        || candidate
                            .coding_root
                            .as_ref()
                            .is_some_and(|root| root.parent_session_id != parent)
                        || !child_grant_matches(
                            candidate.kind,
                            &candidate.id,
                            &parent,
                            descriptor,
                            true,
                            candidate.coding_root.as_ref().map(|root| &root.root.spec),
                        )
                    {
                        let reason = format!(
                            "child database {} grant or storage identity changed",
                            candidate.id.as_str()
                        );
                        retain_coding_root_for_child(
                            database,
                            &mut pending,
                            &mut report,
                            candidate.kind,
                            &candidate.id,
                            &reason,
                        );
                        report.message = Some(format!(
                            "child database {} grant or storage identity changed; cleanup remains pending",
                            candidate.id.as_str()
                        ));
                        continue;
                    }
                    match SqliteRuntimeJournal::pending_session_delete(&path) {
                        Ok(Some(_)) => {
                            let reason = format!(
                                "child database {} has its own pending cleanup",
                                candidate.id.as_str()
                            );
                            retain_coding_root_for_child(
                                database,
                                &mut pending,
                                &mut report,
                                candidate.kind,
                                &candidate.id,
                                &reason,
                            );
                            report.message = Some(format!(
                                "child database {} has its own pending cleanup; first use a config pointing to that child database with `codepursuit sessions delete --config <child-config.json> --retry`, then retry this parent cleanup",
                                candidate.id.as_str()
                            ));
                            continue;
                        }
                        Ok(None) => {}
                        Err(error) => {
                            let reason = format!(
                                "could not inspect pending cleanup in child database {}: {error}",
                                candidate.id.as_str()
                            );
                            retain_coding_root_for_child(
                                database,
                                &mut pending,
                                &mut report,
                                candidate.kind,
                                &candidate.id,
                                &reason,
                            );
                            report.message = Some(format!(
                                "could not inspect pending cleanup in child database {}; cleanup remains pending: {error}",
                                candidate.id.as_str()
                            ));
                            continue;
                        }
                    }
                    if !verified_coding.contains(&candidate.id)
                        && let Err(reason) = check_child_cleanup_scope(&path, &candidate, &parent)
                    {
                        retain_coding_root_for_child(
                            database,
                            &mut pending,
                            &mut report,
                            candidate.kind,
                            &candidate.id,
                            &reason,
                        );
                        report.message = Some(reason);
                        continue;
                    }
                    if let Err(error) = fs::remove_file(&path) {
                        let reason = format!(
                            "could not unlink child database {}: {error}",
                            candidate.id.as_str()
                        );
                        retain_coding_root_for_child(
                            database,
                            &mut pending,
                            &mut report,
                            candidate.kind,
                            &candidate.id,
                            &reason,
                        );
                        report.message = Some(format!(
                            "could not unlink child database {}; cleanup remains pending: {error}",
                            candidate.id.as_str()
                        ));
                        continue;
                    }
                }
                match remove_child_sqlite_sidecars(&path, exists) {
                    Ok(removed) => {
                        report.cleanup_completed_count += removed;
                    }
                    Err(error) => {
                        let reason = format!(
                            "could not clean SQLite sidecars for child {}: {error}",
                            candidate.id.as_str()
                        );
                        retain_coding_root_for_child(
                            database,
                            &mut pending,
                            &mut report,
                            candidate.kind,
                            &candidate.id,
                            &reason,
                        );
                        report.message = Some(format!(
                            "could not clean SQLite sidecars for child {}; cleanup remains pending: {error}",
                            candidate.id.as_str()
                        ));
                        continue;
                    }
                }
                if let Err(error) = sync_child_database_directory(&path) {
                    let reason = format!("could not sync child database directory: {error}");
                    retain_coding_root_for_child(
                        database,
                        &mut pending,
                        &mut report,
                        candidate.kind,
                        &candidate.id,
                        &reason,
                    );
                    report.message = Some(format!(
                        "could not sync the child database directory; cleanup remains pending: {error}"
                    ));
                    continue;
                }

                let mut child_cleaned = true;
                for cas_candidate in &candidate.cas_candidates {
                    let (Some(database_id), Some(store_id)) = (
                        candidate.database_id.as_deref(),
                        candidate.cas_store_id.as_deref(),
                    ) else {
                        let reason = format!(
                            "child database {} has unbound CAS candidates",
                            candidate.id.as_str()
                        );
                        retain_coding_root_for_child(
                            database,
                            &mut pending,
                            &mut report,
                            candidate.kind,
                            &candidate.id,
                            &reason,
                        );
                        report.message = Some(format!(
                            "child database {} has unbound CAS candidates; cleanup remains pending",
                            candidate.id.as_str()
                        ));
                        child_cleaned = false;
                        break;
                    };
                    match child_cas_root(database, candidate.kind, &candidate.id).and_then(|root| {
                        unlink_bound_cas_candidate(&root, database_id, store_id, cas_candidate)
                            .map_err(|error| SessionDeleteError::Storage(error.to_string()))
                    }) {
                        Ok(_removed) => {
                            report.cleanup_completed_count += 1;
                        }
                        Err(error) => {
                            let reason = format!(
                                "could not clean child CAS for {}: {error}",
                                candidate.id.as_str()
                            );
                            retain_coding_root_for_child(
                                database,
                                &mut pending,
                                &mut report,
                                candidate.kind,
                                &candidate.id,
                                &reason,
                            );
                            report.message = Some(format!(
                                "could not clean child CAS for {}; cleanup remains pending: {error}",
                                candidate.id.as_str()
                            ));
                            child_cleaned = false;
                            break;
                        }
                    }
                }
                if child_cleaned {
                    match SqliteRuntimeJournal::update_pending_child(
                        database,
                        &pending.operation_id,
                        candidate.kind,
                        &candidate.id,
                    ) {
                        Ok(updated) => {
                            report.cleanup_completed_count += 1;
                            pending = updated;
                        }
                        Err(error) => {
                            let reason = format!(
                                "child data was unlinked but cleanup confirmation failed: {error}"
                            );
                            retain_coding_root_for_child(
                                database,
                                &mut pending,
                                &mut report,
                                candidate.kind,
                                &candidate.id,
                                &reason,
                            );
                            report.message = Some(format!(
                                "child data was unlinked but its cleanup record remains pending: {error}"
                            ))
                        }
                    }
                }
            }
        }
        Err(error) => {
            report.message = Some(format!(
                "could not verify surviving child references; child cleanup remains pending: {error}"
            ));
        }
    }

    match SqliteRuntimeJournal::retry_session_delete_cas(
        database,
        sibling_cas_root(database),
        &pending.operation_id,
    ) {
        Ok(progress) => {
            report.cleanup_completed_count += progress.removed_blobs;
            report.cleanup_completed_count += progress.missing_blobs;
            report.cleanup_retained_count += progress.retained_blobs;
        }
        Err(error) => {
            report.message = Some(format!("main CAS cleanup remains pending: {error}"));
        }
    }
    match SqliteRuntimeJournal::pending_session_delete(database) {
        Ok(Some(current))
            if current.child_candidates.is_empty()
                && current.coding_roots.is_empty()
                && current.cas_candidates.is_empty() =>
        {
            match SqliteRuntimeJournal::finish_pending_session_delete(
                database,
                &current.operation_id,
            ) {
                Ok(()) => {
                    report.status = SessionDeleteStatus::Deleted;
                    report.pending_operation_id = None;
                    report.message = None;
                }
                Err(error) => {
                    report.status = SessionDeleteStatus::CleanupPending;
                    report.message = Some(format!(
                        "cleanup is complete but the pending record remains: {error}"
                    ));
                }
            }
        }
        Ok(Some(current)) => {
            report.status = SessionDeleteStatus::CleanupPending;
            report.pending_operation_id = Some(current.operation_id);
            if report.message.is_none() {
                report.message =
                    Some("physical cleanup remains pending; retry to continue".to_owned());
            }
        }
        Ok(None) => {
            report.status = SessionDeleteStatus::Deleted;
            report.pending_operation_id = None;
        }
        Err(error) => {
            report.status = SessionDeleteStatus::CleanupPending;
            report.message = Some(format!(
                "could not reread cleanup state; retry to verify: {error}"
            ));
        }
    }
    report
}

#[cfg(test)]
#[test]
fn retry_finishes_a_partially_removed_checkout_without_discarding_later_edits() {
    use crate::coding_workspace::{allocate_coding_workspace, publish_coding_workspace};
    use codepursuit_platform::{
        GitMaterializationPolicy, ProcessCancellation, ReferenceDirectory, prepare_git_workspace,
    };
    use codepursuit_protocol::WorkspaceId;
    use codepursuit_storage::{
        BackgroundCodingMaterializationPolicy, BackgroundCodingObjectFormat,
        BackgroundCodingTaskSpec, BackgroundCodingTaskState,
    };

    fn checkout_files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        let mut directories = vec![root.to_owned()];
        while let Some(directory) = directories.pop() {
            for entry in fs::read_dir(directory).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    directories.push(path);
                } else {
                    files.insert(
                        path.strip_prefix(root).unwrap().to_owned(),
                        fs::read(path).unwrap(),
                    );
                }
            }
        }
        files
    }

    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    fs::create_dir(&source).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("/usr/bin/git")
            .current_dir(&source)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-q", "--template=", "--object-format=sha1"]);
    fs::write(source.join("first"), "first").unwrap();
    fs::write(source.join("second"), "second").unwrap();
    git(&["add", "first", "second"]);
    git(&["commit", "-q", "-m", "base"]);

    let database = temp.path().join("parent.db");
    let parent = SessionId::new("interrupted-delete").unwrap();
    let child = SessionId::new("coding-0123456789abcdef01234567").unwrap();
    let workspace_id = WorkspaceId::new("isolated-checkout").unwrap();
    let allocation = allocate_coding_workspace(&database, &child, &workspace_id).unwrap();
    let task = BackgroundCodingTaskSpec {
        task_id: "task".into(),
        child_session_id: child.as_str().into(),
        turn_id: "turn".into(),
        attempt_id: "attempt".into(),
        tool_call_id: "call".into(),
        effect_id: "effect".into(),
        intent_digest: format!("sha256:{}", "a".repeat(64)),
        task: "edit the checkout".into(),
        acceptance: "verify".into(),
        model: "fixture".into(),
        effort: None,
        child_turn_id: "child-turn".into(),
        start_command_id: "start".into(),
        deadline_at_milliseconds: i64::MAX,
    };
    let spec = BackgroundCodingRootSpec {
        child_session_id: task.child_session_id.clone(),
        root_owner_task_id: task.task_id.clone(),
        base_commit: git(&["rev-parse", "HEAD"]),
        object_format: BackgroundCodingObjectFormat::Sha1,
        materialization_policy: BackgroundCodingMaterializationPolicy {
            autocrlf: "false".into(),
            eol: "lf".into(),
            safecrlf: "false".into(),
            check_roundtrip_encoding: "SHIFT-JIS".into(),
        },
        owner_container_path: allocation.container_path.to_str().unwrap().into(),
        owner_container_identity: allocation.container_identity,
        workspace_id: workspace_id.as_str().into(),
        root_identity: allocation.root_identity,
    };
    let mut journal = SqliteRuntimeJournal::create(&database, parent.clone()).unwrap();
    journal
        .prepare_background_coding_task(&spec, &task)
        .unwrap();
    let policy = &spec.materialization_policy;
    prepare_git_workspace(
        &allocation.workspace,
        &ReferenceDirectory::open("coding-source", &source).unwrap(),
        &spec.base_commit,
        &GitMaterializationPolicy {
            autocrlf: policy.autocrlf.clone(),
            eol: policy.eol.clone(),
            safecrlf: policy.safecrlf.clone(),
            check_roundtrip_encoding: policy.check_roundtrip_encoding.clone(),
        },
        std::time::Duration::from_secs(30),
        &ProcessCancellation::default(),
    )
    .unwrap();
    journal
        .advance_background_coding_root(&task.task_id, BackgroundCodingSetupPhase::Prepared)
        .unwrap();
    let published = publish_coding_workspace(&database, &spec).unwrap();
    let initial = checkout_files(published.root_path());
    drop(published);
    drop(allocation.workspace);
    journal
        .advance_background_coding_root(&task.task_id, BackgroundCodingSetupPhase::Published)
        .unwrap();
    journal
        .record_background_coding_task_terminal(
            &task.task_id,
            BackgroundCodingTaskState::Failed,
            r#"{"reason":"failed before child binding"}"#,
            None,
        )
        .unwrap();
    drop(journal);

    let plan = preview(&database, &parent, parent.clone()).unwrap();
    assert!(plan.blockers.is_empty(), "{plan:?}");
    crate::coding_workspace::release_hooks::INTERRUPT_AFTER_UNLINK.set(true);
    let interrupted = apply(
        &database,
        &parent,
        parent.clone(),
        &plan.scope_token.unwrap(),
        false,
    )
    .unwrap();
    assert_eq!(
        interrupted.status,
        SessionDeleteStatus::CleanupPending,
        "{interrupted:?}"
    );
    assert!(
        interrupted
            .blockers
            .iter()
            .any(|reason| reason.contains("interrupted after the first unlink")),
        "{interrupted:?}"
    );
    assert!(
        SqliteRuntimeJournal::list_sessions(&database)
            .unwrap()
            .is_empty()
    );

    // Cleanup may move the original directory before the first unlink.
    let path = fs::read_dir(&spec.owner_container_path)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_dir())
        .unwrap();
    // The first unlink can be inside .git. Only that file should be missing.
    let remaining = checkout_files(&path);
    assert_eq!(remaining.len() + 1, initial.len());
    for (file, bytes) in &remaining {
        assert_eq!(initial.get(file), Some(bytes), "{file:?}");
    }
    let edited = ["first", "second"]
        .into_iter()
        .map(|name| path.join(name))
        .find(|file| file.is_file())
        .unwrap();
    fs::write(&edited, "keep me").unwrap();
    let held = retry_pending(&database, &parent).unwrap();
    assert_eq!(held.status, SessionDeleteStatus::CleanupPending, "{held:?}");
    assert!(
        held.blockers.join(" ").contains(path.to_str().unwrap()),
        "{held:?}"
    );
    assert_eq!(fs::read(&edited).unwrap(), b"keep me");
    let saved = temp.path().join("saved");
    fs::rename(edited, &saved).unwrap();
    let retried = retry_pending(&database, &parent).unwrap();
    assert_eq!(retried.status, SessionDeleteStatus::Deleted, "{retried:?}");
    assert!(!path.exists());
    assert_eq!(fs::read(saved).unwrap(), b"keep me");
}
