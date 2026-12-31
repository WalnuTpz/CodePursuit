//! Linux/WSL platform adapters.

mod git_workspace;
mod process;
mod public_resolver;
mod reference_directory;
mod socket;
mod workspace_read;

pub use git_workspace::{
    GitMaterializationPolicy, GitWorkspaceBaseEntry, GitWorkspaceChange, GitWorkspaceError,
    PreparedGitWorkspace, capture_git_materialization_policy, list_git_workspace_changes,
    normalize_git_blob, prepare_git_workspace, read_git_workspace_base_entry,
    read_git_workspace_change,
};
pub use process::{
    BackgroundProcessHandle, BackgroundProcessSnapshot, BackgroundProcessTerminalObserver,
    CapturedProcessStream, HeadTailCapture, MAX_PROCESS_STDIN_BYTES, ProcessCancellation,
    ProcessCaptureEnd, ProcessExecutionError, ProcessExecutionSources, ProcessFilesystemScope,
    ProcessIntent, ProcessNetworkPolicy, ProcessOutput, ProcessOutputChunk, ProcessOutputStream,
    ProcessPreviewCapability, ProcessSandboxLevel, ProcessSandboxPlan, ProcessSession,
    ProcessSessionWriteError, ProcessStdin, ProcessTermination, ProcessToolchains,
    run_preview_process_role,
};
pub use public_resolver::PublicAddressResolver;
pub use reference_directory::{
    ReferenceDirectory, ReferenceDirectoryError, reject_reference_overlaps,
    reject_workspace_overlaps,
};
pub use socket::{AbortableTcpConnector, SocketCancellation};
pub use workspace_read::{
    BoundedWorkspaceBytes, WorkspaceByteWindow, WorkspaceDirectoryEntry, WorkspaceDirectoryListing,
    WorkspaceEntryKind, WorkspaceFileMetadata, WorkspaceLineWindow,
};

use codepursuit_core::{
    CasBlobReferenceV1, CasSensitivity, ExpectedWorkspaceBaseV1, MAX_MANAGED_BLOB_BYTES,
    ManagedMutationOperation, ManagedMutationRecordV1, PlatformFileIdentityV1, Sha256Digest,
    WorkspaceRelativePathV1, WorkspaceRootBindingV1,
};
use codepursuit_protocol::WorkspaceId;
use rustix::fs::{
    AtFlags, FileType, Mode, OFlags, RenameFlags, ResolveFlags, Stat, StatxFlags, fchmod, fstat,
    fsync, mkdirat, open, openat2, renameat_with, statat, statx, unlinkat,
};
use rustix::io::Errno;
use rustix::process::geteuid;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

// The prefix and matching hash domain are part of managed mutation recovery lookup.
const AUX_PREFIX: &str = ".skein-mutation-v1-";
const SAFE_RESOLVE: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_MAGICLINKS)
    .union(ResolveFlags::NO_SYMLINKS)
    .union(ResolveFlags::NO_XDEV);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceWriteStage {
    WorkspaceNamespaceValidated,
    ParentDirectoryResolved,
    ExpectedBaseValidated,
    MoveFileSynced,
    StagingFileCreated,
    StagingContentWritten,
    StagingFileSynced,
    StagingContentVerified,
    StagingDirectorySynced,
    BeforeTargetPublish,
    TargetAtomicallyPublished,
    TargetDirectorySynced,
    FinalTargetVerified,
    SupersededEntryVerified,
    SupersededEntryRemoved,
    FinalizationDirectorySynced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceApplyOutcome {
    DurablyApplied,
    Conflict,
    RecoveryRequired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceFinalizeOutcome {
    Finalized,
    AlreadyFinalized,
    RecoveryRequired,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceFsError {
    UnsupportedPlatform,
    RequiredPrimitiveUnavailable,
    WorkspaceBindingMismatch,
    WorkspaceRootChanged,
    ParentNamespaceChanged,
    CrossDevice,
    SymlinkOrMagicLinkDisallowed,
    GitMetadataDisallowed,
    UnsafeFileType,
    FileTooLarge,
    HardlinkTargetDisallowed,
    UnsafeOwnershipOrPermissions,
    ExpectedBaseConflict,
    AuxiliaryNameCollision,
    ProposedContentCorrupt,
    AtomicPublicationOutcomeUnknown,
    DirectoryDurabilityUnknown,
    RecoveryRequired,
    Io { operation: &'static str, errno: i32 },
}

impl fmt::Display for WorkspaceFsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedPlatform => write!(formatter, "managed writes require Linux/WSL"),
            Self::RequiredPrimitiveUnavailable => {
                write!(
                    formatter,
                    "required handle-relative filesystem primitive is unavailable"
                )
            }
            Self::WorkspaceBindingMismatch => {
                write!(formatter, "Workspace identity does not match")
            }
            Self::WorkspaceRootChanged => write!(formatter, "Workspace root namespace changed"),
            Self::ParentNamespaceChanged => write!(formatter, "target parent namespace changed"),
            Self::CrossDevice => write!(formatter, "cross-mount Workspace resolution is denied"),
            Self::SymlinkOrMagicLinkDisallowed => {
                write!(
                    formatter,
                    "symlink or magic-link Workspace resolution is denied"
                )
            }
            Self::GitMetadataDisallowed => write!(formatter, "managed writes deny .git metadata"),
            Self::UnsafeFileType => write!(formatter, "Workspace target is not a regular file"),
            Self::FileTooLarge => {
                write!(
                    formatter,
                    "Workspace file exceeds the 64 MiB managed file limit"
                )
            }
            Self::HardlinkTargetDisallowed => write!(formatter, "hardlinked target is denied"),
            Self::UnsafeOwnershipOrPermissions => {
                write!(
                    formatter,
                    "Workspace namespace ownership or permissions are unsafe"
                )
            }
            Self::ExpectedBaseConflict => {
                write!(formatter, "Workspace target differs from expected base")
            }
            Self::AuxiliaryNameCollision => {
                write!(formatter, "managed mutation auxiliary name is occupied")
            }
            Self::ProposedContentCorrupt => write!(
                formatter,
                "proposed bytes do not match the durable CAS reference"
            ),
            Self::AtomicPublicationOutcomeUnknown => {
                write!(formatter, "atomic publication outcome is unknown")
            }
            Self::DirectoryDurabilityUnknown => {
                write!(formatter, "directory durability outcome is unknown")
            }
            Self::RecoveryRequired => write!(formatter, "managed write requires explicit recovery"),
            Self::Io { operation, errno } => {
                write!(formatter, "{operation} failed with errno {errno}")
            }
        }
    }
}

impl Error for WorkspaceFsError {}

#[derive(Debug)]
pub struct ManagedWorkspace {
    root_path: PathBuf,
    root: File,
    binding: WorkspaceRootBindingV1,
    root_dev_ino: (u64, u64),
    root_mount_id: u64,
    process_toolchains: Option<ProcessToolchains>,
}

impl ManagedWorkspace {
    pub fn open(
        root_path: impl AsRef<Path>,
        workspace_id: WorkspaceId,
    ) -> Result<Self, WorkspaceFsError> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (root_path, workspace_id);
            return Err(WorkspaceFsError::UnsupportedPlatform);
        }
        #[cfg(target_os = "linux")]
        {
            let root_path = root_path.as_ref().to_path_buf();
            let root: File = open(
                &root_path,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::empty(),
            )
            .map_err(|error| map_resolution_error("open Workspace root", error))?
            .into();
            let stat = fstat(&root).map_err(|error| syscall("stat Workspace root", error))?;
            validate_directory(&stat)?;
            let root_mount_id = mount_id(&root)?;
            let identity = root_platform_identity(&stat)?;
            Ok(Self {
                root_path,
                root,
                binding: WorkspaceRootBindingV1::new(workspace_id, identity),
                root_dev_ino: (stat.st_dev, stat.st_ino),
                root_mount_id,
                process_toolchains: None,
            })
        }
    }

    pub fn set_process_toolchains(
        &mut self,
        toolchains: ProcessToolchains,
    ) -> Result<(), ProcessExecutionError> {
        toolchains.reject_workspace_overlap(&self.root)?;
        self.process_toolchains = Some(toolchains);
        Ok(())
    }

    /// Copies the source's selected toolchains using their opened directory handles.
    /// An unselected source clears the destination's selection. On error, the
    /// destination's selection is unchanged.
    pub fn copy_process_toolchains_from(
        &mut self,
        source: &ManagedWorkspace,
    ) -> Result<(), ProcessExecutionError> {
        match &source.process_toolchains {
            Some(toolchains) => self.set_process_toolchains(toolchains.try_clone()?),
            None => {
                self.process_toolchains = None;
                Ok(())
            }
        }
    }

    pub fn process_environment(&self) -> BTreeMap<String, String> {
        self.process_toolchains.as_ref().map_or_else(
            process::default_process_environment,
            ProcessToolchains::environment,
        )
    }

    pub fn process_toolchain_resources(&self, sandbox_level: ProcessSandboxLevel) -> Vec<String> {
        self.process_toolchains
            .as_ref()
            .map_or_else(Vec::new, |toolchains| toolchains.resources(sandbox_level))
    }

    pub fn binding(&self) -> &WorkspaceRootBindingV1 {
        &self.binding
    }

    /// Compare a persisted root binding to an isolated directory grant while
    /// the original workspace is offline.
    pub fn matches_root_identity(
        identity: &PlatformFileIdentityV1,
        device: u64,
        inode: u64,
        mode: u64,
        uid: u64,
    ) -> bool {
        identity.as_bytes() == root_identity_bytes(device, inode, mode, uid)
    }

    /// A permission change or rename does not turn a directory into a copy.
    pub fn root_device_and_inode(root: &PlatformFileIdentityV1) -> Option<(u64, u64)> {
        let bytes = root.as_bytes().strip_prefix(b"linux-root-v1\0")?;
        Some((
            u64::from_be_bytes(bytes.get(..8)?.try_into().ok()?),
            u64::from_be_bytes(bytes.get(8..16)?.try_into().ok()?),
        ))
    }

    /// Returns the local root selected by the trusted host.
    ///
    /// This is for local status and source display only. Callers must continue
    /// to use the anchored Workspace methods for file access.
    pub fn root_path(&self) -> &Path {
        &self.root_path
    }

    pub fn inspect_expected_base(
        &self,
        target: &WorkspaceRelativePathV1,
    ) -> Result<ExpectedWorkspaceBaseV1, WorkspaceFsError> {
        self.snapshot_mutation_base(target)
            .map(|(expected, _)| expected)
    }

    pub fn ordinary_permissions_from_identity(identity: &PlatformFileIdentityV1) -> Option<u32> {
        decode_identity(identity).map(|values| (values[5] as u32) & 0o777)
    }

    pub fn snapshot_mutation_base(
        &self,
        target: &WorkspaceRelativePathV1,
    ) -> Result<(ExpectedWorkspaceBaseV1, Option<Vec<u8>>), WorkspaceFsError> {
        self.revalidate_root()?;
        let resolved = match self.resolve_parent(target) {
            Ok(resolved) => resolved,
            Err(WorkspaceFsError::Io { errno, .. }) if errno == Errno::NOENT.raw_os_error() => {
                return Ok((ExpectedWorkspaceBaseV1::Absent, None));
            }
            Err(error) => return Err(error),
        };
        match inspect_leaf(&resolved.parent, &resolved.leaf)? {
            ObservedLeaf::Absent => Ok((ExpectedWorkspaceBaseV1::Absent, None)),
            ObservedLeaf::File(observed) => Ok((
                ExpectedWorkspaceBaseV1::Existing {
                    identity: observed.identity,
                    content: observed.content,
                },
                Some(observed.bytes),
            )),
        }
    }

    pub fn auxiliary_entry_name(&self, record: &ManagedMutationRecordV1) -> String {
        auxiliary_name(record)
    }

    pub fn apply_or_reconcile(
        &self,
        record: &ManagedMutationRecordV1,
        proposed: Option<&[u8]>,
        observer: &mut dyn FnMut(WorkspaceWriteStage),
    ) -> Result<WorkspaceApplyOutcome, WorkspaceFsError> {
        self.apply_with_stage(record, proposed, None, observer)
    }

    /// Resume an interrupted create only from its original staging file.
    pub fn resume_staged_create(
        &self,
        record: &ManagedMutationRecordV1,
        proposed: Option<&[u8]>,
        reviewed: &PlatformFileIdentityV1,
        observer: &mut dyn FnMut(WorkspaceWriteStage),
    ) -> Result<WorkspaceApplyOutcome, WorkspaceFsError> {
        if record.operation() != ManagedMutationOperation::Create {
            return Err(WorkspaceFsError::RecoveryRequired);
        }
        self.apply_with_stage(record, proposed, Some(reviewed), observer)
    }

    fn apply_with_stage(
        &self,
        record: &ManagedMutationRecordV1,
        proposed: Option<&[u8]>,
        reviewed_stage: Option<&PlatformFileIdentityV1>,
        observer: &mut dyn FnMut(WorkspaceWriteStage),
    ) -> Result<WorkspaceApplyOutcome, WorkspaceFsError> {
        self.validate_record(record)?;
        let proposed_reference = record.proposed();
        match (proposed_reference, proposed) {
            (Some(reference), Some(bytes)) => verify_bytes(reference, bytes)?,
            (None, None) => {}
            _ => return Err(WorkspaceFsError::ProposedContentCorrupt),
        }
        if record.operation() == ManagedMutationOperation::Move {
            return self.apply_move_or_reconcile(record, observer);
        }
        self.revalidate_root()?;
        observer(WorkspaceWriteStage::WorkspaceNamespaceValidated);
        let resolved = match record.operation() {
            ManagedMutationOperation::Create if reviewed_stage.is_none() => {
                self.resolve_parent_for_create(record.relative_target())?
            }
            ManagedMutationOperation::Create
            | ManagedMutationOperation::Replace
            | ManagedMutationOperation::Delete => self.resolve_parent(record.relative_target())?,
            ManagedMutationOperation::Move => unreachable!("Move uses two-path apply"),
        };
        observer(WorkspaceWriteStage::ParentDirectoryResolved);
        let original_parent_identity = directory_identity_tuple(&resolved.parent)?;
        let aux = auxiliary_name(record);
        let existing = self.classify_existing_operation(record, &resolved, &aux)?;
        if reviewed_stage.is_some() && existing != ExistingOperation::Staged {
            return Ok(WorkspaceApplyOutcome::RecoveryRequired);
        }
        if matches!(
            existing,
            ExistingOperation::Applied | ExistingOperation::CreatePublicationAmbiguous
        ) {
            fsync(&resolved.parent).map_err(|_| WorkspaceFsError::DirectoryDurabilityUnknown)?;
            observer(WorkspaceWriteStage::TargetDirectorySynced);
            let current =
                self.revalidate_parent(record.relative_target(), original_parent_identity)?;
            if !self.applied_shape_matches(record, &current, &aux)? {
                return Ok(WorkspaceApplyOutcome::RecoveryRequired);
            }
            observer(WorkspaceWriteStage::FinalTargetVerified);
            return Ok(if existing == ExistingOperation::Applied {
                WorkspaceApplyOutcome::DurablyApplied
            } else {
                WorkspaceApplyOutcome::RecoveryRequired
            });
        }
        let observed = inspect_leaf(&resolved.parent, &resolved.leaf)?;
        if !matches_expected(record.expected_base(), &observed) {
            return Ok(WorkspaceApplyOutcome::Conflict);
        }
        let proposed_permissions = match record.operation() {
            ManagedMutationOperation::Create | ManagedMutationOperation::Replace => {
                Some(proposed_permissions(record)?)
            }
            ManagedMutationOperation::Delete => None,
            ManagedMutationOperation::Move => unreachable!("Move has no proposed permissions"),
        };
        observer(WorkspaceWriteStage::ExpectedBaseValidated);

        let staged_identity = match record.operation() {
            ManagedMutationOperation::Create | ManagedMutationOperation::Replace => {
                let reference = proposed_reference.expect("validated proposed reference exists");
                Some(if existing == ExistingOperation::Staged {
                    self.sync_existing_staging(
                        &resolved.parent,
                        &aux,
                        reference,
                        reviewed_stage,
                        proposed_permissions,
                        observer,
                    )?
                } else {
                    self.create_staging(
                        &resolved.parent,
                        &aux,
                        proposed.expect("validated proposed bytes exist"),
                        reference,
                        proposed_permissions,
                        observer,
                    )?
                })
            }
            ManagedMutationOperation::Delete => {
                if leaf_exists(&resolved.parent, &aux)? {
                    return Err(WorkspaceFsError::AuxiliaryNameCollision);
                }
                None
            }
            ManagedMutationOperation::Move => unreachable!("Move has no staging entry"),
        };

        let re_resolved =
            self.revalidate_parent(record.relative_target(), original_parent_identity)?;
        if !matches_expected(
            record.expected_base(),
            &inspect_leaf(&re_resolved.parent, &re_resolved.leaf)?,
        ) {
            return Ok(WorkspaceApplyOutcome::Conflict);
        }
        observer(WorkspaceWriteStage::BeforeTargetPublish);
        let publish_parent =
            self.revalidate_parent(record.relative_target(), original_parent_identity)?;
        if !matches_expected(
            record.expected_base(),
            &inspect_leaf(&publish_parent.parent, &publish_parent.leaf)?,
        ) {
            return Ok(WorkspaceApplyOutcome::Conflict);
        }
        if let (Some(identity), Some(reference)) = (staged_identity.as_ref(), proposed_reference) {
            let staged = inspect_leaf(&publish_parent.parent, &aux)?;
            if !matches_staged_identity(&staged, identity, reference) {
                return Ok(WorkspaceApplyOutcome::RecoveryRequired);
            }
        }

        let flags = match record.operation() {
            ManagedMutationOperation::Create | ManagedMutationOperation::Delete => {
                RenameFlags::NOREPLACE
            }
            ManagedMutationOperation::Replace => RenameFlags::EXCHANGE,
            ManagedMutationOperation::Move => unreachable!("Move uses RENAME_NOREPLACE"),
        };
        let rename = match record.operation() {
            ManagedMutationOperation::Create | ManagedMutationOperation::Replace => renameat_with(
                &publish_parent.parent,
                aux.as_str(),
                &publish_parent.parent,
                publish_parent.leaf.as_str(),
                flags,
            ),
            ManagedMutationOperation::Delete => renameat_with(
                &publish_parent.parent,
                publish_parent.leaf.as_str(),
                &publish_parent.parent,
                aux.as_str(),
                flags,
            ),
            ManagedMutationOperation::Move => unreachable!("Move uses two parent handles"),
        };
        rename.map_err(map_publication_error)?;
        observer(WorkspaceWriteStage::TargetAtomicallyPublished);
        fsync(&publish_parent.parent).map_err(|_| WorkspaceFsError::DirectoryDurabilityUnknown)?;
        observer(WorkspaceWriteStage::TargetDirectorySynced);

        let committed_parent =
            self.revalidate_parent(record.relative_target(), original_parent_identity)?;
        if !self.applied_shape_matches(record, &committed_parent, &aux)? {
            return Ok(WorkspaceApplyOutcome::RecoveryRequired);
        }
        if let (Some(identity), Some(reference)) = (staged_identity.as_ref(), proposed_reference) {
            let target = inspect_leaf(&committed_parent.parent, &committed_parent.leaf)?;
            if !matches_staged_identity(&target, identity, reference) {
                return Ok(WorkspaceApplyOutcome::RecoveryRequired);
            }
        }
        observer(WorkspaceWriteStage::FinalTargetVerified);
        Ok(WorkspaceApplyOutcome::DurablyApplied)
    }

    pub fn finalize_or_reconcile(
        &self,
        record: &ManagedMutationRecordV1,
        observer: &mut dyn FnMut(WorkspaceWriteStage),
    ) -> Result<WorkspaceFinalizeOutcome, WorkspaceFsError> {
        self.validate_record(record)?;
        if record.operation() == ManagedMutationOperation::Move {
            return self.finalize_move_or_reconcile(record, observer);
        }
        self.revalidate_root()?;
        let resolved = self.resolve_parent(record.relative_target())?;
        let original_parent_identity = directory_identity_tuple(&resolved.parent)?;
        let aux = auxiliary_name(record);
        match record.operation() {
            ManagedMutationOperation::Create => {
                if target_matches_reference(&resolved.parent, &resolved.leaf, record)? {
                    observer(WorkspaceWriteStage::FinalTargetVerified);
                    fsync(&resolved.parent)
                        .map_err(|_| WorkspaceFsError::DirectoryDurabilityUnknown)?;
                    observer(WorkspaceWriteStage::FinalizationDirectorySynced);
                    let current =
                        self.revalidate_parent(record.relative_target(), original_parent_identity)?;
                    if !target_matches_reference(&current.parent, &current.leaf, record)? {
                        return Ok(WorkspaceFinalizeOutcome::RecoveryRequired);
                    }
                    Ok(WorkspaceFinalizeOutcome::Finalized)
                } else {
                    Ok(WorkspaceFinalizeOutcome::RecoveryRequired)
                }
            }
            ManagedMutationOperation::Replace => {
                if !target_matches_reference(&resolved.parent, &resolved.leaf, record)? {
                    return Ok(WorkspaceFinalizeOutcome::RecoveryRequired);
                }
                observer(WorkspaceWriteStage::FinalTargetVerified);
                self.remove_exact_aux(record, &resolved, original_parent_identity, &aux, observer)
            }
            ManagedMutationOperation::Delete => {
                if !matches!(
                    inspect_leaf(&resolved.parent, &resolved.leaf)?,
                    ObservedLeaf::Absent
                ) {
                    return Ok(WorkspaceFinalizeOutcome::RecoveryRequired);
                }
                observer(WorkspaceWriteStage::FinalTargetVerified);
                self.remove_exact_aux(record, &resolved, original_parent_identity, &aux, observer)
            }
            ManagedMutationOperation::Move => unreachable!("Move uses two-path finalization"),
        }
    }

    fn apply_move_or_reconcile(
        &self,
        record: &ManagedMutationRecordV1,
        observer: &mut dyn FnMut(WorkspaceWriteStage),
    ) -> Result<WorkspaceApplyOutcome, WorkspaceFsError> {
        self.revalidate_root()?;
        observer(WorkspaceWriteStage::WorkspaceNamespaceValidated);

        let destination_path = record
            .move_destination()
            .expect("validated Move record has a destination");
        let source_parent = self.resolve_parent(record.relative_target())?;
        let initial_source = inspect_leaf(&source_parent.parent, &source_parent.leaf)?;
        let source_is_expected = matches_expected(record.expected_base(), &initial_source);
        let destination_parent = if source_is_expected {
            // Destination directories are the only optional parents for Move. The caller
            // reaches this method after the durable effect barrier, and the existing helper
            // durably creates each missing component without leaving its anchored namespace.
            self.resolve_parent_for_create(destination_path)?
        } else {
            match self.resolve_parent(destination_path) {
                Ok(parent) => parent,
                Err(WorkspaceFsError::Io { errno, .. }) if errno == Errno::NOENT.raw_os_error() => {
                    return Ok(if matches!(initial_source, ObservedLeaf::Absent) {
                        WorkspaceApplyOutcome::RecoveryRequired
                    } else {
                        WorkspaceApplyOutcome::Conflict
                    });
                }
                Err(error) => return Err(error),
            }
        };
        observer(WorkspaceWriteStage::ParentDirectoryResolved);

        let source_parent_identity = directory_identity_tuple(&source_parent.parent)?;
        let destination_parent_identity = directory_identity_tuple(&destination_parent.parent)?;
        let source = inspect_leaf(&source_parent.parent, &source_parent.leaf)?;
        let mut destination = inspect_leaf(&destination_parent.parent, &destination_parent.leaf)?;
        if move_post_shape_matches(record.expected_base(), &source, &destination) {
            if !sync_move_file(record.expected_base(), &mut destination, true, observer)? {
                return Ok(WorkspaceApplyOutcome::RecoveryRequired);
            }
            let (current_source, current_destination) = self.revalidate_move_parents(
                record,
                source_parent_identity,
                destination_parent_identity,
            )?;
            if !self.move_post_shape_matches_at(record, &current_source, &current_destination)? {
                return Ok(WorkspaceApplyOutcome::RecoveryRequired);
            }
            self.sync_move_parents(
                &current_source,
                source_parent_identity,
                &current_destination,
                destination_parent_identity,
            )?;
            observer(WorkspaceWriteStage::TargetDirectorySynced);
            let (current_source, current_destination) = self.revalidate_move_parents(
                record,
                source_parent_identity,
                destination_parent_identity,
            )?;
            if !self.move_post_shape_matches_at(record, &current_source, &current_destination)? {
                return Ok(WorkspaceApplyOutcome::RecoveryRequired);
            }
            observer(WorkspaceWriteStage::FinalTargetVerified);
            return Ok(WorkspaceApplyOutcome::DurablyApplied);
        }
        if !move_pre_shape_matches(record.expected_base(), &source, &destination) {
            return Ok(if matches!(source, ObservedLeaf::Absent) {
                WorkspaceApplyOutcome::RecoveryRequired
            } else {
                WorkspaceApplyOutcome::Conflict
            });
        }
        observer(WorkspaceWriteStage::ExpectedBaseValidated);

        let (validated_source_parent, validated_destination_parent) = self
            .revalidate_move_parents(record, source_parent_identity, destination_parent_identity)?;
        let source = inspect_leaf(
            &validated_source_parent.parent,
            &validated_source_parent.leaf,
        )?;
        let destination = inspect_leaf(
            &validated_destination_parent.parent,
            &validated_destination_parent.leaf,
        )?;
        if !move_pre_shape_matches(record.expected_base(), &source, &destination) {
            return self.move_changed_before_publication(
                record,
                observer,
                source_parent_identity,
                &validated_destination_parent,
                &source,
                &destination,
            );
        }

        observer(WorkspaceWriteStage::BeforeTargetPublish);
        let (publish_source_parent, publish_destination_parent) = self.revalidate_move_parents(
            record,
            source_parent_identity,
            destination_parent_identity,
        )?;
        let mut source = inspect_leaf(&publish_source_parent.parent, &publish_source_parent.leaf)?;
        let destination = inspect_leaf(
            &publish_destination_parent.parent,
            &publish_destination_parent.leaf,
        )?;
        if !move_pre_shape_matches(record.expected_base(), &source, &destination) {
            return self.move_changed_before_publication(
                record,
                observer,
                source_parent_identity,
                &publish_destination_parent,
                &source,
                &destination,
            );
        }

        // Persist the observed file before its only name is moved. Directory fsyncs below
        // persist the two names, but cannot make previously dirty file data durable.
        if !sync_move_file(record.expected_base(), &mut source, false, observer)? {
            return Ok(WorkspaceApplyOutcome::Conflict);
        }
        let (synced_source_parent, synced_destination_parent) = self.revalidate_move_parents(
            record,
            source_parent_identity,
            destination_parent_identity,
        )?;
        let source = inspect_leaf(&synced_source_parent.parent, &synced_source_parent.leaf)?;
        let destination = inspect_leaf(
            &synced_destination_parent.parent,
            &synced_destination_parent.leaf,
        )?;
        if !move_pre_shape_matches(record.expected_base(), &source, &destination) {
            return self.move_changed_before_publication(
                record,
                observer,
                source_parent_identity,
                &synced_destination_parent,
                &source,
                &destination,
            );
        }

        match renameat_with(
            &publish_source_parent.parent,
            publish_source_parent.leaf.as_str(),
            &publish_destination_parent.parent,
            publish_destination_parent.leaf.as_str(),
            RenameFlags::NOREPLACE,
        ) {
            Ok(()) => {}
            Err(Errno::EXIST) => return Ok(WorkspaceApplyOutcome::Conflict),
            Err(error) => return Err(map_publication_error(error)),
        }
        observer(WorkspaceWriteStage::TargetAtomicallyPublished);
        self.sync_move_parents(
            &publish_source_parent,
            source_parent_identity,
            &publish_destination_parent,
            destination_parent_identity,
        )?;
        observer(WorkspaceWriteStage::TargetDirectorySynced);

        let (committed_source_parent, committed_destination_parent) = self
            .revalidate_move_parents(record, source_parent_identity, destination_parent_identity)?;
        if !self.move_post_shape_matches_at(
            record,
            &committed_source_parent,
            &committed_destination_parent,
        )? {
            return Ok(WorkspaceApplyOutcome::RecoveryRequired);
        }
        observer(WorkspaceWriteStage::FinalTargetVerified);
        Ok(WorkspaceApplyOutcome::DurablyApplied)
    }

    fn move_changed_before_publication(
        &self,
        record: &ManagedMutationRecordV1,
        observer: &mut dyn FnMut(WorkspaceWriteStage),
        source_parent_identity: [u64; 5],
        destination_parent: &ResolvedParent,
        source: &ObservedLeaf,
        destination: &ObservedLeaf,
    ) -> Result<WorkspaceApplyOutcome, WorkspaceFsError> {
        let destination_parent_identity = directory_identity_tuple(&destination_parent.parent)?;
        if move_post_shape_matches(record.expected_base(), source, destination) {
            let mut current_destination =
                inspect_leaf(&destination_parent.parent, &destination_parent.leaf)?;
            if !move_post_shape_matches(record.expected_base(), source, &current_destination)
                || !sync_move_file(
                    record.expected_base(),
                    &mut current_destination,
                    true,
                    observer,
                )?
            {
                return Ok(WorkspaceApplyOutcome::RecoveryRequired);
            }
            let (current_source, current_destination) = self.revalidate_move_parents(
                record,
                source_parent_identity,
                destination_parent_identity,
            )?;
            if self.move_post_shape_matches_at(record, &current_source, &current_destination)? {
                self.sync_move_parents(
                    &current_source,
                    source_parent_identity,
                    &current_destination,
                    destination_parent_identity,
                )?;
                observer(WorkspaceWriteStage::TargetDirectorySynced);
                let (current_source, current_destination) = self.revalidate_move_parents(
                    record,
                    source_parent_identity,
                    destination_parent_identity,
                )?;
                if !self.move_post_shape_matches_at(
                    record,
                    &current_source,
                    &current_destination,
                )? {
                    return Ok(WorkspaceApplyOutcome::RecoveryRequired);
                }
                observer(WorkspaceWriteStage::FinalTargetVerified);
                return Ok(WorkspaceApplyOutcome::DurablyApplied);
            }
            return Ok(WorkspaceApplyOutcome::RecoveryRequired);
        }
        Ok(if matches!(source, ObservedLeaf::Absent) {
            WorkspaceApplyOutcome::RecoveryRequired
        } else {
            WorkspaceApplyOutcome::Conflict
        })
    }

    fn finalize_move_or_reconcile(
        &self,
        record: &ManagedMutationRecordV1,
        observer: &mut dyn FnMut(WorkspaceWriteStage),
    ) -> Result<WorkspaceFinalizeOutcome, WorkspaceFsError> {
        self.revalidate_root()?;
        let destination_path = record
            .move_destination()
            .expect("validated Move record has a destination");
        let source_parent = match self.resolve_parent(record.relative_target()) {
            Ok(parent) => parent,
            Err(WorkspaceFsError::Io { errno, .. }) if errno == Errno::NOENT.raw_os_error() => {
                return Ok(WorkspaceFinalizeOutcome::RecoveryRequired);
            }
            Err(error) => return Err(error),
        };
        let destination_parent = match self.resolve_parent(destination_path) {
            Ok(parent) => parent,
            Err(WorkspaceFsError::Io { errno, .. }) if errno == Errno::NOENT.raw_os_error() => {
                return Ok(WorkspaceFinalizeOutcome::RecoveryRequired);
            }
            Err(error) => return Err(error),
        };
        let source_parent_identity = directory_identity_tuple(&source_parent.parent)?;
        let destination_parent_identity = directory_identity_tuple(&destination_parent.parent)?;
        let source = inspect_leaf(&source_parent.parent, &source_parent.leaf)?;
        let mut destination = inspect_leaf(&destination_parent.parent, &destination_parent.leaf)?;
        if !move_post_shape_matches(record.expected_base(), &source, &destination)
            || !sync_move_file(record.expected_base(), &mut destination, true, observer)?
        {
            return Ok(WorkspaceFinalizeOutcome::RecoveryRequired);
        }
        let (verified_source, verified_destination) = self.revalidate_move_parents(
            record,
            source_parent_identity,
            destination_parent_identity,
        )?;
        if !self.move_post_shape_matches_at(record, &verified_source, &verified_destination)? {
            return Ok(WorkspaceFinalizeOutcome::RecoveryRequired);
        }
        observer(WorkspaceWriteStage::FinalTargetVerified);
        self.sync_move_parents(
            &verified_source,
            source_parent_identity,
            &verified_destination,
            destination_parent_identity,
        )?;
        observer(WorkspaceWriteStage::FinalizationDirectorySynced);
        let (current_source, current_destination) = self.revalidate_move_parents(
            record,
            source_parent_identity,
            destination_parent_identity,
        )?;
        if !self.move_post_shape_matches_at(record, &current_source, &current_destination)? {
            return Ok(WorkspaceFinalizeOutcome::RecoveryRequired);
        }
        Ok(WorkspaceFinalizeOutcome::Finalized)
    }

    fn revalidate_move_parents(
        &self,
        record: &ManagedMutationRecordV1,
        source_parent_identity: [u64; 5],
        destination_parent_identity: [u64; 5],
    ) -> Result<(ResolvedParent, ResolvedParent), WorkspaceFsError> {
        let destination_path = record
            .move_destination()
            .expect("validated Move record has a destination");
        Ok((
            self.revalidate_parent(record.relative_target(), source_parent_identity)?,
            self.revalidate_parent(destination_path, destination_parent_identity)?,
        ))
    }

    fn move_post_shape_matches_at(
        &self,
        record: &ManagedMutationRecordV1,
        source_parent: &ResolvedParent,
        destination_parent: &ResolvedParent,
    ) -> Result<bool, WorkspaceFsError> {
        let source = inspect_leaf(&source_parent.parent, &source_parent.leaf)?;
        let destination = inspect_leaf(&destination_parent.parent, &destination_parent.leaf)?;
        Ok(move_post_shape_matches(
            record.expected_base(),
            &source,
            &destination,
        ))
    }

    fn sync_move_parents(
        &self,
        source_parent: &ResolvedParent,
        source_parent_identity: [u64; 5],
        destination_parent: &ResolvedParent,
        destination_parent_identity: [u64; 5],
    ) -> Result<(), WorkspaceFsError> {
        fsync(&source_parent.parent).map_err(|_| WorkspaceFsError::DirectoryDurabilityUnknown)?;
        if source_parent_identity != destination_parent_identity {
            fsync(&destination_parent.parent)
                .map_err(|_| WorkspaceFsError::DirectoryDurabilityUnknown)?;
        }
        Ok(())
    }

    fn validate_record(&self, record: &ManagedMutationRecordV1) -> Result<(), WorkspaceFsError> {
        if record.workspace_id() != self.binding.workspace_id() {
            return Err(WorkspaceFsError::WorkspaceBindingMismatch);
        }
        validate_policy_path(record.relative_target())?;
        if let Some(destination) = record.move_destination() {
            validate_policy_path(destination)?;
        }
        Ok(())
    }

    fn revalidate_root(&self) -> Result<(), WorkspaceFsError> {
        let named: File = open(
            &self.root_path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|_| WorkspaceFsError::WorkspaceRootChanged)?
        .into();
        let named_stat = fstat(&named).map_err(|_| WorkspaceFsError::WorkspaceRootChanged)?;
        validate_directory(&named_stat)?;
        let anchored_stat =
            fstat(&self.root).map_err(|_| WorkspaceFsError::WorkspaceRootChanged)?;
        if (named_stat.st_dev, named_stat.st_ino) != self.root_dev_ino
            || (anchored_stat.st_dev, anchored_stat.st_ino) != self.root_dev_ino
            || mount_id(&named)? != self.root_mount_id
            || mount_id(&self.root)? != self.root_mount_id
            || root_platform_identity(&anchored_stat)? != *self.binding.root_identity()
        {
            return Err(WorkspaceFsError::WorkspaceRootChanged);
        }
        Ok(())
    }

    fn revalidate_parent(
        &self,
        target: &WorkspaceRelativePathV1,
        expected_identity: [u64; 5],
    ) -> Result<ResolvedParent, WorkspaceFsError> {
        self.revalidate_root()?;
        let resolved = self.resolve_parent(target)?;
        if directory_identity_tuple(&resolved.parent)? != expected_identity {
            return Err(WorkspaceFsError::ParentNamespaceChanged);
        }
        Ok(resolved)
    }

    fn resolve_parent(
        &self,
        target: &WorkspaceRelativePathV1,
    ) -> Result<ResolvedParent, WorkspaceFsError> {
        validate_policy_path(target)?;
        let (parent_path, leaf) = target
            .as_str()
            .rsplit_once('/')
            .map_or((".", target.as_str()), |(parent, leaf)| (parent, leaf));
        let parent: File = openat2(
            &self.root,
            parent_path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
            SAFE_RESOLVE,
        )
        .map_err(|error| {
            if error == Errno::NOTDIR {
                map_not_directory_resolution(&self.root, parent_path, "resolve Workspace parent")
            } else {
                map_resolution_error("resolve Workspace parent", error)
            }
        })?
        .into();
        let stat = fstat(&parent).map_err(|error| syscall("stat Workspace parent", error))?;
        validate_directory(&stat)?;
        let root_stat = fstat(&self.root).map_err(|error| syscall("stat Workspace root", error))?;
        if stat.st_dev != root_stat.st_dev || mount_id(&parent)? != self.root_mount_id {
            return Err(WorkspaceFsError::CrossDevice);
        }
        Ok(ResolvedParent {
            parent,
            leaf: leaf.to_owned(),
        })
    }

    fn resolve_parent_for_create(
        &self,
        target: &WorkspaceRelativePathV1,
    ) -> Result<ResolvedParent, WorkspaceFsError> {
        validate_policy_path(target)?;
        let (parent_path, leaf) = target
            .as_str()
            .rsplit_once('/')
            .map_or((".", target.as_str()), |(parent, leaf)| (parent, leaf));
        let root_stat = fstat(&self.root).map_err(|error| syscall("stat Workspace root", error))?;
        let mut parent = self
            .root
            .try_clone()
            .map_err(|error| WorkspaceFsError::Io {
                operation: "clone Workspace root directory",
                errno: error.raw_os_error().unwrap_or(-1),
            })?;

        if parent_path != "." {
            for component in parent_path.split('/') {
                let next = match openat2(
                    &parent,
                    component,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                    Mode::empty(),
                    SAFE_RESOLVE,
                ) {
                    Ok(next) => next.into(),
                    Err(Errno::NOENT) => {
                        match mkdirat(&parent, component, Mode::RUSR | Mode::WUSR | Mode::XUSR) {
                            Ok(()) | Err(Errno::EXIST) => {
                                fsync(&parent)
                                    .map_err(|_| WorkspaceFsError::DirectoryDurabilityUnknown)?;
                            }
                            Err(error) => {
                                return Err(map_resolution_error(
                                    "create missing Workspace parent",
                                    error,
                                ));
                            }
                        }
                        openat2(
                            &parent,
                            component,
                            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                            Mode::empty(),
                            SAFE_RESOLVE,
                        )
                        .map_err(|error| {
                            if error == Errno::NOTDIR {
                                map_not_directory_entry(
                                    &parent,
                                    component,
                                    "resolve created Workspace parent",
                                )
                            } else {
                                map_resolution_error("resolve created Workspace parent", error)
                            }
                        })?
                        .into()
                    }
                    Err(error) => {
                        return Err(if error == Errno::NOTDIR {
                            map_not_directory_entry(&parent, component, "resolve Workspace parent")
                        } else {
                            map_resolution_error("resolve Workspace parent", error)
                        });
                    }
                };
                let stat = fstat(&next).map_err(|error| syscall("stat Workspace parent", error))?;
                validate_directory(&stat)?;
                if stat.st_dev != root_stat.st_dev || mount_id(&next)? != self.root_mount_id {
                    return Err(WorkspaceFsError::CrossDevice);
                }
                parent = next;
            }
        }

        Ok(ResolvedParent {
            parent,
            leaf: leaf.to_owned(),
        })
    }

    fn create_staging(
        &self,
        parent: &File,
        aux: &str,
        bytes: &[u8],
        reference: &CasBlobReferenceV1,
        permissions: Option<Mode>,
        observer: &mut dyn FnMut(WorkspaceWriteStage),
    ) -> Result<PlatformFileIdentityV1, WorkspaceFsError> {
        let owned = openat2(
            parent,
            aux,
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::RUSR | Mode::WUSR,
            SAFE_RESOLVE,
        )
        .map_err(|error| {
            if error == Errno::EXIST {
                WorkspaceFsError::AuxiliaryNameCollision
            } else {
                map_resolution_error("create managed mutation stage", error)
            }
        })?;
        let mut stage: File = owned.into();
        observer(WorkspaceWriteStage::StagingFileCreated);
        stage
            .write_all(bytes)
            .map_err(|error| WorkspaceFsError::Io {
                operation: "write managed mutation stage",
                errno: error.raw_os_error().unwrap_or(-1),
            })?;
        observer(WorkspaceWriteStage::StagingContentWritten);
        if let Some(permissions) = permissions {
            fchmod(&stage, permissions)
                .map_err(|error| syscall("set managed mutation stage permissions", error))?;
        }
        stage.sync_all().map_err(|error| WorkspaceFsError::Io {
            operation: "sync managed mutation stage",
            errno: error.raw_os_error().unwrap_or(-1),
        })?;
        observer(WorkspaceWriteStage::StagingFileSynced);
        stage
            .seek(SeekFrom::Start(0))
            .map_err(|error| WorkspaceFsError::Io {
                operation: "rewind managed mutation stage",
                errno: error.raw_os_error().unwrap_or(-1),
            })?;
        let observed = read_bounded(&mut stage)?;
        verify_bytes(reference, &observed)?;
        observer(WorkspaceWriteStage::StagingContentVerified);
        fsync(parent).map_err(|_| WorkspaceFsError::DirectoryDurabilityUnknown)?;
        observer(WorkspaceWriteStage::StagingDirectorySynced);
        let stat =
            fstat(&stage).map_err(|error| syscall("restat managed mutation stage", error))?;
        validate_regular(&stat)?;
        platform_identity(&stage, &stat)
    }

    fn sync_existing_staging(
        &self,
        parent: &File,
        aux: &str,
        reference: &CasBlobReferenceV1,
        reviewed_stage: Option<&PlatformFileIdentityV1>,
        permissions: Option<Mode>,
        observer: &mut dyn FnMut(WorkspaceWriteStage),
    ) -> Result<PlatformFileIdentityV1, WorkspaceFsError> {
        let owned = openat2(
            parent,
            aux,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
            SAFE_RESOLVE,
        )
        .map_err(|error| map_resolution_error("reopen managed mutation stage", error))?;
        let mut stage: File = owned.into();
        let original =
            fstat(&stage).map_err(|error| syscall("stat managed mutation stage", error))?;
        validate_regular(&original)?;
        if let Some(expected) = reviewed_stage
            && &platform_identity(&stage, &original)? != expected
        {
            return Err(WorkspaceFsError::RecoveryRequired);
        }
        stage
            .seek(SeekFrom::Start(0))
            .map_err(|error| WorkspaceFsError::Io {
                operation: "rewind managed mutation stage",
                errno: error.raw_os_error().unwrap_or(-1),
            })?;
        let bytes = read_bounded(&mut stage)?;
        verify_bytes(reference, &bytes)?;
        let after_read =
            fstat(&stage).map_err(|error| syscall("restat managed mutation stage", error))?;
        if identity_fields(&original) != identity_fields(&after_read) {
            return Err(WorkspaceFsError::RecoveryRequired);
        }
        if let Some(permissions) = permissions {
            fchmod(&stage, permissions)
                .map_err(|error| syscall("set recovered mutation stage permissions", error))?;
        }
        let before =
            fstat(&stage).map_err(|error| syscall("restat managed mutation stage", error))?;
        validate_regular(&before)?;
        stage.sync_all().map_err(|error| WorkspaceFsError::Io {
            operation: "sync recovered managed mutation stage",
            errno: error.raw_os_error().unwrap_or(-1),
        })?;
        observer(WorkspaceWriteStage::StagingFileSynced);
        let after =
            fstat(&stage).map_err(|error| syscall("restat managed mutation stage", error))?;
        if identity_fields(&before) != identity_fields(&after) {
            return Err(WorkspaceFsError::RecoveryRequired);
        }
        observer(WorkspaceWriteStage::StagingContentVerified);
        fsync(parent).map_err(|_| WorkspaceFsError::DirectoryDurabilityUnknown)?;
        observer(WorkspaceWriteStage::StagingDirectorySynced);
        platform_identity(&stage, &after)
    }

    fn classify_existing_operation(
        &self,
        record: &ManagedMutationRecordV1,
        resolved: &ResolvedParent,
        aux: &str,
    ) -> Result<ExistingOperation, WorkspaceFsError> {
        let target = inspect_leaf(&resolved.parent, &resolved.leaf)?;
        let aux_observed = inspect_leaf(&resolved.parent, aux)?;
        match record.operation() {
            ManagedMutationOperation::Create => {
                if target_matches_content(&target, record.proposed())
                    && matches!(aux_observed, ObservedLeaf::Absent)
                {
                    return Ok(ExistingOperation::CreatePublicationAmbiguous);
                }
                if matches_expected(record.expected_base(), &target)
                    && target_matches_content(&aux_observed, record.proposed())
                {
                    return Ok(ExistingOperation::Staged);
                }
            }
            ManagedMutationOperation::Replace => {
                if target_matches_content(&target, record.proposed())
                    && matches_displaced_expected(record.expected_base(), &aux_observed)
                {
                    return Ok(ExistingOperation::Applied);
                }
                if matches_expected(record.expected_base(), &target)
                    && target_matches_content(&aux_observed, record.proposed())
                {
                    return Ok(ExistingOperation::Staged);
                }
            }
            ManagedMutationOperation::Delete => {
                if matches!(target, ObservedLeaf::Absent)
                    && matches_displaced_expected(record.expected_base(), &aux_observed)
                {
                    return Ok(ExistingOperation::Applied);
                }
            }
            ManagedMutationOperation::Move => {
                return Err(WorkspaceFsError::RecoveryRequired);
            }
        }
        if !matches!(aux_observed, ObservedLeaf::Absent) {
            return Err(WorkspaceFsError::AuxiliaryNameCollision);
        }
        Ok(ExistingOperation::Fresh)
    }

    fn applied_shape_matches(
        &self,
        record: &ManagedMutationRecordV1,
        resolved: &ResolvedParent,
        aux: &str,
    ) -> Result<bool, WorkspaceFsError> {
        let target = inspect_leaf(&resolved.parent, &resolved.leaf)?;
        let auxiliary = inspect_leaf(&resolved.parent, aux)?;
        Ok(match record.operation() {
            ManagedMutationOperation::Create => {
                target_matches_record_result(&target, record)
                    && matches!(auxiliary, ObservedLeaf::Absent)
            }
            ManagedMutationOperation::Replace => {
                target_matches_record_result(&target, record)
                    && matches_displaced_expected(record.expected_base(), &auxiliary)
            }
            ManagedMutationOperation::Delete => {
                matches!(target, ObservedLeaf::Absent)
                    && matches_displaced_expected(record.expected_base(), &auxiliary)
            }
            ManagedMutationOperation::Move => false,
        })
    }

    fn finalized_shape_matches(
        &self,
        record: &ManagedMutationRecordV1,
        resolved: &ResolvedParent,
        aux: &str,
    ) -> Result<bool, WorkspaceFsError> {
        let target = inspect_leaf(&resolved.parent, &resolved.leaf)?;
        let auxiliary = inspect_leaf(&resolved.parent, aux)?;
        Ok(match record.operation() {
            ManagedMutationOperation::Create | ManagedMutationOperation::Replace => {
                target_matches_record_result(&target, record)
                    && matches!(auxiliary, ObservedLeaf::Absent)
            }
            ManagedMutationOperation::Delete => {
                matches!(target, ObservedLeaf::Absent) && matches!(auxiliary, ObservedLeaf::Absent)
            }
            ManagedMutationOperation::Move => false,
        })
    }

    fn remove_exact_aux(
        &self,
        record: &ManagedMutationRecordV1,
        resolved: &ResolvedParent,
        original_parent_identity: [u64; 5],
        aux: &str,
        observer: &mut dyn FnMut(WorkspaceWriteStage),
    ) -> Result<WorkspaceFinalizeOutcome, WorkspaceFsError> {
        let observed = inspect_leaf(&resolved.parent, aux)?;
        if matches!(observed, ObservedLeaf::Absent) {
            fsync(&resolved.parent).map_err(|_| WorkspaceFsError::DirectoryDurabilityUnknown)?;
            observer(WorkspaceWriteStage::FinalizationDirectorySynced);
            let current =
                self.revalidate_parent(record.relative_target(), original_parent_identity)?;
            if !self.finalized_shape_matches(record, &current, aux)? {
                return Ok(WorkspaceFinalizeOutcome::RecoveryRequired);
            }
            return Ok(WorkspaceFinalizeOutcome::AlreadyFinalized);
        }
        if !matches_displaced_expected(record.expected_base(), &observed) {
            return Ok(WorkspaceFinalizeOutcome::RecoveryRequired);
        }
        observer(WorkspaceWriteStage::SupersededEntryVerified);
        let current = self.revalidate_parent(record.relative_target(), original_parent_identity)?;
        let observed_after_callback = inspect_leaf(&current.parent, aux)?;
        if !matches_displaced_expected(record.expected_base(), &observed_after_callback) {
            return Ok(WorkspaceFinalizeOutcome::RecoveryRequired);
        }
        unlinkat(&current.parent, aux, AtFlags::empty()).map_err(|error| {
            if error == Errno::NOENT {
                WorkspaceFsError::RecoveryRequired
            } else {
                syscall("remove managed mutation auxiliary", error)
            }
        })?;
        observer(WorkspaceWriteStage::SupersededEntryRemoved);
        fsync(&current.parent).map_err(|_| WorkspaceFsError::DirectoryDurabilityUnknown)?;
        observer(WorkspaceWriteStage::FinalizationDirectorySynced);
        let final_parent =
            self.revalidate_parent(record.relative_target(), original_parent_identity)?;
        if !self.finalized_shape_matches(record, &final_parent, aux)? {
            return Ok(WorkspaceFinalizeOutcome::RecoveryRequired);
        }
        Ok(WorkspaceFinalizeOutcome::Finalized)
    }
}

struct ResolvedParent {
    parent: File,
    leaf: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExistingOperation {
    Fresh,
    Staged,
    Applied,
    CreatePublicationAmbiguous,
}

#[derive(Debug)]
enum ObservedLeaf {
    Absent,
    File(ObservedFile),
}

#[derive(Debug)]
struct ObservedFile {
    file: File,
    identity: PlatformFileIdentityV1,
    content: CasBlobReferenceV1,
    permissions: Mode,
    bytes: Vec<u8>,
}

fn validate_policy_path(target: &WorkspaceRelativePathV1) -> Result<(), WorkspaceFsError> {
    if target
        .as_str()
        .split('/')
        .any(|component| component.eq_ignore_ascii_case(".git"))
    {
        return Err(WorkspaceFsError::GitMetadataDisallowed);
    }
    Ok(())
}

fn validate_directory(stat: &Stat) -> Result<(), WorkspaceFsError> {
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return Err(WorkspaceFsError::UnsafeFileType);
    }
    if stat.st_uid != geteuid().as_raw() || stat.st_mode & 0o022 != 0 {
        return Err(WorkspaceFsError::UnsafeOwnershipOrPermissions);
    }
    Ok(())
}

fn validate_regular(stat: &Stat) -> Result<(), WorkspaceFsError> {
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(WorkspaceFsError::UnsafeFileType);
    }
    if stat.st_nlink != 1 {
        return Err(WorkspaceFsError::HardlinkTargetDisallowed);
    }
    if stat.st_uid != geteuid().as_raw() {
        return Err(WorkspaceFsError::UnsafeOwnershipOrPermissions);
    }
    Ok(())
}

fn inspect_leaf(parent: &File, leaf: &str) -> Result<ObservedLeaf, WorkspaceFsError> {
    let owned = match openat2(
        parent,
        leaf,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
        SAFE_RESOLVE,
    ) {
        Ok(owned) => owned,
        Err(Errno::NOENT) => return Ok(ObservedLeaf::Absent),
        Err(error) => return Err(map_resolution_error("open Workspace target", error)),
    };
    let mut file: File = owned.into();
    let before = fstat(&file).map_err(|error| syscall("stat Workspace target", error))?;
    validate_regular(&before)?;
    if u64::try_from(before.st_size).unwrap_or(u64::MAX) > MAX_MANAGED_BLOB_BYTES {
        return Err(WorkspaceFsError::FileTooLarge);
    }
    let bytes = read_bounded(&mut file)?;
    let after = fstat(&file).map_err(|error| syscall("restat Workspace target", error))?;
    if identity_fields(&before) != identity_fields(&after)
        || u64::try_from(bytes.len()).unwrap_or(u64::MAX)
            != u64::try_from(after.st_size).unwrap_or(u64::MAX)
    {
        return Err(WorkspaceFsError::ExpectedBaseConflict);
    }
    let digest = sha256(&bytes);
    let identity = platform_identity(&file, &after)?;
    let content = CasBlobReferenceV1::new(
        digest,
        u64::try_from(bytes.len()).expect("bounded Workspace file fits u64"),
        "application/octet-stream",
        CasSensitivity::Workspace,
    )
    .expect("fixed media type and bounded bytes form a valid reference");
    Ok(ObservedLeaf::File(ObservedFile {
        file,
        identity,
        permissions: ordinary_permissions(&after),
        content,
        bytes,
    }))
}

fn sync_move_file(
    expected: &ExpectedWorkspaceBaseV1,
    observed: &mut ObservedLeaf,
    moved: bool,
    observer: &mut dyn FnMut(WorkspaceWriteStage),
) -> Result<bool, WorkspaceFsError> {
    let ExpectedWorkspaceBaseV1::Existing {
        identity: expected_identity,
        content: expected_content,
    } = expected
    else {
        return Ok(false);
    };
    let ObservedLeaf::File(observed) = observed else {
        return Ok(false);
    };
    let identity_matches = |identity: &PlatformFileIdentityV1| {
        if moved {
            stable_file_identity_matches(expected_identity, identity)
        } else {
            expected_identity == identity
        }
    };
    if !identity_matches(&observed.identity)
        || !references_match(expected_content, &observed.content)
    {
        return Ok(false);
    }

    let before = fstat(&observed.file).map_err(|error| syscall("stat Move file", error))?;
    validate_regular(&before)?;
    if !identity_matches(&platform_identity(&observed.file, &before)?) {
        return Ok(false);
    }
    observed
        .file
        .sync_all()
        .map_err(|error| WorkspaceFsError::Io {
            operation: "sync managed Move file",
            errno: error.raw_os_error().unwrap_or(-1),
        })?;
    let after_sync = fstat(&observed.file).map_err(|error| syscall("restat Move file", error))?;
    validate_regular(&after_sync)?;
    if !identity_matches(&platform_identity(&observed.file, &after_sync)?) {
        return Ok(false);
    }

    observed
        .file
        .seek(SeekFrom::Start(0))
        .map_err(|error| WorkspaceFsError::Io {
            operation: "rewind synced Move file",
            errno: error.raw_os_error().unwrap_or(-1),
        })?;
    let bytes = read_bounded(&mut observed.file)?;
    let after_read =
        fstat(&observed.file).map_err(|error| syscall("verify synced Move file", error))?;
    validate_regular(&after_read)?;
    if identity_fields(&after_sync) != identity_fields(&after_read)
        || !identity_matches(&platform_identity(&observed.file, &after_read)?)
        || u64::try_from(bytes.len()).unwrap_or(u64::MAX) != expected_content.size_bytes()
        || sha256(&bytes) != *expected_content.digest()
    {
        return Ok(false);
    }
    observer(WorkspaceWriteStage::MoveFileSynced);
    Ok(true)
}

fn ordinary_permissions(stat: &Stat) -> Mode {
    Mode::from_raw_mode(stat.st_mode) & (Mode::RWXU | Mode::RWXG | Mode::RWXO)
}

fn read_bounded(file: &mut File) -> Result<Vec<u8>, WorkspaceFsError> {
    let mut bytes = Vec::new();
    file.take(MAX_MANAGED_BLOB_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| WorkspaceFsError::Io {
            operation: "read Workspace file",
            errno: error.raw_os_error().unwrap_or(-1),
        })?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_MANAGED_BLOB_BYTES {
        return Err(WorkspaceFsError::FileTooLarge);
    }
    Ok(bytes)
}

fn matches_expected(expected: &ExpectedWorkspaceBaseV1, observed: &ObservedLeaf) -> bool {
    match (expected, observed) {
        (ExpectedWorkspaceBaseV1::Absent, ObservedLeaf::Absent) => true,
        (ExpectedWorkspaceBaseV1::Existing { identity, content }, ObservedLeaf::File(observed)) => {
            identity == &observed.identity && references_match(content, &observed.content)
        }
        _ => false,
    }
}

fn move_pre_shape_matches(
    expected: &ExpectedWorkspaceBaseV1,
    source: &ObservedLeaf,
    destination: &ObservedLeaf,
) -> bool {
    matches_expected(expected, source) && matches!(destination, ObservedLeaf::Absent)
}

fn move_post_shape_matches(
    expected: &ExpectedWorkspaceBaseV1,
    source: &ObservedLeaf,
    destination: &ObservedLeaf,
) -> bool {
    matches!(source, ObservedLeaf::Absent) && matches_displaced_expected(expected, destination)
}

fn matches_displaced_expected(expected: &ExpectedWorkspaceBaseV1, observed: &ObservedLeaf) -> bool {
    match (expected, observed) {
        (ExpectedWorkspaceBaseV1::Existing { identity, content }, ObservedLeaf::File(observed)) => {
            stable_file_identity_matches(identity, &observed.identity)
                && references_match(content, &observed.content)
        }
        _ => false,
    }
}

fn stable_file_identity_matches(
    expected: &PlatformFileIdentityV1,
    observed: &PlatformFileIdentityV1,
) -> bool {
    let Some(expected) = decode_identity(expected) else {
        return false;
    };
    let Some(observed) = decode_identity(observed) else {
        return false;
    };
    [0, 1, 4, 5, 6, 7, 8]
        .into_iter()
        .all(|index| expected[index] == observed[index])
}

fn decode_identity(identity: &PlatformFileIdentityV1) -> Option<[u64; 9]> {
    const PREFIX: &[u8] = b"linux-statx-v1\0";
    let bytes = identity.as_bytes();
    if bytes.len() != PREFIX.len() + 9 * 8 || !bytes.starts_with(PREFIX) {
        return None;
    }
    let mut values = [0_u64; 9];
    for (index, chunk) in bytes[PREFIX.len()..].chunks_exact(8).enumerate() {
        values[index] = u64::from_be_bytes(chunk.try_into().ok()?);
    }
    Some(values)
}

fn proposed_permissions(record: &ManagedMutationRecordV1) -> Result<Mode, WorkspaceFsError> {
    let permissions = match record.proposed_permissions() {
        Some(permissions) => permissions,
        None => match (record.operation(), record.expected_base()) {
            (ManagedMutationOperation::Create, _) => 0o600,
            (
                ManagedMutationOperation::Replace,
                ExpectedWorkspaceBaseV1::Existing { identity, .. },
            ) => ManagedWorkspace::ordinary_permissions_from_identity(identity)
                .ok_or(WorkspaceFsError::RecoveryRequired)?,
            _ => return Err(WorkspaceFsError::RecoveryRequired),
        },
    };
    Ok(Mode::from_raw_mode(permissions))
}

fn target_matches_record_result(observed: &ObservedLeaf, record: &ManagedMutationRecordV1) -> bool {
    let Ok(expected_permissions) = proposed_permissions(record) else {
        return false;
    };
    matches!(
        observed,
        ObservedLeaf::File(observed)
            if record.proposed().is_some_and(|reference| references_match(&observed.content, reference))
                && observed.permissions == expected_permissions
    )
}

fn target_matches_content(observed: &ObservedLeaf, expected: Option<&CasBlobReferenceV1>) -> bool {
    matches!(
        (observed, expected),
        (ObservedLeaf::File(observed), Some(expected))
            if references_match(&observed.content, expected)
    )
}

fn matches_staged_identity(
    observed: &ObservedLeaf,
    identity: &PlatformFileIdentityV1,
    reference: &CasBlobReferenceV1,
) -> bool {
    matches!(
        observed,
        ObservedLeaf::File(observed)
            if stable_file_identity_matches(identity, &observed.identity)
                && references_match(reference, &observed.content)
    )
}

fn target_matches_reference(
    parent: &File,
    leaf: &str,
    record: &ManagedMutationRecordV1,
) -> Result<bool, WorkspaceFsError> {
    Ok(target_matches_record_result(
        &inspect_leaf(parent, leaf)?,
        record,
    ))
}

fn references_match(left: &CasBlobReferenceV1, right: &CasBlobReferenceV1) -> bool {
    left.digest() == right.digest() && left.size_bytes() == right.size_bytes()
}

fn verify_bytes(reference: &CasBlobReferenceV1, bytes: &[u8]) -> Result<(), WorkspaceFsError> {
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) != reference.size_bytes()
        || sha256(bytes) != *reference.digest()
    {
        return Err(WorkspaceFsError::ProposedContentCorrupt);
    }
    Ok(())
}

fn auxiliary_name(record: &ManagedMutationRecordV1) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"skein-managed-workspace-aux-v1");
    hasher.update(record.mutation_id().as_str().as_bytes());
    let digest = hasher.finalize();
    let mut name = String::with_capacity(AUX_PREFIX.len() + 64);
    name.push_str(AUX_PREFIX);
    for byte in digest {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        name.push(char::from(HEX[usize::from(byte >> 4)]));
        name.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    name
}

fn platform_identity(file: &File, stat: &Stat) -> Result<PlatformFileIdentityV1, WorkspaceFsError> {
    let mut bytes = Vec::with_capacity(96);
    bytes.extend_from_slice(b"linux-statx-v1\0");
    for value in identity_fields(stat)
        .into_iter()
        .chain(std::iter::once(mount_id(file)?))
    {
        bytes.extend_from_slice(&value.to_be_bytes());
    }
    PlatformFileIdentityV1::new(bytes).map_err(|_| WorkspaceFsError::RecoveryRequired)
}

fn root_platform_identity(stat: &Stat) -> Result<PlatformFileIdentityV1, WorkspaceFsError> {
    // Mount identity confines this open handle; it is not a durable directory identity.
    let bytes = root_identity_bytes(
        stat.st_dev,
        stat.st_ino,
        u64::from(stat.st_mode),
        u64::from(stat.st_uid),
    );
    PlatformFileIdentityV1::new(bytes).map_err(|_| WorkspaceFsError::RecoveryRequired)
}

fn root_identity_bytes(device: u64, inode: u64, mode: u64, uid: u64) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(46);
    bytes.extend_from_slice(b"linux-root-v1\0");
    for value in [device, inode, mode, uid] {
        bytes.extend_from_slice(&value.to_be_bytes());
    }
    bytes
}

fn identity_fields(stat: &Stat) -> [u64; 8] {
    [
        stat.st_dev,
        stat.st_ino,
        stat.st_ctime as u64,
        stat.st_ctime_nsec,
        stat.st_size as u64,
        u64::from(stat.st_mode),
        stat.st_nlink,
        u64::from(stat.st_uid),
    ]
}

fn directory_identity_tuple(file: &File) -> Result<[u64; 5], WorkspaceFsError> {
    let stat = fstat(file).map_err(|error| syscall("stat directory handle", error))?;
    Ok([
        stat.st_dev,
        stat.st_ino,
        u64::from(stat.st_mode),
        u64::from(stat.st_uid),
        mount_id(file)?,
    ])
}

fn mount_id(file: &File) -> Result<u64, WorkspaceFsError> {
    let observed = statx(
        file,
        "",
        AtFlags::EMPTY_PATH | AtFlags::NO_AUTOMOUNT,
        StatxFlags::BASIC_STATS | StatxFlags::MNT_ID,
    )
    .map_err(|error| map_resolution_error("read filesystem mount identity", error))?;
    if observed.stx_mask & StatxFlags::MNT_ID.bits() == 0 {
        return Err(WorkspaceFsError::RequiredPrimitiveUnavailable);
    }
    Ok(observed.stx_mnt_id)
}

fn leaf_exists(parent: &File, leaf: &str) -> Result<bool, WorkspaceFsError> {
    match statat(parent, leaf, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Ok(true),
        Err(Errno::NOENT) => Ok(false),
        Err(error) => Err(syscall("inspect auxiliary entry", error)),
    }
}

fn sha256(bytes: &[u8]) -> Sha256Digest {
    let digest = Sha256::digest(bytes);
    let mut fixed = [0_u8; 32];
    fixed.copy_from_slice(&digest);
    Sha256Digest::from_bytes(fixed)
}

fn map_not_directory_entry(
    parent: &File,
    name: impl rustix::path::Arg + Copy,
    operation: &'static str,
) -> WorkspaceFsError {
    match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Symlink => {
            WorkspaceFsError::SymlinkOrMagicLinkDisallowed
        }
        Ok(_) => syscall(operation, Errno::NOTDIR),
        Err(error) => map_resolution_error(operation, error),
    }
}

fn map_not_directory_resolution(
    root: &File,
    path: &str,
    operation: &'static str,
) -> WorkspaceFsError {
    let mut parent = match root.try_clone() {
        Ok(parent) => parent,
        Err(error) => {
            return WorkspaceFsError::Io {
                operation: "duplicate anchored Workspace directory handle",
                errno: error.raw_os_error().unwrap_or(-1),
            };
        }
    };
    let components = path.split('/').collect::<Vec<_>>();
    for (index, component) in components.iter().enumerate() {
        let stat = match statat(&parent, *component, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(error) => return map_resolution_error(operation, error),
        };
        let kind = FileType::from_raw_mode(stat.st_mode);
        if kind == FileType::Symlink {
            return WorkspaceFsError::SymlinkOrMagicLinkDisallowed;
        }
        if kind != FileType::Directory || index + 1 == components.len() {
            return syscall(operation, Errno::NOTDIR);
        }
        parent = match openat2(
            &parent,
            *component,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
            SAFE_RESOLVE,
        ) {
            Ok(directory) => directory.into(),
            Err(error) => return map_resolution_error(operation, error),
        };
    }
    syscall(operation, Errno::NOTDIR)
}

fn map_resolution_error(operation: &'static str, error: Errno) -> WorkspaceFsError {
    match error {
        Errno::LOOP => WorkspaceFsError::SymlinkOrMagicLinkDisallowed,
        Errno::XDEV => WorkspaceFsError::CrossDevice,
        Errno::NOSYS | Errno::OPNOTSUPP | Errno::INVAL => {
            WorkspaceFsError::RequiredPrimitiveUnavailable
        }
        Errno::AGAIN => WorkspaceFsError::ParentNamespaceChanged,
        _ => syscall(operation, error),
    }
}

fn map_publication_error(error: Errno) -> WorkspaceFsError {
    match error {
        Errno::EXIST => WorkspaceFsError::ExpectedBaseConflict,
        Errno::XDEV => WorkspaceFsError::CrossDevice,
        Errno::NOSYS | Errno::OPNOTSUPP | Errno::INVAL => {
            WorkspaceFsError::RequiredPrimitiveUnavailable
        }
        _ => WorkspaceFsError::AtomicPublicationOutcomeUnknown,
    }
}

fn syscall(operation: &'static str, error: Errno) -> WorkspaceFsError {
    WorkspaceFsError::Io {
        operation,
        errno: error.raw_os_error(),
    }
}
