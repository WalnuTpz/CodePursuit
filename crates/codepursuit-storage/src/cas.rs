use codepursuit_core::{
    CasBlobReferenceV1, CasSensitivity, InvalidManagedMutation, MAX_MANAGED_BLOB_BYTES,
    Sha256Digest,
};
use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, RenameFlags, fstat, fsync, mkdirat, open, openat,
    renameat_with, statat, unlinkat,
};
use rustix::io::Errno;
use rustix::process::geteuid;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const CAS_LAYOUT_VERSION_V1: u16 = 1;
pub const CAS_DIGEST_ALGORITHM_V1: &str = "sha256";
pub const MAX_TOOL_OUTPUT_ARTIFACT_BYTES: usize = 512 * 1024;
const PENDING_PREFIX: &str = ".pending-v1-";
const STORE_MARKER: &str = "marker-v1";

/// Recognize a store that moved with its marker, without creating or binding it.
/// An unrelated file with the same name is not a store marker.
pub fn has_cas_marker(directory: &File) -> std::io::Result<bool> {
    let stat = match statat(directory, STORE_MARKER, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT) => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || !(1..=256).contains(&stat.st_size)
    {
        return Ok(false);
    }
    let mut marker = File::from(openat(
        directory,
        STORE_MARKER,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )?);
    match read_marker_contents(&mut marker).and_then(|text| parse_store_marker(&text)) {
        Ok(_) => Ok(true),
        Err(CasError::InvalidStoreMarker) => Ok(false),
        Err(error) => Err(std::io::Error::other(error)),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BlobRole {
    Proposed,
    Backup,
    Attachment,
    ToolOutput,
}

impl BlobRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Proposed => "proposed",
            Self::Backup => "backup",
            Self::Attachment => "attachment",
            Self::ToolOutput => "tool-output",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CasPublishStage {
    TemporaryFileSynced(BlobRole),
    BlobAtomicallyPublished(BlobRole),
    BlobDirectorySynced(BlobRole),
}

#[derive(Clone, PartialEq, Eq)]
pub struct MutationBlobInput {
    bytes: Vec<u8>,
    media_type: String,
    sensitivity: CasSensitivity,
}

impl std::fmt::Debug for MutationBlobInput {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MutationBlobInput")
            .field("size_bytes", &self.bytes.len())
            .field("media_type", &self.media_type)
            .field("sensitivity", &self.sensitivity)
            .field("bytes", &"<redacted>")
            .finish()
    }
}

impl MutationBlobInput {
    pub fn new(
        bytes: Vec<u8>,
        media_type: impl Into<String>,
        sensitivity: CasSensitivity,
    ) -> Result<Self, InvalidManagedMutation> {
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_MANAGED_BLOB_BYTES {
            return Err(InvalidManagedMutation::BlobTooLarge);
        }
        let media_type = media_type.into();
        // Reuse the domain constructor as the single media-type validator.
        let _ = CasBlobReferenceV1::new(
            Sha256Digest::from_bytes([0; 32]),
            u64::try_from(bytes.len()).map_err(|_| InvalidManagedMutation::BlobTooLarge)?,
            media_type.clone(),
            sensitivity,
        )?;
        Ok(Self {
            bytes,
            media_type,
            sensitivity,
        })
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn media_type(&self) -> &str {
        &self.media_type
    }

    pub fn sensitivity(&self) -> CasSensitivity {
        self.sensitivity
    }

    pub fn reference(&self) -> CasBlobReferenceV1 {
        let digest = sha256(&self.bytes);
        CasBlobReferenceV1::new(
            digest,
            u64::try_from(self.bytes.len()).expect("bounded blobs fit u64"),
            self.media_type.clone(),
            self.sensitivity,
        )
        .expect("MutationBlobInput construction validates reference metadata")
    }
}

#[derive(Debug)]
pub(crate) struct CasStore {
    root_path: PathBuf,
    root_fd: File,
    objects_fd: File,
    marker_identity: (u64, u64),
    objects_identity: (u64, u64),
    database_id: String,
    store_id: String,
}

impl CasStore {
    /// Persist the absence of an identity-bound store root before treating
    /// its pending unlink candidates as complete.
    pub(crate) fn sync_absent_root(root: &Path) -> Result<(), CasError> {
        let parent = root
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        for ancestor in parent.ancestors() {
            let directory = if ancestor.as_os_str().is_empty() {
                Path::new(".")
            } else {
                ancestor
            };
            match open(
                directory,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::empty(),
            ) {
                Ok(directory_fd) => return fsync(&directory_fd).map_err(CasError::syscall),
                Err(Errno::NOENT) => continue,
                Err(error) => return Err(CasError::syscall(error)),
            }
        }
        Err(CasError::syscall(Errno::NOENT))
    }

    pub(crate) fn create_or_open(
        root: &Path,
        expected_database_id: &str,
        expected_store_id: Option<&str>,
    ) -> Result<Self, CasError> {
        Sha256Digest::from_lower_hex(expected_database_id)
            .map_err(|_| CasError::InvalidStoreIdentity)?;
        let already_bound = expected_store_id.is_some();
        let root_fd = open_root(root, already_bound)?;
        let store_id =
            open_or_create_marker(&root_fd, root, expected_database_id, expected_store_id)?;
        let objects_fd = open_or_create_objects(&root_fd, already_bound)?;
        if !already_bound {
            fsync(&root_fd).map_err(CasError::syscall)?;
            fsync(&objects_fd).map_err(CasError::syscall)?;
        }
        let marker_stat =
            statat(&root_fd, STORE_MARKER, AtFlags::SYMLINK_NOFOLLOW).map_err(CasError::syscall)?;
        validate_safe_marker(&marker_stat)?;
        let objects_stat = fstat(&objects_fd).map_err(CasError::syscall)?;
        validate_safe_directory(&objects_stat)?;
        let store = Self {
            root_path: root.to_path_buf(),
            root_fd,
            objects_fd,
            marker_identity: (marker_stat.st_dev, marker_stat.st_ino),
            objects_identity: (objects_stat.st_dev, objects_stat.st_ino),
            database_id: expected_database_id.to_owned(),
            store_id,
        };
        store.revalidate_namespace()?;
        Ok(store)
    }

    pub(crate) fn store_id(&self) -> &str {
        &self.store_id
    }

    pub(crate) fn revalidate_namespace(&self) -> Result<(), CasError> {
        let path_root: File = open(
            &self.root_path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(CasError::syscall)?
        .into();
        let path_root_stat = fstat(&path_root).map_err(CasError::syscall)?;
        let anchored_root_stat = fstat(&self.root_fd).map_err(CasError::syscall)?;
        validate_safe_directory(&path_root_stat)?;
        validate_safe_directory(&anchored_root_stat)?;
        if (path_root_stat.st_dev, path_root_stat.st_ino)
            != (anchored_root_stat.st_dev, anchored_root_stat.st_ino)
        {
            return Err(CasError::NamespaceChanged);
        }

        let marker: File = openat(
            &self.root_fd,
            STORE_MARKER,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(CasError::syscall)?
        .into();
        let marker_stat = fstat(&marker).map_err(CasError::syscall)?;
        validate_safe_marker(&marker_stat)?;
        if (marker_stat.st_dev, marker_stat.st_ino) != self.marker_identity {
            return Err(CasError::NamespaceChanged);
        }
        let observed = read_marker(marker, &self.database_id, Some(self.store_id.as_str()))?;
        if observed != self.store_id {
            return Err(CasError::NamespaceChanged);
        }

        let named_objects = statat(&self.root_fd, "objects", AtFlags::SYMLINK_NOFOLLOW)
            .map_err(CasError::syscall)?;
        let anchored_objects = fstat(&self.objects_fd).map_err(CasError::syscall)?;
        validate_safe_directory(&named_objects)?;
        validate_safe_directory(&anchored_objects)?;
        if (named_objects.st_dev, named_objects.st_ino) != self.objects_identity
            || (anchored_objects.st_dev, anchored_objects.st_ino) != self.objects_identity
        {
            return Err(CasError::NamespaceChanged);
        }
        Ok(())
    }

    pub(crate) fn publish(
        &self,
        role: BlobRole,
        input: &MutationBlobInput,
        observer: &mut dyn FnMut(CasPublishStage),
    ) -> Result<CasBlobReferenceV1, CasError> {
        let reference = input.reference();
        let final_name = reference.digest().to_lower_hex();
        match self.verify_named_object(&final_name, &reference) {
            Ok(()) => {
                // The object may have been published by a process that died after
                // rename but before syncing the directory entry. Re-establish the
                // durability barrier before allowing SQLite to reference it.
                fsync(&self.objects_fd).map_err(CasError::syscall)?;
                observer(CasPublishStage::BlobDirectorySynced(role));
                return Ok(reference);
            }
            Err(CasError::Syscall(Errno::NOENT)) => {}
            Err(_) => {
                return Err(CasError::CorruptExistingObject {
                    digest: reference.digest().clone(),
                });
            }
        }

        let (temp_name, mut temp) = self.create_temp_file(reference.digest(), role)?;
        let stat = fstat(&temp).map_err(CasError::syscall)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile || stat.st_nlink != 1 {
            return Err(CasError::UnsafeObjectType);
        }
        temp.write_all(input.bytes()).map_err(CasError::io)?;
        temp.sync_all().map_err(CasError::io)?;
        observer(CasPublishStage::TemporaryFileSynced(role));

        temp.seek(SeekFrom::Start(0)).map_err(CasError::io)?;
        let mut verified = Vec::with_capacity(input.bytes().len());
        temp.read_to_end(&mut verified).map_err(CasError::io)?;
        if verified != input.bytes() || sha256(&verified) != *reference.digest() {
            return Err(CasError::DigestVerificationFailed);
        }
        drop(temp);

        match renameat_with(
            &self.objects_fd,
            temp_name.as_str(),
            &self.objects_fd,
            final_name.as_str(),
            RenameFlags::NOREPLACE,
        ) {
            Ok(()) => {}
            Err(Errno::EXIST) => {
                self.verify_named_object(&final_name, &reference)?;
                unlinkat(&self.objects_fd, temp_name.as_str(), AtFlags::empty())
                    .map_err(CasError::syscall)?;
            }
            Err(error) => return Err(CasError::syscall(error)),
        }
        observer(CasPublishStage::BlobAtomicallyPublished(role));
        fsync(&self.objects_fd).map_err(CasError::syscall)?;
        observer(CasPublishStage::BlobDirectorySynced(role));
        Ok(reference)
    }

    pub(crate) fn verify_reference(&self, reference: &CasBlobReferenceV1) -> Result<(), CasError> {
        self.verify_named_object(&reference.digest().to_lower_hex(), reference)
    }

    /// Unlink one canonical final object from the already-bound CAS namespace.
    ///
    /// The caller must hold the owning database lock and establish that no
    /// surviving database reference needs this digest. This does not inspect
    /// object contents; it verifies the anchored namespace, regular-file type,
    /// and expected size before unlinking and syncing the objects directory.
    /// A missing object is an idempotent completion after the directory sync.
    pub(crate) fn unlink_final(
        &self,
        digest: &Sha256Digest,
        expected_size: u64,
    ) -> Result<bool, CasError> {
        self.revalidate_namespace()?;
        let name = digest.to_lower_hex();
        let removed = match statat(&self.objects_fd, name.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => {
                if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
                    return Err(CasError::UnsafeObjectType);
                }
                if u64::try_from(stat.st_size).map_err(|_| CasError::SizeMismatch)? != expected_size
                {
                    return Err(CasError::SizeMismatch);
                }
                unlinkat(&self.objects_fd, name.as_str(), AtFlags::empty())
                    .map_err(CasError::syscall)?;
                true
            }
            Err(Errno::NOENT) => false,
            Err(error) => return Err(CasError::syscall(error)),
        };
        fsync(&self.objects_fd).map_err(CasError::syscall)?;
        self.revalidate_namespace()?;
        Ok(removed)
    }

    pub(crate) fn read_reference(
        &self,
        reference: &CasBlobReferenceV1,
    ) -> Result<Vec<u8>, CasError> {
        self.read_named_object(&reference.digest().to_lower_hex(), reference)
    }

    fn verify_named_object(
        &self,
        name: &str,
        reference: &CasBlobReferenceV1,
    ) -> Result<(), CasError> {
        self.read_named_object(name, reference).map(|_| ())
    }

    fn read_named_object(
        &self,
        name: &str,
        reference: &CasBlobReferenceV1,
    ) -> Result<Vec<u8>, CasError> {
        let owned = openat(
            &self.objects_fd,
            name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(CasError::syscall)?;
        let mut file: File = owned.into();
        let mut bytes = Vec::with_capacity(
            usize::try_from(reference.size_bytes()).map_err(|_| CasError::SizeMismatch)?,
        );
        (&mut file)
            .take(reference.size_bytes().saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(CasError::io)?;
        if u64::try_from(bytes.len()).map_err(|_| CasError::SizeMismatch)? != reference.size_bytes()
            || sha256(&bytes) != *reference.digest()
        {
            return Err(CasError::DigestVerificationFailed);
        }
        Ok(bytes)
    }

    fn create_temp_file(
        &self,
        digest: &Sha256Digest,
        role: BlobRole,
    ) -> Result<(String, File), CasError> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        for _ in 0..64 {
            let nonce = NEXT.fetch_add(1, Ordering::Relaxed);
            let name = format!(
                "{PENDING_PREFIX}{}-{}-{}-{nonce}",
                digest.to_lower_hex(),
                role.as_str(),
                std::process::id()
            );
            match openat(
                &self.objects_fd,
                name.as_str(),
                OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::RUSR | Mode::WUSR,
            ) {
                Ok(owned) => return Ok((name, owned.into())),
                Err(Errno::EXIST) => continue,
                Err(error) => return Err(CasError::syscall(error)),
            }
        }
        Err(CasError::TemporaryNameExhausted)
    }

    pub(crate) fn entries(&self) -> Result<Vec<CasEntry>, CasError> {
        let mut entries = Vec::new();
        let directory = Dir::read_from(&self.objects_fd).map_err(CasError::syscall)?;
        for entry in directory {
            let entry = entry.map_err(CasError::syscall)?;
            let raw_name = entry.file_name().to_bytes();
            if matches!(raw_name, b"." | b"..") {
                continue;
            }
            let display_name = stable_entry_name(raw_name);
            let Ok(name) = std::str::from_utf8(raw_name) else {
                entries.push(CasEntry::Unknown(display_name));
                continue;
            };
            let stat = statat(
                &self.objects_fd,
                entry.file_name(),
                AtFlags::SYMLINK_NOFOLLOW,
            )
            .map_err(CasError::syscall)?;
            let regular = FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
                && stat.st_nlink == 1;
            if !regular {
                entries.push(CasEntry::Unknown(display_name));
            } else if let Ok(digest) = Sha256Digest::from_lower_hex(name) {
                entries.push(CasEntry::Final(digest));
            } else if is_pending_name(name) {
                entries.push(CasEntry::Temporary(name.to_owned()));
            } else {
                entries.push(CasEntry::Unknown(display_name));
            }
        }
        entries.sort();
        Ok(entries)
    }
}

fn open_root(root: &Path, already_bound: bool) -> Result<File, CasError> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let opened = match open(root, flags, Mode::empty()) {
        Ok(owned) => Ok(owned),
        Err(Errno::NOENT) if already_bound => Err(CasError::BoundStoreMarkerMissing),
        Err(Errno::NOENT) => {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(root).map_err(CasError::io)?;
            open(root, flags, Mode::empty()).map_err(CasError::syscall)
        }
        Err(Errno::LOOP | Errno::NOTDIR) => Err(CasError::InvalidRoot),
        Err(error) => Err(CasError::syscall(error)),
    }?;
    let root: File = opened.into();
    validate_safe_directory(&fstat(&root).map_err(CasError::syscall)?)?;
    Ok(root)
}

fn open_or_create_marker(
    root_fd: &File,
    root_path: &Path,
    expected_database_id: &str,
    expected_store_id: Option<&str>,
) -> Result<String, CasError> {
    match openat(
        root_fd,
        STORE_MARKER,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(owned) => read_marker(owned.into(), expected_database_id, expected_store_id),
        Err(Errno::NOENT) if expected_store_id.is_some() => Err(CasError::BoundStoreMarkerMissing),
        Err(Errno::NOENT) => {
            if !directory_is_empty(root_fd)? {
                return Err(CasError::UnownedNonEmptyRoot);
            }
            let store_id = new_store_id(root_path, expected_database_id);
            let owned = match openat(
                root_fd,
                STORE_MARKER,
                OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::RUSR | Mode::WUSR,
            ) {
                Ok(owned) => owned,
                Err(Errno::EXIST) => {
                    let owned = openat(
                        root_fd,
                        STORE_MARKER,
                        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
                        Mode::empty(),
                    )
                    .map_err(CasError::syscall)?;
                    return read_marker(owned.into(), expected_database_id, expected_store_id);
                }
                Err(error) => return Err(CasError::syscall(error)),
            };
            let mut marker: File = owned.into();
            let stat = fstat(&marker).map_err(CasError::syscall)?;
            validate_safe_marker(&stat)?;
            writeln!(
                marker,
                "skein-cas-store-v1\n{expected_database_id}\n{store_id}"
            )
            .map_err(CasError::io)?;
            marker.sync_all().map_err(CasError::io)?;
            Ok(store_id)
        }
        Err(Errno::LOOP) => Err(CasError::InvalidStoreMarker),
        Err(error) => Err(CasError::syscall(error)),
    }
}

fn read_marker(
    mut marker: File,
    expected_database_id: &str,
    expected_store_id: Option<&str>,
) -> Result<String, CasError> {
    let stat = fstat(&marker).map_err(CasError::syscall)?;
    validate_safe_marker(&stat)?;
    if !(1..=256).contains(&stat.st_size) {
        return Err(CasError::InvalidStoreMarker);
    }
    let contents = read_marker_contents(&mut marker)?;
    let (observed_database, observed_store) = parse_store_marker(&contents)?;
    if observed_database != expected_database_id {
        return Err(CasError::DatabaseIdentityMismatch);
    }
    if expected_store_id.is_some_and(|expected| expected != observed_store) {
        return Err(CasError::StoreIdentityMismatch);
    }
    Ok(observed_store)
}

fn read_marker_contents(marker: &mut File) -> Result<String, CasError> {
    marker.seek(SeekFrom::Start(0)).map_err(CasError::io)?;
    let mut bytes = Vec::with_capacity(257);
    marker
        .take(257)
        .read_to_end(&mut bytes)
        .map_err(CasError::io)?;
    if bytes.is_empty() || bytes.len() > 256 {
        return Err(CasError::InvalidStoreMarker);
    }
    String::from_utf8(bytes).map_err(|_| CasError::InvalidStoreMarker)
}

fn open_or_create_objects(root_fd: &File, already_bound: bool) -> Result<File, CasError> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let opened = match openat(root_fd, "objects", flags, Mode::empty()) {
        Ok(owned) => Ok(owned),
        Err(Errno::NOENT) if already_bound => {
            // The marker/root were identity-validated by the caller. Persist
            // the missing `objects` entry before retry may clear candidates.
            fsync(root_fd).map_err(CasError::syscall)?;
            Err(CasError::BoundObjectsDirectoryMissing)
        }
        Err(Errno::NOENT) => {
            match mkdirat(root_fd, "objects", Mode::RWXU) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(error) => return Err(CasError::syscall(error)),
            }
            openat(root_fd, "objects", flags, Mode::empty()).map_err(CasError::syscall)
        }
        Err(Errno::LOOP | Errno::NOTDIR) => Err(CasError::InvalidObjectsDirectory),
        Err(error) => Err(CasError::syscall(error)),
    }?;
    let objects: File = opened.into();
    validate_safe_directory(&fstat(&objects).map_err(CasError::syscall)?)?;
    Ok(objects)
}

fn validate_safe_directory(stat: &rustix::fs::Stat) -> Result<(), CasError> {
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory
        || stat.st_uid != geteuid().as_raw()
        || stat.st_mode & 0o022 != 0
    {
        return Err(CasError::UnsafeDirectoryPermissions);
    }
    Ok(())
}

fn validate_safe_marker(stat: &rustix::fs::Stat) -> Result<(), CasError> {
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_nlink != 1
        || stat.st_uid != geteuid().as_raw()
        || stat.st_mode & 0o022 != 0
    {
        return Err(CasError::UnsafeMarkerPermissions);
    }
    Ok(())
}

fn directory_is_empty(directory_fd: &File) -> Result<bool, CasError> {
    let directory = Dir::read_from(directory_fd).map_err(CasError::syscall)?;
    for entry in directory {
        let entry = entry.map_err(CasError::syscall)?;
        if !matches!(entry.file_name().to_bytes(), b"." | b"..") {
            return Ok(false);
        }
    }
    Ok(true)
}

fn stable_entry_name(raw: &[u8]) -> String {
    match std::str::from_utf8(raw) {
        Ok(value) => format!("utf8:{value}"),
        Err(_) => {
            let mut output = String::from("unix-bytes:");
            for byte in raw {
                use std::fmt::Write as _;
                write!(output, "{byte:02x}").expect("writing to String cannot fail");
            }
            output
        }
    }
}

fn is_pending_name(value: &str) -> bool {
    let Some(value) = value.strip_prefix(PENDING_PREFIX) else {
        return false;
    };
    let Some((digest_and_role, nonce)) = value.rsplit_once('-') else {
        return false;
    };
    let Some((digest_and_role, process)) = digest_and_role.rsplit_once('-') else {
        return false;
    };
    let Some((digest, role)) = digest_and_role.split_once('-') else {
        return false;
    };
    Sha256Digest::from_lower_hex(digest).is_ok()
        && matches!(role, "proposed" | "backup" | "attachment" | "tool-output")
        && process.parse::<u32>().is_ok()
        && nonce.parse::<u64>().is_ok()
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum CasEntry {
    Final(Sha256Digest),
    Temporary(String),
    Unknown(String),
}

fn sha256(bytes: &[u8]) -> Sha256Digest {
    let digest = Sha256::digest(bytes);
    let mut fixed = [0_u8; 32];
    fixed.copy_from_slice(&digest);
    Sha256Digest::from_bytes(fixed)
}

fn new_store_id(root: &Path, database_id: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut hasher = Sha256::new();
    hasher.update(b"skein-cas-store-id-v1");
    hasher.update(database_id.as_bytes());
    hasher.update(root.as_os_str().as_encoded_bytes());
    hasher.update(std::process::id().to_be_bytes());
    hasher.update(NEXT.fetch_add(1, Ordering::Relaxed).to_be_bytes());
    hasher.update(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            .to_be_bytes(),
    );
    let digest = hasher.finalize();
    let mut output = String::with_capacity(64);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in digest {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}

fn parse_store_marker(value: &str) -> Result<(String, String), CasError> {
    let mut lines = value.lines();
    if lines.next() != Some("skein-cas-store-v1") {
        return Err(CasError::InvalidStoreMarker);
    }
    let database_id = lines.next().ok_or(CasError::InvalidStoreMarker)?;
    let store_id = lines.next().ok_or(CasError::InvalidStoreMarker)?;
    if lines.next().is_some()
        || Sha256Digest::from_lower_hex(database_id).is_err()
        || Sha256Digest::from_lower_hex(store_id).is_err()
    {
        return Err(CasError::InvalidStoreMarker);
    }
    Ok((database_id.to_owned(), store_id.to_owned()))
}

#[derive(Debug)]
pub(crate) enum CasError {
    InvalidRoot,
    InvalidObjectsDirectory,
    InvalidStoreMarker,
    InvalidStoreIdentity,
    DatabaseIdentityMismatch,
    StoreIdentityMismatch,
    BoundStoreMarkerMissing,
    BoundObjectsDirectoryMissing,
    UnownedNonEmptyRoot,
    UnsafeDirectoryPermissions,
    UnsafeMarkerPermissions,
    NamespaceChanged,
    UnsafeObjectType,
    DigestVerificationFailed,
    SizeMismatch,
    CorruptExistingObject { digest: Sha256Digest },
    TemporaryNameExhausted,
    Io(std::io::Error),
    Syscall(Errno),
}

impl CasError {
    fn io(error: std::io::Error) -> Self {
        Self::Io(error)
    }

    fn syscall(error: Errno) -> Self {
        Self::Syscall(error)
    }
}

impl std::fmt::Display for CasError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRoot => formatter.write_str("CAS root is not a real directory"),
            Self::InvalidObjectsDirectory => {
                formatter.write_str("CAS objects path is not a real directory")
            }
            Self::InvalidStoreMarker => formatter.write_str("CAS store marker is invalid"),
            Self::InvalidStoreIdentity => formatter.write_str("CAS store identity is invalid"),
            Self::DatabaseIdentityMismatch => {
                formatter.write_str("CAS root belongs to a different Runtime database")
            }
            Self::StoreIdentityMismatch => {
                formatter.write_str("CAS root identity does not match its database binding")
            }
            Self::BoundStoreMarkerMissing => {
                formatter.write_str("bound CAS root marker is missing")
            }
            Self::BoundObjectsDirectoryMissing => {
                formatter.write_str("bound CAS objects directory is missing")
            }
            Self::UnownedNonEmptyRoot => {
                formatter.write_str("refusing to claim a non-empty unowned CAS root")
            }
            Self::UnsafeDirectoryPermissions => formatter.write_str(
                "CAS directories must be owned by the effective user and not group/world writable",
            ),
            Self::UnsafeMarkerPermissions => formatter.write_str(
                "CAS marker must be a single-link regular file owned by the effective user and not group/world writable",
            ),
            Self::NamespaceChanged => {
                formatter.write_str("CAS root, marker, or objects namespace changed during use")
            }
            Self::UnsafeObjectType => formatter.write_str("CAS object is not a safe regular file"),
            Self::DigestVerificationFailed => {
                formatter.write_str("CAS SHA-256 verification failed")
            }
            Self::SizeMismatch => formatter.write_str("CAS object size does not match reference"),
            Self::CorruptExistingObject { digest } => write!(
                formatter,
                "existing CAS object {} does not match its address",
                digest.to_lower_hex()
            ),
            Self::TemporaryNameExhausted => {
                formatter.write_str("CAS temporary-name attempts exhausted")
            }
            Self::Io(error) => write!(formatter, "CAS I/O failed: {error}"),
            Self::Syscall(error) => write!(formatter, "CAS syscall failed: {error}"),
        }
    }
}

impl std::error::Error for CasError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PendingBlob, SqliteRuntimeJournal, StartupRecoveryReport, UnknownCasEntry};
    use codepursuit_protocol::SessionId;
    use std::collections::BTreeSet;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    fn object_names(objects: &Path) -> BTreeSet<String> {
        std::fs::read_dir(objects)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    fn interrupt_synced_publish(
        store: &CasStore,
        objects: &Path,
        role: BlobRole,
        bytes: &[u8],
    ) -> String {
        let before = object_names(objects);
        let input = MutationBlobInput::new(bytes.to_vec(), "text/plain", CasSensitivity::Workspace)
            .unwrap();
        let interruption = catch_unwind(AssertUnwindSafe(|| {
            store.publish(role, &input, &mut |stage| {
                if stage == CasPublishStage::TemporaryFileSynced(role) {
                    std::panic::panic_any(stage);
                }
            })
        }))
        .expect_err("publish should be interrupted after syncing the temporary file");
        assert_eq!(
            interruption.downcast_ref::<CasPublishStage>(),
            Some(&CasPublishStage::TemporaryFileSynced(role))
        );

        let after = object_names(objects);
        let added: Vec<_> = after.difference(&before).collect();
        assert_eq!(after.len(), before.len() + 1);
        assert_eq!(added.len(), 1);
        let name = String::clone(added[0]);
        assert_eq!(std::fs::read(objects.join(&name)).unwrap(), bytes);
        assert!(
            !objects
                .join(input.reference().digest().to_lower_hex())
                .exists()
        );
        name
    }

    #[test]
    fn interrupted_tool_output_publish_is_reported_as_pending() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("runtime.db");
        let cas_root = directory.path().join("cas");
        let objects = cas_root.join("objects");
        let session_id = SessionId::new("cas-pending-classification").unwrap();
        let mut journal = SqliteRuntimeJournal::create(&database, session_id.clone()).unwrap();
        journal.bind_cas_root(&cas_root).unwrap();

        let marker = std::fs::read_to_string(cas_root.join(STORE_MARKER)).unwrap();
        let (database_id, store_id) = parse_store_marker(&marker).unwrap();
        let store = CasStore::create_or_open(&cas_root, &database_id, Some(&store_id)).unwrap();
        let attachment = interrupt_synced_publish(
            &store,
            &objects,
            BlobRole::Attachment,
            b"interrupted attachment\n",
        );
        let tool_output = interrupt_synced_publish(
            &store,
            &objects,
            BlobRole::ToolOutput,
            b"interrupted tool output\n",
        );
        let unknown_name = ".pending-v1-not-a-valid-cas-entry";
        std::fs::write(objects.join(unknown_name), b"unknown entry\n").unwrap();
        let entries = store.entries().unwrap();
        drop(store);
        drop(journal);

        let reopened = SqliteRuntimeJournal::open(&database, session_id).unwrap();
        let report = reopened.startup_recovery_report(&cas_root).unwrap();
        let unknown = format!("utf8:{unknown_name}");
        let mut expected_entries = vec![
            CasEntry::Temporary(attachment.clone()),
            CasEntry::Temporary(tool_output.clone()),
            CasEntry::Unknown(unknown.clone()),
        ];
        expected_entries.sort();
        let mut pending_blobs = vec![
            PendingBlob {
                entry_name: attachment,
            },
            PendingBlob {
                entry_name: tool_output,
            },
        ];
        pending_blobs.sort();
        let expected_report = StartupRecoveryReport {
            pending_blobs,
            unknown_entries: vec![UnknownCasEntry {
                entry_name: unknown,
            }],
            ..StartupRecoveryReport::default()
        };
        assert_eq!((entries, report), (expected_entries, expected_report));
    }
}
