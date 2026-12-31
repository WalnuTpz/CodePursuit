use crate::{
    CasBlobReferenceV1, CasSensitivity, ContextError, MAX_CONTEXT_FRAGMENT_BYTES, Sha256Digest,
    WorkspaceRelativePathV1,
};
use codepursuit_protocol::{ToolImageReference, ToolResultSensitivity};
use std::{fmt, ops::Range, sync::Arc};

pub const MAX_INPUT_IMAGE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_CONTEXT_IMAGE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_INPUT_MATERIAL_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
enum InputAttachmentPathKind {
    Workspace(WorkspaceRelativePathV1),
    Personal(String),
    Local(String),
    Material(String),
}

/// A user-selected attachment source.
///
/// Workspace-relative paths remain anchored to the workspace by the storage
/// boundary. Absolute POSIX paths identify a local source selected by the
/// trusted host and are retained only as input metadata after capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputAttachmentPath(InputAttachmentPathKind);

impl InputAttachmentPath {
    pub fn new(value: impl Into<String>) -> Result<Self, ContextError> {
        let value = value.into();
        if let Some(label) = value.strip_prefix("material:") {
            let Some((id, part)) = label.rsplit_once('#') else {
                return Err(material_path_error(value));
            };
            let valid_id = !id.is_empty()
                && id.len() <= 128
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
            let valid_part = part
                .parse::<u32>()
                .is_ok_and(|part_number| part_number > 0 && part_number.to_string() == part);
            if !valid_id || !valid_part {
                return Err(material_path_error(value));
            }
            return Ok(Self(InputAttachmentPathKind::Material(value)));
        }
        if let Some(relative) = value.strip_prefix("personal:") {
            let path = WorkspaceRelativePathV1::new(relative.to_owned()).map_err(|error| {
                ContextError::Attachment {
                    path: value.clone(),
                    detail: error.to_string(),
                }
            })?;
            if !path.as_str().starts_with("skills/") {
                return Err(ContextError::Attachment {
                    path: value,
                    detail: "personal attachments are limited to the personal Skills directory"
                        .to_owned(),
                });
            }
            return Ok(Self(InputAttachmentPathKind::Personal(format!(
                "personal:{}",
                path.as_str()
            ))));
        }
        if value.starts_with('/') {
            if value == "/" || value.ends_with('/') || value.contains('\0') {
                return Err(ContextError::Attachment {
                    path: value,
                    detail: "absolute POSIX attachment paths must not be root, end with a trailing slash, or contain NUL bytes".to_owned(),
                });
            }
            return Ok(Self(InputAttachmentPathKind::Local(value)));
        }
        let path = WorkspaceRelativePathV1::new(value.clone()).map_err(|error| {
            ContextError::Attachment {
                path: value,
                detail: error.to_string(),
            }
        })?;
        Ok(Self(InputAttachmentPathKind::Workspace(path)))
    }

    pub fn material(material_id: &str, part: u32) -> Result<Self, ContextError> {
        Self::new(format!("material:{material_id}#{part}"))
    }

    pub fn is_material(&self) -> bool {
        matches!(self.0, InputAttachmentPathKind::Material(_))
    }

    pub fn material_id(&self) -> Option<&str> {
        match &self.0 {
            InputAttachmentPathKind::Material(label) => label
                .strip_prefix("material:")?
                .rsplit_once('#')
                .map(|(id, _)| id),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &str {
        match &self.0 {
            InputAttachmentPathKind::Workspace(path) => path.as_str(),
            InputAttachmentPathKind::Personal(path) => path,
            InputAttachmentPathKind::Local(path) => path,
            InputAttachmentPathKind::Material(label) => label,
        }
    }

    pub fn workspace_path(&self) -> Option<&WorkspaceRelativePathV1> {
        match &self.0 {
            InputAttachmentPathKind::Workspace(path) => Some(path),
            InputAttachmentPathKind::Personal(_)
            | InputAttachmentPathKind::Local(_)
            | InputAttachmentPathKind::Material(_) => None,
        }
    }

    pub fn personal_path(&self) -> Option<&str> {
        match &self.0 {
            InputAttachmentPathKind::Personal(path) => path.strip_prefix("personal:"),
            InputAttachmentPathKind::Workspace(_)
            | InputAttachmentPathKind::Local(_)
            | InputAttachmentPathKind::Material(_) => None,
        }
    }

    pub fn display_name(&self) -> &str {
        match &self.0 {
            InputAttachmentPathKind::Workspace(path) => path.as_str(),
            InputAttachmentPathKind::Personal(path) => path,
            InputAttachmentPathKind::Local(path) => path
                .rsplit('/')
                .next()
                .expect("validated absolute local path has a basename"),
            InputAttachmentPathKind::Material(label) => label,
        }
    }
}

fn material_path_error(path: String) -> ContextError {
    ContextError::Attachment {
        path,
        detail: "invalid material source label".to_owned(),
    }
}

impl From<WorkspaceRelativePathV1> for InputAttachmentPath {
    fn from(path: WorkspaceRelativePathV1) -> Self {
        Self(InputAttachmentPathKind::Workspace(path))
    }
}

/// A one-based inclusive selection from a text attachment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputAttachmentLineRange {
    start: u32,
    end: u32,
}

impl InputAttachmentLineRange {
    pub fn new(start: u32, end: u32) -> Option<Self> {
        (start != 0 && start <= end).then_some(Self { start, end })
    }

    pub fn start(&self) -> u32 {
        self.start
    }

    pub fn end(&self) -> u32 {
        self.end
    }
}

/// A crop in zero-based pixels of the original encoded image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputImageCropV1 {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Maximum dimensions for an aspect-preserving fit that does not enlarge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputImageFitV1 {
    pub max_width: u32,
    pub max_height: u32,
}

/// Version 1 applies the crop before the fit, starting from the original image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputImageTransformV1 {
    pub crop: Option<InputImageCropV1>,
    pub fit: Option<InputImageFitV1>,
}

/// The retained PNG and the recipe and dimensions of the selected result.
/// A missing transform identifies a reset to the original blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputImageOrigin {
    pub original_blob: CasBlobReferenceV1,
    pub original_width: u32,
    pub original_height: u32,
    pub transform: Option<InputImageTransformV1>,
    pub result_width: u32,
    pub result_height: u32,
}

fn validate_fixed_image(
    path: &InputAttachmentPath,
    result_blob: &CasBlobReferenceV1,
    origin: &InputImageOrigin,
) -> Result<(), ContextError> {
    let error = |detail: String| ContextError::Attachment {
        path: path.as_str().to_owned(),
        detail,
    };
    if path.is_material() {
        return Err(error(
            "fixed images cannot use a material source label".to_owned(),
        ));
    }
    for (label, blob) in [("original", &origin.original_blob), ("result", result_blob)] {
        if blob.media_type() != "image/png" {
            return Err(error(format!("fixed image {label} must be PNG")));
        }
        if blob.size_bytes() == 0 || blob.size_bytes() > MAX_INPUT_IMAGE_BYTES as u64 {
            return Err(error(format!(
                "fixed image {label} is {} bytes; expected 1..={MAX_INPUT_IMAGE_BYTES} PNG bytes",
                blob.size_bytes()
            )));
        }
    }
    if origin.original_blob.sensitivity() != result_blob.sensitivity() {
        return Err(error(
            "fixed image result must have the original sensitivity".to_owned(),
        ));
    }
    if origin.original_width == 0
        || origin.original_height == 0
        || origin.result_width == 0
        || origin.result_height == 0
    {
        return Err(error("fixed image dimensions must be positive".to_owned()));
    }
    let Some(transform) = origin.transform else {
        if &origin.original_blob != result_blob
            || origin.original_width != origin.result_width
            || origin.original_height != origin.result_height
        {
            return Err(error(
                "an image reset must use the original blob and dimensions".to_owned(),
            ));
        }
        return Ok(());
    };
    if transform.crop.is_none() && transform.fit.is_none() {
        return Err(error("an image transform requires crop or fit".to_owned()));
    }
    let (width, height) = match transform.crop {
        Some(crop) => {
            if crop.width == 0
                || crop.height == 0
                || crop
                    .x
                    .checked_add(crop.width)
                    .is_none_or(|end| end > origin.original_width)
                || crop
                    .y
                    .checked_add(crop.height)
                    .is_none_or(|end| end > origin.original_height)
            {
                return Err(error(
                    "image crop must be nonempty and within the original dimensions".to_owned(),
                ));
            }
            (crop.width, crop.height)
        }
        None => (origin.original_width, origin.original_height),
    };
    match transform.fit {
        Some(fit) => {
            if fit.max_width == 0 || fit.max_height == 0 {
                return Err(error("image fit dimensions must be positive".to_owned()));
            }
            if origin.result_width > width.min(fit.max_width)
                || origin.result_height > height.min(fit.max_height)
            {
                return Err(error(
                    "image fit result exceeds its source or maximum dimensions".to_owned(),
                ));
            }
        }
        None if origin.result_width != width || origin.result_height != height => {
            return Err(error(
                "image crop result dimensions must match the crop".to_owned(),
            ));
        }
        None => {}
    }
    Ok(())
}

/// A preview digest binds capture to the exact file or selected line bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputAttachmentSelection {
    path: InputAttachmentPath,
    line_range: Option<InputAttachmentLineRange>,
    expected_digest: Option<Sha256Digest>,
    material: Option<(CasBlobReferenceV1, Range<usize>)>,
    fixed_image: Option<(CasBlobReferenceV1, InputImageOrigin)>,
}

impl InputAttachmentSelection {
    pub fn whole_file(path: InputAttachmentPath) -> Self {
        Self {
            path,
            line_range: None,
            expected_digest: None,
            material: None,
            fixed_image: None,
        }
    }

    pub fn whole_file_with_digest(
        path: InputAttachmentPath,
        expected_digest: Sha256Digest,
    ) -> Self {
        Self {
            expected_digest: Some(expected_digest),
            ..Self::whole_file(path)
        }
    }

    pub fn lines(
        path: InputAttachmentPath,
        line_range: InputAttachmentLineRange,
        expected_digest: Sha256Digest,
    ) -> Self {
        Self {
            path,
            line_range: Some(line_range),
            expected_digest: Some(expected_digest),
            material: None,
            fixed_image: None,
        }
    }

    pub fn material(
        path: InputAttachmentPath,
        source_blob: CasBlobReferenceV1,
        range: Range<usize>,
    ) -> Result<Self, ContextError> {
        if !path.is_material()
            || source_blob.media_type() != "text/plain"
            || source_blob.size_bytes() > MAX_INPUT_MATERIAL_BYTES as u64
            || range.start >= range.end
            || range.end as u64 > source_blob.size_bytes()
        {
            return Err(ContextError::Attachment {
                path: path.as_str().to_owned(),
                detail: "invalid material source or byte range".to_owned(),
            });
        }
        Ok(Self {
            path,
            line_range: None,
            expected_digest: None,
            material: Some((source_blob, range)),
            fixed_image: None,
        })
    }

    /// Select immutable PNG bytes while retaining the original and recipe.
    pub fn fixed_image(
        path: InputAttachmentPath,
        result_blob: CasBlobReferenceV1,
        origin: InputImageOrigin,
    ) -> Result<Self, ContextError> {
        validate_fixed_image(&path, &result_blob, &origin)?;
        Ok(Self {
            path,
            line_range: None,
            expected_digest: None,
            material: None,
            fixed_image: Some((result_blob, origin)),
        })
    }

    pub fn fixed_image_source(&self) -> Option<(&CasBlobReferenceV1, &InputImageOrigin)> {
        self.fixed_image
            .as_ref()
            .map(|(result, origin)| (result, origin))
    }

    pub fn material_source(&self) -> Option<(&CasBlobReferenceV1, Range<usize>)> {
        self.material
            .as_ref()
            .map(|(blob, range)| (blob, range.clone()))
    }

    /// Validate a material selection after its immutable CAS bytes are read.
    pub fn validate_material_text(&self, text: &str) -> Result<(), ContextError> {
        let Some((blob, range)) = self.material_source() else {
            return Err(ContextError::Attachment {
                path: self.as_str().to_owned(),
                detail: "selection is not a material".to_owned(),
            });
        };
        if text.len() as u64 != blob.size_bytes()
            || text.contains('\0')
            || !text.is_char_boundary(range.start)
            || !text.is_char_boundary(range.end)
        {
            return Err(ContextError::Attachment {
                path: self.as_str().to_owned(),
                detail: "material text or UTF-8 byte range is invalid".to_owned(),
            });
        }
        Ok(())
    }

    /// Restore a draft from an accepted attachment's captured bytes.
    pub fn from_accepted(attachment: &InputAttachment) -> Result<Self, ContextError> {
        if let Some(origin) = attachment.image_origin() {
            return Ok(Self {
                path: attachment.path().clone(),
                line_range: None,
                expected_digest: None,
                material: None,
                fixed_image: Some((attachment.blob().clone(), origin.clone())),
            });
        }
        if attachment.path().is_material() {
            let size = attachment.blob().size_bytes() as usize;
            return Self::material(
                attachment.path().clone(),
                attachment.blob().clone(),
                0..size,
            );
        }
        Ok(match attachment.line_range() {
            Some(range) => Self::lines(
                attachment.path().clone(),
                range,
                attachment.blob().digest().clone(),
            ),
            None => Self::whole_file(attachment.path().clone()),
        })
    }

    pub fn path(&self) -> &InputAttachmentPath {
        &self.path
    }

    pub fn as_str(&self) -> &str {
        self.path.as_str()
    }

    pub fn display_label(&self) -> String {
        let source = self.path.as_str();
        if let Some((_, range)) = &self.material {
            return format!("{source} [bytes {}..{}]", range.start, range.end);
        }
        match self.line_range {
            Some(range) => format!("{} [L{}-L{}]", source, range.start(), range.end()),
            None => source.to_owned(),
        }
    }

    pub fn line_range(&self) -> Option<InputAttachmentLineRange> {
        self.line_range
    }

    pub fn expected_digest(&self) -> Option<&Sha256Digest> {
        self.expected_digest.as_ref()
    }
}

impl From<InputAttachmentPath> for InputAttachmentSelection {
    fn from(path: InputAttachmentPath) -> Self {
        Self::whole_file(path)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputAttachment {
    path: InputAttachmentPath,
    line_range: Option<InputAttachmentLineRange>,
    blob: CasBlobReferenceV1,
    image_origin: Option<InputImageOrigin>,
}

impl InputAttachment {
    pub fn new(path: InputAttachmentPath, blob: CasBlobReferenceV1) -> Result<Self, ContextError> {
        Self::new_with_range(path, None, blob)
    }

    pub fn new_with_range(
        path: InputAttachmentPath,
        line_range: Option<InputAttachmentLineRange>,
        blob: CasBlobReferenceV1,
    ) -> Result<Self, ContextError> {
        if path.is_material()
            && (blob.media_type() != "text/plain" || blob.size_bytes() == 0 || line_range.is_some())
        {
            return Err(ContextError::Attachment {
                path: path.as_str().to_owned(),
                detail:
                    "material attachments require a nonempty text slice without a file line range"
                        .to_owned(),
            });
        }
        let maximum = match blob.media_type() {
            "text/plain" => MAX_CONTEXT_FRAGMENT_BYTES,
            "image/png" | "image/jpeg" | "image/webp" => MAX_INPUT_IMAGE_BYTES,
            _ => {
                return Err(ContextError::Attachment {
                    path: path.as_str().to_owned(),
                    detail: "attach UTF-8 text, PNG, JPEG, or WebP files".to_owned(),
                });
            }
        };
        if blob.size_bytes() > maximum as u64 {
            return Err(ContextError::Attachment {
                path: path.as_str().to_owned(),
                detail: format!(
                    "file is {} bytes; maximum for {} is {maximum}",
                    blob.size_bytes(),
                    blob.media_type()
                ),
            });
        }
        if line_range.is_some() && blob.media_type() != "text/plain" {
            return Err(ContextError::Attachment {
                path: path.as_str().to_owned(),
                detail: "line selections require UTF-8 text".to_owned(),
            });
        }
        Ok(Self {
            path,
            line_range,
            blob,
            image_origin: None,
        })
    }

    /// Capture a fixed PNG result while retaining its original and recipe.
    pub fn new_fixed_image(
        path: InputAttachmentPath,
        result_blob: CasBlobReferenceV1,
        origin: InputImageOrigin,
    ) -> Result<Self, ContextError> {
        validate_fixed_image(&path, &result_blob, &origin)?;
        Ok(Self {
            path,
            line_range: None,
            blob: result_blob,
            image_origin: Some(origin),
        })
    }

    pub fn path(&self) -> &InputAttachmentPath {
        &self.path
    }
    pub fn blob(&self) -> &CasBlobReferenceV1 {
        &self.blob
    }

    pub fn image_origin(&self) -> Option<&InputImageOrigin> {
        self.image_origin.as_ref()
    }

    pub fn line_range(&self) -> Option<InputAttachmentLineRange> {
        self.line_range
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserInput {
    pub text: String,
    pub attachments: Vec<InputAttachment>,
}

impl From<String> for UserInput {
    fn from(text: String) -> Self {
        Self {
            text,
            attachments: Vec::new(),
        }
    }
}

impl From<&str> for UserInput {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

/// Resolves immutable input references. Implementations own the storage boundary;
/// Core neither opens paths nor depends on a concrete journal or CAS.
pub trait ContextAttachmentReader: fmt::Debug + Send + Sync {
    fn read(&self, reference: &CasBlobReferenceV1) -> Result<Vec<u8>, String>;
}

#[derive(Clone, PartialEq, Eq)]
pub struct ContextAttachment {
    display_name: String,
    media_type: String,
    bytes: Arc<[u8]>,
}

impl fmt::Debug for ContextAttachment {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ContextAttachment")
            .field("display_name", &self.display_name)
            .field("media_type", &self.media_type)
            .field("size_bytes", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

impl ContextAttachment {
    pub(crate) fn resolve(
        input: &InputAttachment,
        reader: &dyn ContextAttachmentReader,
    ) -> Result<Self, ContextError> {
        let display_name = match input.line_range() {
            Some(range) => format!(
                "{} (lines {}–{})",
                input.path().display_name(),
                range.start(),
                range.end()
            ),
            None => input.path().display_name().to_owned(),
        };
        Self::resolve_reference(input.blob(), input.path().as_str(), display_name, reader)
    }

    pub(crate) fn resolve_tool_image(
        input: &ToolImageReference,
        sensitivity: ToolResultSensitivity,
        reader: &dyn ContextAttachmentReader,
    ) -> Result<Self, ContextError> {
        let path = "preview image";
        let digest = Sha256Digest::from_lower_hex(&input.digest).map_err(|error| {
            ContextError::Attachment {
                path: path.to_owned(),
                detail: error.to_string(),
            }
        })?;
        let cas_sensitivity = match sensitivity {
            ToolResultSensitivity::Public | ToolResultSensitivity::Workspace => {
                CasSensitivity::Workspace
            }
            ToolResultSensitivity::Sensitive => CasSensitivity::Sensitive,
        };
        let reference = CasBlobReferenceV1::new(
            digest,
            input.size_bytes,
            input.media_type.clone(),
            cas_sensitivity,
        )
        .map_err(|error| ContextError::Attachment {
            path: path.to_owned(),
            detail: error.to_string(),
        })?;
        Self::resolve_reference(&reference, path, path.to_owned(), reader)
    }

    fn resolve_reference(
        reference: &CasBlobReferenceV1,
        error_path: &str,
        display_name: String,
        reader: &dyn ContextAttachmentReader,
    ) -> Result<Self, ContextError> {
        let bytes = reader
            .read(reference)
            .map_err(|detail| ContextError::Attachment {
                path: error_path.to_owned(),
                detail,
            })?;
        if bytes.len() as u64 != reference.size_bytes() {
            return Err(ContextError::Attachment {
                path: error_path.to_owned(),
                detail: "stored attachment size does not match its reference".to_owned(),
            });
        }
        if reference.media_type() == "text/plain" && std::str::from_utf8(&bytes).is_err() {
            return Err(ContextError::Attachment {
                path: error_path.to_owned(),
                detail: "stored text attachment is not UTF-8".to_owned(),
            });
        }
        Ok(Self {
            display_name,
            media_type: reference.media_type().to_owned(),
            bytes: bytes.into(),
        })
    }

    pub fn display_name(&self) -> &str {
        &self.display_name
    }
    pub fn media_type(&self) -> &str {
        &self.media_type
    }
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub(crate) fn text_bytes(&self) -> usize {
        self.display_name.len()
            + self.media_type.len()
            + if self.media_type == "text/plain" {
                self.bytes.len()
            } else {
                0
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn image_blob(id: u8, size: u64, sensitivity: CasSensitivity) -> CasBlobReferenceV1 {
        CasBlobReferenceV1::new(
            Sha256Digest::from_bytes([id; 32]),
            size,
            "image/png",
            sensitivity,
        )
        .unwrap()
    }

    fn transformed_image() -> (CasBlobReferenceV1, InputImageOrigin) {
        let original = image_blob(1, 8, CasSensitivity::Sensitive);
        let result = image_blob(2, 4, CasSensitivity::Sensitive);
        let origin = InputImageOrigin {
            original_blob: original,
            original_width: 512,
            original_height: 256,
            transform: Some(InputImageTransformV1 {
                crop: Some(InputImageCropV1 {
                    x: 7,
                    y: 8,
                    width: 300,
                    height: 200,
                }),
                fit: Some(InputImageFitV1 {
                    max_width: 150,
                    max_height: 100,
                }),
            }),
            result_width: 150,
            result_height: 100,
        };
        (result, origin)
    }

    #[derive(Debug)]
    struct RecordingImageReader {
        result: CasBlobReferenceV1,
        reads: Mutex<Vec<CasBlobReferenceV1>>,
    }

    impl ContextAttachmentReader for RecordingImageReader {
        fn read(&self, reference: &CasBlobReferenceV1) -> Result<Vec<u8>, String> {
            self.reads.lock().unwrap().push(reference.clone());
            if reference == &self.result {
                Ok(vec![9; reference.size_bytes() as usize])
            } else {
                Err("unexpected original image read".to_owned())
            }
        }
    }

    #[test]
    fn fixed_image_restores_its_source_and_resolves_only_the_result() {
        let path = InputAttachmentPath::new("screenshots/example.png").unwrap();
        let (result, origin) = transformed_image();
        let selection =
            InputAttachmentSelection::fixed_image(path.clone(), result.clone(), origin.clone())
                .unwrap();
        let accepted =
            InputAttachment::new_fixed_image(path.clone(), result.clone(), origin.clone()).unwrap();

        assert_eq!(selection.fixed_image_source(), Some((&result, &origin)));
        assert_eq!(accepted.path(), &path);
        assert_eq!(accepted.blob(), &result);
        assert_eq!(accepted.image_origin(), Some(&origin));
        assert_ne!(accepted.blob(), &origin.original_blob);
        assert_eq!(
            InputAttachmentSelection::from_accepted(&accepted).unwrap(),
            selection
        );
        assert!(selection.line_range().is_none());
        assert!(selection.expected_digest().is_none());
        assert!(selection.material_source().is_none());
        assert!(accepted.line_range().is_none());

        let reader = RecordingImageReader {
            result: result.clone(),
            reads: Mutex::new(Vec::new()),
        };
        let resolved = ContextAttachment::resolve(&accepted, &reader).unwrap();
        assert_eq!(resolved.media_type(), "image/png");
        assert_eq!(resolved.bytes(), &[9, 9, 9, 9]);
        assert_eq!(*reader.reads.lock().unwrap(), vec![result]);
    }

    #[test]
    fn reset_keeps_the_original_blob_and_dimensions() {
        let original = image_blob(3, MAX_INPUT_IMAGE_BYTES as u64, CasSensitivity::Workspace);
        let origin = InputImageOrigin {
            original_blob: original.clone(),
            original_width: 320,
            original_height: 240,
            transform: None,
            result_width: 320,
            result_height: 240,
        };
        let path = InputAttachmentPath::new("/tmp/original.png").unwrap();
        let selection =
            InputAttachmentSelection::fixed_image(path.clone(), original.clone(), origin.clone())
                .unwrap();
        let accepted =
            InputAttachment::new_fixed_image(path, original.clone(), origin.clone()).unwrap();
        assert_eq!(selection.fixed_image_source(), Some((&original, &origin)));
        assert_eq!(
            InputAttachmentSelection::from_accepted(&accepted).unwrap(),
            selection
        );
        assert_eq!(accepted.image_origin().unwrap().transform, None);
        assert_eq!(accepted.blob(), &origin.original_blob);
    }

    fn assert_invalid_fixed_image(
        path: &InputAttachmentPath,
        result: &CasBlobReferenceV1,
        origin: &InputImageOrigin,
        expected_detail: &str,
    ) {
        let errors = [
            InputAttachmentSelection::fixed_image(path.clone(), result.clone(), origin.clone())
                .unwrap_err(),
            InputAttachment::new_fixed_image(path.clone(), result.clone(), origin.clone())
                .unwrap_err(),
        ];
        for error in errors {
            match error {
                ContextError::Attachment {
                    path: actual_path,
                    detail,
                } => {
                    assert_eq!(actual_path, path.as_str());
                    assert!(detail.contains(expected_detail), "{detail:?}");
                }
                other => panic!("expected attachment error, got {other:?}"),
            }
        }
    }

    #[test]
    fn fixed_image_rejects_wrong_sources_bytes_and_sensitivity() {
        let path = InputAttachmentPath::new("photo.png").unwrap();
        let (result, origin) = transformed_image();
        let material = InputAttachmentPath::material("source", 1).unwrap();
        assert_invalid_fixed_image(&material, &result, &origin, "material source");

        for media_type in ["text/plain", "image/jpeg", "image/webp"] {
            let wrong_type = CasBlobReferenceV1::new(
                Sha256Digest::from_bytes([7; 32]),
                4,
                media_type,
                CasSensitivity::Sensitive,
            )
            .unwrap();
            assert_invalid_fixed_image(&path, &wrong_type, &origin, "result must be PNG");
            let mut wrong_origin = origin.clone();
            wrong_origin.original_blob = wrong_type;
            assert_invalid_fixed_image(&path, &result, &wrong_origin, "original must be PNG");
        }
        for size in [0, MAX_INPUT_IMAGE_BYTES as u64 + 1] {
            let wrong_size = image_blob(7, size, CasSensitivity::Sensitive);
            assert_invalid_fixed_image(&path, &wrong_size, &origin, "fixed image result is");
            let mut wrong_origin = origin.clone();
            wrong_origin.original_blob = wrong_size;
            assert_invalid_fixed_image(&path, &result, &wrong_origin, "fixed image original is");
        }
        let wrong_sensitivity = image_blob(2, 4, CasSensitivity::Workspace);
        assert_invalid_fixed_image(&path, &wrong_sensitivity, &origin, "original sensitivity");

        let max_original = image_blob(8, MAX_INPUT_IMAGE_BYTES as u64, CasSensitivity::Sensitive);
        let max_result = image_blob(9, MAX_INPUT_IMAGE_BYTES as u64, CasSensitivity::Sensitive);
        let mut max_origin = origin;
        max_origin.original_blob = max_original;
        assert!(InputAttachment::new_fixed_image(path, max_result, max_origin).is_ok());
    }

    #[test]
    fn fixed_image_rejects_invalid_recipes_and_dimensions() {
        let path = InputAttachmentPath::new("photo.png").unwrap();
        let (result, origin) = transformed_image();
        for (original_width, original_height, result_width, result_height) in [
            (0, 256, 150, 100),
            (512, 0, 150, 100),
            (512, 256, 0, 100),
            (512, 256, 150, 0),
        ] {
            let mut invalid = origin.clone();
            invalid.original_width = original_width;
            invalid.original_height = original_height;
            invalid.result_width = result_width;
            invalid.result_height = result_height;
            assert_invalid_fixed_image(&path, &result, &invalid, "dimensions must be positive");
        }

        let mut invalid = origin.clone();
        invalid.transform = Some(InputImageTransformV1 {
            crop: None,
            fit: None,
        });
        assert_invalid_fixed_image(&path, &result, &invalid, "requires crop or fit");

        for crop in [
            InputImageCropV1 {
                x: 0,
                y: 0,
                width: 0,
                height: 2,
            },
            InputImageCropV1 {
                x: 0,
                y: 0,
                width: 2,
                height: 0,
            },
            InputImageCropV1 {
                x: 500,
                y: 0,
                width: 13,
                height: 2,
            },
            InputImageCropV1 {
                x: 0,
                y: 250,
                width: 2,
                height: 7,
            },
            InputImageCropV1 {
                x: u32::MAX,
                y: 0,
                width: 2,
                height: 2,
            },
        ] {
            let mut invalid = origin.clone();
            invalid.transform.as_mut().unwrap().crop = Some(crop);
            assert_invalid_fixed_image(&path, &result, &invalid, "crop must be nonempty");
        }

        for fit in [
            InputImageFitV1 {
                max_width: 0,
                max_height: 100,
            },
            InputImageFitV1 {
                max_width: 150,
                max_height: 0,
            },
        ] {
            let mut invalid = origin.clone();
            invalid.transform.as_mut().unwrap().fit = Some(fit);
            assert_invalid_fixed_image(&path, &result, &invalid, "fit dimensions must be positive");
        }
        let mut invalid = origin.clone();
        invalid.result_width = 151;
        assert_invalid_fixed_image(&path, &result, &invalid, "fit result exceeds");
        let mut invalid = origin.clone();
        invalid.transform.as_mut().unwrap().fit = None;
        assert_invalid_fixed_image(&path, &result, &invalid, "must match the crop");

        let mut fit_only = origin.clone();
        fit_only.transform = Some(InputImageTransformV1 {
            crop: None,
            fit: Some(InputImageFitV1 {
                max_width: 256,
                max_height: 128,
            }),
        });
        fit_only.result_width = 256;
        fit_only.result_height = 128;
        assert!(
            InputAttachment::new_fixed_image(path.clone(), result.clone(), fit_only.clone())
                .is_ok()
        );
        fit_only.transform.as_mut().unwrap().fit = Some(InputImageFitV1 {
            max_width: 1024,
            max_height: 512,
        });
        fit_only.result_width = 513;
        assert_invalid_fixed_image(&path, &result, &fit_only, "fit result exceeds");

        let mut invalid = origin.clone();
        invalid.transform = None;
        invalid.result_width = invalid.original_width;
        invalid.result_height = invalid.original_height;
        assert_invalid_fixed_image(&path, &result, &invalid, "reset must use the original");
        invalid.result_height -= 1;
        assert_invalid_fixed_image(
            &path,
            &invalid.original_blob,
            &invalid,
            "reset must use the original",
        );

        let mut edge = origin;
        edge.transform = Some(InputImageTransformV1 {
            crop: Some(InputImageCropV1 {
                x: 312,
                y: 156,
                width: 200,
                height: 100,
            }),
            fit: None,
        });
        edge.result_width = 200;
        edge.result_height = 100;
        assert!(InputAttachment::new_fixed_image(path, result, edge).is_ok());
    }

    #[test]
    fn existing_attachment_constructors_keep_whole_and_line_semantics() {
        let path = InputAttachmentPath::new("photo.png").unwrap();
        for media_type in ["image/png", "image/jpeg", "image/webp"] {
            let blob = CasBlobReferenceV1::new(
                Sha256Digest::from_bytes([10; 32]),
                4,
                media_type,
                CasSensitivity::Workspace,
            )
            .unwrap();
            let attachment = InputAttachment::new(path.clone(), blob.clone()).unwrap();
            assert_eq!(attachment.blob(), &blob);
            assert!(attachment.image_origin().is_none());
            assert_eq!(
                InputAttachmentSelection::from_accepted(&attachment).unwrap(),
                InputAttachmentSelection::whole_file(path.clone())
            );
        }

        let text = CasBlobReferenceV1::new(
            Sha256Digest::from_bytes([11; 32]),
            10,
            "text/plain",
            CasSensitivity::Workspace,
        )
        .unwrap();
        let text_path = InputAttachmentPath::new("note.txt").unwrap();
        let range = InputAttachmentLineRange::new(2, 3).unwrap();
        let attachment =
            InputAttachment::new_with_range(text_path.clone(), Some(range), text.clone()).unwrap();
        assert!(attachment.image_origin().is_none());
        assert_eq!(
            InputAttachmentSelection::from_accepted(&attachment).unwrap(),
            InputAttachmentSelection::lines(text_path, range, text.digest().clone())
        );
        let image = image_blob(12, 4, CasSensitivity::Workspace);
        assert!(matches!(
            InputAttachment::new_with_range(path, Some(range), image),
            Err(ContextError::Attachment { .. })
        ));
    }

    #[test]
    fn input_attachment_path_parses_workspace_and_absolute_local_sources() {
        let workspace = InputAttachmentPath::new("src/main.rs").unwrap();
        assert_eq!(workspace.as_str(), "src/main.rs");
        assert_eq!(workspace.workspace_path().unwrap().as_str(), "src/main.rs");
        assert_eq!(workspace.display_name(), "src/main.rs");

        let local = InputAttachmentPath::new("/tmp/project/main.rs").unwrap();
        assert_eq!(local.as_str(), "/tmp/project/main.rs");
        assert!(local.workspace_path().is_none());
        assert_eq!(local.display_name(), "main.rs");
    }

    #[test]
    fn input_attachment_path_rejects_unsupported_sources() {
        for value in [
            "",
            "../outside.txt",
            "/",
            "/tmp/",
            "/tmp/with\0nul",
            "https://example.invalid/file.txt",
            "C:\\file.txt",
        ] {
            assert!(
                InputAttachmentPath::new(value).is_err(),
                "expected {value:?} to be rejected"
            );
        }
    }

    #[test]
    fn workspace_relative_path_converts_to_input_attachment_path() {
        let path = WorkspaceRelativePathV1::new("src/main.rs").unwrap();
        let attachment_path: InputAttachmentPath = path.into();
        assert_eq!(
            attachment_path.workspace_path().unwrap().as_str(),
            "src/main.rs"
        );
    }

    #[test]
    fn material_sources_validate_byte_ranges_and_never_become_file_paths() {
        let text = "A中🙂z";
        let blob = CasBlobReferenceV1::new(
            Sha256Digest::from_bytes([5; 32]),
            text.len() as u64,
            "text/plain",
            CasSensitivity::Workspace,
        )
        .unwrap();
        let path = InputAttachmentPath::material("my-material", 1).unwrap();
        assert_eq!(path.as_str(), "material:my-material#1");
        assert_eq!(InputAttachmentPath::new(path.as_str()).unwrap(), path);
        assert_eq!(path.material_id(), Some("my-material"));
        assert!(path.workspace_path().is_none());
        assert!(path.personal_path().is_none());
        for bad in [
            "material:",
            "material:abc",
            "material:abc#0",
            "material:abc#01",
            "material:abc#1#2",
            "material:a/b#1",
        ] {
            assert!(InputAttachmentPath::new(bad).is_err(), "{bad}");
        }
        for range in [0..0, Range { start: 5, end: 4 }, 0..text.len() + 1] {
            assert!(InputAttachmentSelection::material(path.clone(), blob.clone(), range).is_err());
        }
        for range in [1..4, 4..8, 0..text.len()] {
            let selection =
                InputAttachmentSelection::material(path.clone(), blob.clone(), range).unwrap();
            selection.validate_material_text(text).unwrap();
        }
        for range in [2..4, 1..3, 5..8] {
            let selection =
                InputAttachmentSelection::material(path.clone(), blob.clone(), range).unwrap();
            assert!(selection.validate_material_text(text).is_err());
        }
        let captured = InputAttachment::new(path.clone(), blob.clone()).unwrap();
        assert_eq!(
            InputAttachmentSelection::from_accepted(&captured)
                .unwrap()
                .material_source(),
            Some((&blob, 0..text.len()))
        );
        assert!(
            InputAttachment::new_with_range(
                path,
                Some(InputAttachmentLineRange::new(1, 1).unwrap()),
                blob
            )
            .is_err()
        );
    }
}
