//! Explicit image operations shared by the interactive adapters.

use codepursuit_core::{
    CasSensitivity, InputAttachmentSelection, InputImageCropV1, InputImageFitV1, InputImageOrigin,
    InputImageTransformV1,
};
use codepursuit_storage::MutationBlobInput;

use crate::SessionRuntime;

use super::image_transform::{PngPreview, preview_png, transform_png};

const USAGE: &str = "Usage: /image preview N | /image reset N | /image transform N [--crop X Y WIDTH HEIGHT] [--fit MAX_WIDTH MAX_HEIGHT]";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ImageCommand {
    Preview(usize),
    Reset(usize),
    Transform {
        index: usize,
        crop: Option<(u32, u32, u32, u32)>,
        fit: Option<(u32, u32)>,
    },
}

/// User-facing attachment numbers are one-based; commands retain a zero-based index.
pub(crate) fn command(input: &str) -> Option<Result<ImageCommand, String>> {
    let mut words = input.split_whitespace();
    if words.next()? != "/image" {
        return None;
    }
    Some((|| {
        let action = words.next().ok_or_else(|| USAGE.to_owned())?;
        let index = words
            .next()
            .and_then(|value| value.parse::<usize>().ok())
            .and_then(|value| value.checked_sub(1))
            .ok_or_else(|| "Choose a positive attachment number from /attach.".to_owned())?;
        if matches!(action, "preview" | "reset") {
            if words.next().is_some() {
                return Err(USAGE.to_owned());
            }
            return Ok(if action == "preview" {
                ImageCommand::Preview(index)
            } else {
                ImageCommand::Reset(index)
            });
        }
        if action != "transform" {
            return Err(USAGE.to_owned());
        }
        let mut crop = None;
        let mut fit = None;
        while let Some(option) = words.next() {
            let mut number = || {
                words
                    .next()
                    .and_then(|value| value.parse::<u32>().ok())
                    .ok_or_else(|| {
                        format!("{option} requires unsigned pixel coordinates and sizes.")
                    })
            };
            match option {
                "--crop" if crop.is_none() => {
                    let rectangle = (number()?, number()?, number()?, number()?);
                    if rectangle.2 == 0 || rectangle.3 == 0 {
                        return Err("Crop width and height must be positive.".to_owned());
                    }
                    crop = Some(rectangle);
                }
                "--fit" if fit.is_none() => {
                    let bounds = (number()?, number()?);
                    if bounds.0 == 0 || bounds.1 == 0 {
                        return Err("Fit width and height must be positive.".to_owned());
                    }
                    fit = Some(bounds);
                }
                _ => {
                    return Err(format!(
                        "Unknown or repeated image option: {option}. {USAGE}"
                    ));
                }
            }
        }
        if crop.is_none() && fit.is_none() {
            return Err("Specify --crop or --fit for an image transformation.".to_owned());
        }
        Ok(ImageCommand::Transform { index, crop, fit })
    })())
}

pub(crate) fn preview(
    runtime: &SessionRuntime,
    selection: &InputAttachmentSelection,
    width: u32,
    height: u32,
) -> Result<PngPreview, String> {
    let bytes = match selection.fixed_image_source() {
        Some((result, _)) => runtime
            .read_managed_blob(result)
            .map_err(|error| error.to_string())?,
        None => {
            require_file_image(selection)?;
            super::read_attachment_source(runtime.workspace_handle().as_ref(), selection.path())
                .map_err(|error| error.to_string())?
        }
    };
    preview_png(&bytes, width, height)
}

pub(crate) fn transform(
    runtime: &mut SessionRuntime,
    selection: &InputAttachmentSelection,
    crop: Option<(u32, u32, u32, u32)>,
    fit: Option<(u32, u32)>,
) -> Result<InputAttachmentSelection, String> {
    require_file_image(selection)?;
    let (original, sensitivity) = match selection.fixed_image_source() {
        Some((_, origin)) => (
            runtime
                .read_managed_blob(&origin.original_blob)
                .map_err(|error| error.to_string())?,
            origin.original_blob.sensitivity(),
        ),
        None => (
            super::read_attachment_source(runtime.workspace_handle().as_ref(), selection.path())
                .map_err(|error| error.to_string())?,
            CasSensitivity::Workspace,
        ),
    };
    let transformed = transform_png(&original, crop, fit)?;
    let original = MutationBlobInput::new(original, "image/png", sensitivity)
        .map_err(|error| error.to_string())?;
    let result = MutationBlobInput::new(transformed.bytes, "image/png", sensitivity)
        .map_err(|error| error.to_string())?;
    let (original_blob, result_blob) = runtime
        .publish_input_image(&original, &result)
        .map_err(|error| error.to_string())?;
    let origin = InputImageOrigin {
        original_blob,
        original_width: transformed.original_width,
        original_height: transformed.original_height,
        transform: Some(InputImageTransformV1 {
            crop: crop.map(|(x, y, width, height)| InputImageCropV1 {
                x,
                y,
                width,
                height,
            }),
            fit: fit.map(|(max_width, max_height)| InputImageFitV1 {
                max_width,
                max_height,
            }),
        }),
        result_width: transformed.width,
        result_height: transformed.height,
    };
    InputAttachmentSelection::fixed_image(selection.path().clone(), result_blob, origin)
        .map_err(|error| error.to_string())
}

pub(crate) fn reset(
    runtime: &SessionRuntime,
    selection: &InputAttachmentSelection,
) -> Result<InputAttachmentSelection, String> {
    let (_, origin) = selection
        .fixed_image_source()
        .ok_or_else(|| "This attachment has no saved image transformation to reset.".to_owned())?;
    // Reset is a real selection of the retained original, even if its old file was removed.
    runtime
        .read_managed_blob(&origin.original_blob)
        .map_err(|error| error.to_string())?;
    let origin = InputImageOrigin {
        transform: None,
        result_width: origin.original_width,
        result_height: origin.original_height,
        ..origin.clone()
    };
    InputAttachmentSelection::fixed_image(
        selection.path().clone(),
        origin.original_blob.clone(),
        origin,
    )
    .map_err(|error| error.to_string())
}

fn require_file_image(selection: &InputAttachmentSelection) -> Result<(), String> {
    if selection.material_source().is_some() || selection.line_range().is_some() {
        return Err(
            "Choose a PNG image attachment; text selections cannot be transformed.".to_owned(),
        );
    }
    Ok(())
}

pub(crate) fn transform_label(origin: &InputImageOrigin) -> String {
    let Some(transform) = origin.transform else {
        return "retained original PNG".to_owned();
    };
    let mut operations = Vec::new();
    if let Some(crop) = transform.crop {
        operations.push(format!(
            "crop {},{} {}×{}",
            crop.x, crop.y, crop.width, crop.height
        ));
    }
    if let Some(fit) = transform.fit {
        operations.push(format!("fit {}×{}", fit.max_width, fit.max_height));
    }
    format!("{} · PNG result", operations.join(" → "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_commands_keep_attachment_identity_and_complete_transform() {
        assert_eq!(
            command("/image preview 2"),
            Some(Ok(ImageCommand::Preview(1)))
        );
        assert_eq!(command("/image reset 1"), Some(Ok(ImageCommand::Reset(0))));
        assert_eq!(
            command("/image transform 3 --fit 640 480 --crop 0 17 1000 700"),
            Some(Ok(ImageCommand::Transform {
                index: 2,
                crop: Some((0, 17, 1000, 700)),
                fit: Some((640, 480)),
            }))
        );
        assert!(command("/image-generation something").is_none());
        for input in [
            "/image preview 0",
            "/image preview 1 extra",
            "/image transform 1",
            "/image transform 1 --fit 0 20",
            "/image transform 1 --fit 20",
            "/image transform 1 --crop -1 0 20 20",
            "/image transform 1 --crop 0 0 0 20",
            "/image transform 1 --fit 20 20 --fit 30 30",
            "/image transform 1 --crop 0 0 20 20 --crop 1 1 10 10",
        ] {
            assert!(command(input).unwrap().is_err(), "{input}");
        }
    }
}
