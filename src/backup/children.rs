use super::*;
use crate::child_data::root;
use codepursuit_protocol::SessionId;
use codepursuit_storage::{
    BackupChildPresence, BackupChildReference, DeleteChildKind, PendingChildCandidate,
    SqliteRuntimeJournal,
};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;

enum Owner {
    Parent(BackupChildReference),
    Cleanup(PendingChildCandidate),
}

impl Owner {
    fn describe(&self) -> String {
        match self {
            Self::Parent(reference) => {
                let mut owners = vec![reference.parent_session_id.as_str().to_owned()];
                owners.extend(reference.task_ids.iter().cloned());
                if let Some(turn) = &reference.review_turn_id {
                    owners.push(turn.as_str().to_owned());
                }
                format!(
                    "{} ({})",
                    reference.child_session_id.as_str(),
                    owners.join(", ")
                )
            }
            Self::Cleanup(candidate) => format!("{} (cleanup pending)", candidate.id.as_str()),
        }
    }

    fn may_be_absent(&self) -> bool {
        match self {
            Self::Parent(reference) => reference.presence == BackupChildPresence::NotCreated,
            Self::Cleanup(_) => true,
        }
    }

    fn check(&self, parent: &Path, database: &Path) -> Result<(), DataBackupError> {
        let info =
            SqliteRuntimeJournal::inspect_delete_child_database(database).map_err(|error| {
                ownership(format!(
                    "Cannot read the child database for {}. {error}",
                    self.describe()
                ))
            })?;
        if info.cas_store_id.is_none() && path_exists_nofollow(&sibling_cas_root(database))? {
            return Err(ownership(format!(
                "The child database for {} has no binding to the adjacent CAS.",
                self.describe()
            )));
        }
        let matches = match self {
            Self::Cleanup(candidate) => {
                candidate.database_id.as_ref() == Some(&info.database_id)
                    && candidate.cas_store_id == info.cas_store_id
            }
            Self::Parent(reference) => match info.roots.as_slice() {
                [child] if child.session_id == reference.child_session_id => {
                    child
                        .descriptor
                        .as_ref()
                        .is_some_and(|descriptor| grant_matches(reference, descriptor))
                        && workspace_matches(reference, parent, database)?
                }
                _ => false,
            },
        };
        if !matches {
            return Err(ownership(format!(
                "The database, parent grant or workspace does not match {}. Keep the original directory and verify the owning project.",
                self.describe()
            )));
        }
        Ok(())
    }
}

fn workspace_matches(
    reference: &BackupChildReference,
    parent: &Path,
    child: &Path,
) -> Result<bool, DataBackupError> {
    let bindings =
        SqliteRuntimeJournal::read_session_workspace_bindings(child, &reference.child_session_id)
            .map_err(DataBackupError::Storage)?;
    crate::child_data::workspace_matches(
        parent,
        &reference.parent_session_id,
        reference.coding_root.as_ref(),
        &bindings,
    )
    .map_err(DataBackupError::Storage)
}

fn grant_matches(
    reference: &BackupChildReference,
    descriptor: &codepursuit_storage::SessionDescriptor,
) -> bool {
    let id = &reference.child_session_id;
    let parent = &reference.parent_session_id;
    match reference.kind {
        DeleteChildKind::Coding => match &reference.coding_root {
            Some(root) => {
                crate::coding_child::validate_isolated_coding_grant(id, parent, descriptor, root)
                    .is_ok()
            }
            None => {
                crate::coding_child::validate_coding_child_grant(id, parent, descriptor).is_ok()
            }
        },
        DeleteChildKind::Research => match &reference.review_turn_id {
            Some(turn) => serde_json::from_str::<Value>(descriptor.configuration_snapshot())
                .is_ok_and(|value| {
                    value["parent_session_id"] == parent.as_str()
                        && value["parent_review_turn_id"] == turn.as_str()
                        && value["parent_intent"] == "local-review"
                        && value["grant"]["origin"] == "direct_local_review"
                }),
            None => crate::research::validate_research_child_grant(id, parent, descriptor).is_ok(),
        },
    }
}

fn ownership(message: String) -> DataBackupError {
    DataBackupError::ChildOwnership(message)
}

fn inventory(
    database: &Path,
) -> Result<BTreeMap<(DeleteChildKind, String), Owner>, DataBackupError> {
    let mut owners = BTreeMap::new();
    for reference in
        SqliteRuntimeJournal::backup_child_references(database).map_err(DataBackupError::Storage)?
    {
        let key = (
            reference.kind,
            reference.child_session_id.as_str().to_owned(),
        );
        if owners
            .insert(key.clone(), Owner::Parent(reference))
            .is_some()
        {
            return Err(ownership(format!(
                "More than one parent claims child {}. Verify both grants before copying.",
                key.1.as_str()
            )));
        }
    }
    if let Some(pending) =
        SqliteRuntimeJournal::pending_session_delete(database).map_err(DataBackupError::Storage)?
    {
        for candidate in pending.child_candidates {
            owners
                .entry((candidate.kind, candidate.id.as_str().to_owned()))
                .or_insert(Owner::Cleanup(candidate));
        }
        for candidate in pending.coding_roots {
            let spec = candidate.root.spec;
            let child_id = SessionId::new(spec.child_session_id.clone())
                .map_err(|error| ownership(format!("Invalid retained coding child ID. {error}")))?;
            owners
                .entry((DeleteChildKind::Coding, child_id.as_str().to_owned()))
                .or_insert_with(|| {
                    Owner::Parent(BackupChildReference {
                        parent_session_id: candidate.parent_session_id,
                        child_session_id: child_id,
                        kind: DeleteChildKind::Coding,
                        task_ids: vec![spec.root_owner_task_id.clone()],
                        presence: if candidate.root.setup_phase
                            == codepursuit_storage::BackgroundCodingSetupPhase::ChildBound
                        {
                            BackupChildPresence::Required
                        } else {
                            BackupChildPresence::NotCreated
                        },
                        coding_root: Some(spec),
                        review_turn_id: None,
                    })
                });
        }
    }
    Ok(owners)
}

fn file_name(kind: DeleteChildKind, id: &str) -> Result<String, DataBackupError> {
    let digits = match kind {
        DeleteChildKind::Research => 64,
        DeleteChildKind::Coding => 24,
    };
    let Some(hex) = id
        .strip_prefix(kind.as_str())
        .and_then(|v| v.strip_prefix('-'))
        .filter(|v| {
            v.len() == digits
                && v.bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        })
    else {
        return Err(ownership(format!("Invalid child Session ID {id}.")));
    };
    Ok(format!("{hex}.db"))
}

// Never scan a legacy directory for candidates. Look up just the ID claimed
// by the parent, and refuse ambiguous projects even if their grants match.
fn legacy_candidate(
    database: &Path,
    kind: DeleteChildKind,
    name: &str,
    owner: &Owner,
) -> Result<Option<PathBuf>, DataBackupError> {
    let old = database.with_extension(kind.as_str());
    match fs::symlink_metadata(&old) {
        Ok(metadata) if metadata.is_file() => return Ok(None),
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            return Err(ownership(format!(
                "Cannot inspect {} for {}. Check the legacy directory before retrying.",
                old.display(),
                owner.describe()
            )));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error("inspect legacy directory", &old, error)),
    }
    let candidate = old.join(name);
    if !path_exists_nofollow(&candidate)? {
        return Ok(None);
    }
    let parent = database
        .parent()
        .expect("absolute database path has a parent");
    for entry in read_entries(parent)? {
        let other = entry.path();
        if other != database
            && other.file_stem() == database.file_stem()
            && possible_database(&entry)?
        {
            return Err(ownership(format!(
                "The legacy directory {} may belong to another database. Keep the originals. Verify {} and isolate this project's database, CAS and child files before retrying.",
                old.display(),
                owner.describe()
            )));
        }
    }
    Ok(Some(candidate))
}

fn possible_database(entry: &fs::DirEntry) -> Result<bool, DataBackupError> {
    let path = entry.path();
    let kind = entry
        .file_type()
        .map_err(|e| io_error("inspect project entry", &path, e))?;
    if !kind.is_file() {
        return Ok(kind.is_symlink());
    }
    // Database extensions are configurable. Only read the SQLite signature
    // so a sibling session.json need not be renamed to import a legacy child.
    let mut header = [0; 16];
    let mut file = File::from(
        rustix::fs::open(
            &path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )
        .map_err(|e| io_error("open possible sibling database", &path, e.into()))?,
    );
    match file.read_exact(&mut header) {
        Ok(()) => Ok(&header == b"SQLite format 3\0"),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(io_error("read possible sibling database", &path, e)),
    }
}

// Successful deletion leaves the store marker and an empty objects directory.
// Preserve that shell in place, but never skip unclaimed objects.
fn empty_child_store(path: &Path, kind: DeleteChildKind) -> Result<bool, DataBackupError> {
    let Some(hex) = path
        .file_name()
        .and_then(|v| v.to_str())
        .and_then(|v| v.strip_suffix(".db.cas"))
    else {
        return Ok(false);
    };
    if file_name(kind, &format!("{}-{hex}", kind.as_str())).is_err() {
        return Ok(false);
    }
    require_directory(path)?;
    let entries = read_entries(path)?;
    let [marker, objects] = entries.as_slice() else {
        return Ok(false);
    };
    if marker.file_name() != "marker-v1" || objects.file_name() != "objects" {
        return Ok(false);
    }
    require_regular_file(&marker.path())?;
    require_directory(&objects.path())?;
    Ok(read_entries(&objects.path())?.is_empty())
}

fn check_directory(
    directory: &Path,
    kind: DeleteChildKind,
    known: &BTreeSet<PathBuf>,
) -> Result<(), DataBackupError> {
    if !path_exists_nofollow(directory)? {
        return Ok(());
    }
    require_directory(directory)?;
    for entry in read_entries(directory)? {
        let path = entry.path();
        if known.contains(&path) || is_runtime_file(&path) || empty_child_store(&path, kind)? {
            continue;
        }
        return Err(ownership(format!(
            "Cannot establish ownership of {} from the parent records. Preserve it separately and check its Session before retrying.",
            path.display()
        )));
    }
    Ok(())
}

pub(super) fn copy(
    source: &Path,
    staged: &Path,
    live: bool,
    totals: &mut Totals,
) -> Result<Vec<std::sync::Arc<crate::session::SessionOwnerLock>>, DataBackupError> {
    let owners = inventory(staged)?;
    let mut locks = Vec::new();
    let mut known = BTreeSet::new();
    for kind in [DeleteChildKind::Research, DeleteChildKind::Coding] {
        let directory = root(source, kind);
        if path_exists_nofollow(&directory)? {
            require_directory(&directory)?;
        }
        let target_root = root(staged, kind);
        for ((_, id), owner) in owners.iter().filter(|((k, _), _)| *k == kind) {
            let name = file_name(kind, id)?;
            let path = directory.join(&name);
            let legacy = legacy_candidate(source, kind, &name, owner)?;
            let source_child = if path_exists_nofollow(&path)? {
                if let Some(other) = legacy {
                    return Err(ownership(format!(
                        "Found histories for {} at both {} and {}. Keep both copies and verify which belongs to this project before retrying.",
                        owner.describe(),
                        path.display(),
                        other.display()
                    )));
                }
                path.clone()
            } else if let Some(other) = legacy {
                other
            } else if owner.may_be_absent() {
                // Deletion can stop after unlinking the database but before
                // removing its CAS. The pending cleanup record stays in the parent.
                if matches!(owner, Owner::Cleanup(_)) {
                    known.insert(sibling_cas_root(&path));
                }
                continue;
            } else {
                let reason = match owner {
                    Owner::Parent(reference)
                        if reference.presence == BackupChildPresence::Uncertain =>
                    {
                        "Cannot confirm whether the child database was created for"
                    }
                    _ => "Missing required child database for",
                };
                return Err(ownership(format!(
                    "{reason} {}. Check {} and its CAS before retrying.",
                    owner.describe(),
                    path.display()
                )));
            };
            require_regular_file(&source_child)?;
            if live {
                if source_child != path {
                    owner.check(staged, &source_child)?;
                }
                locks.push(acquire_owner_lock(&source_child).map_err(DataBackupError::Owner)?);
            }
            let target = target_root.join(&name);
            if !path_exists_nofollow(&target_root)? {
                create_private_dir(&target_root)
                    .map_err(|e| io_error("create child data directory", &target_root, e))?;
            }
            if live {
                codepursuit_storage::backup_database(&source_child, &target)
                    .map_err(DataBackupError::Storage)?;
                make_private_file(&target)?;
            } else {
                copy_regular_file(&source_child, &target)?;
            }
            let source_cas = sibling_cas_root(&source_child);
            let target_cas = sibling_cas_root(&target);
            if path_exists_nofollow(&source_cas)? {
                copy_tree(&source_cas, &target_cas)?;
            }
            owner.check(staged, &target)?;
            totals.add_database(
                codepursuit_storage::validate_database_backup(&target, &target_cas)
                    .map_err(DataBackupError::Storage)?,
            );
            known.insert(source_child);
            known.insert(source_cas);
        }
        check_directory(&directory, kind, &known)?;
        sync_directory_if_present(&target_root)?;
    }
    Ok(locks)
}
