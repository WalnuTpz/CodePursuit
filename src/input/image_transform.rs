use std::io::Cursor;

use image::imageops::{self, FilterType};
use image::{Rgba32FImage, RgbaImage};
use png::{BitDepth, ColorType, Decoded, SrgbRenderingIntent};

const MAX_PNG_BYTES: usize = 4 * 1024 * 1024;
const MAX_EDGE: u32 = 16_384;
const MAX_PIXELS: u64 = 8_388_608;
const MAX_DECODER_ALLOCATION: usize = 128 * 1024 * 1024;

#[derive(Debug)]
pub(crate) struct PngTransform {
    pub(crate) bytes: Vec<u8>,
    pub(crate) original_width: u32,
    pub(crate) original_height: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

/// Row-major RGBA8 pixels, scaled down from the supplied PNG to fit the requested box.
#[derive(Debug)]
pub(crate) struct PngPreview {
    pub(crate) rgba: Vec<u8>,
    pub(crate) source_bytes: usize,
    pub(crate) source_width: u32,
    pub(crate) source_height: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

/// Crop in encoded source coordinates, then fit without upscaling. Output is an sRGB RGBA8 PNG.
pub(crate) fn transform_png(
    bytes: &[u8],
    crop: Option<(u32, u32, u32, u32)>,
    fit: Option<(u32, u32)>,
) -> Result<PngTransform, String> {
    if crop.is_none() && fit.is_none() {
        return Err("PNG transform requires a crop or fit".into());
    }
    let input = PngInput::new(bytes)?;
    let (original_width, original_height) = (input.width, input.height);
    let crop = checked_crop(crop, original_width, original_height)?;
    let (width, height) = match fit {
        Some((max_width, max_height)) => fit_size(crop.2, crop.3, max_width, max_height)?,
        None => (crop.2, crop.3),
    };
    let intent = input.intent;
    let decoded = input.decode()?;
    let rgba = render_rgba(&decoded, crop, width, height);
    drop(decoded);
    let bytes = encode_png(&rgba, intent)?;
    Ok(PngTransform {
        bytes,
        original_width,
        original_height,
        width,
        height,
    })
}

/// Decode the actual PNG being previewed, then fit its pixels to the supplied pixel box.
pub(crate) fn preview_png(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
) -> Result<PngPreview, String> {
    let input = PngInput::new(bytes)?;
    let (source_width, source_height) = (input.width, input.height);
    let (width, height) = fit_size(source_width, source_height, max_width, max_height)?;
    let decoded = input.decode()?;
    let rgba = render_rgba(&decoded, (0, 0, source_width, source_height), width, height).into_raw();
    Ok(PngPreview {
        rgba,
        source_bytes: bytes.len(),
        source_width,
        source_height,
        width,
        height,
    })
}

struct PngInput<'a> {
    reader: png::Reader<Cursor<&'a [u8]>>,
    width: u32,
    height: u32,
    intent: SrgbRenderingIntent,
}

impl<'a> PngInput<'a> {
    fn new(bytes: &'a [u8]) -> Result<Self, String> {
        if bytes.len() > MAX_PNG_BYTES {
            return Err(format!("PNG input exceeds {MAX_PNG_BYTES} bytes"));
        }
        let mut decoder = png::Decoder::new_with_limits(
            Cursor::new(bytes),
            png::Limits {
                bytes: MAX_DECODER_ALLOCATION,
            },
        );
        decoder.set_ignore_text_chunk(true);
        decoder.set_transformations(png::Transformations::EXPAND);
        let header = decoder
            .read_header_info()
            .map_err(|error| format!("cannot read PNG header: {error}"))?;
        let (width, height) = (header.width, header.height);
        if width == 0 || height == 0 {
            return Err("PNG dimensions must be nonzero".into());
        }
        if width > MAX_EDGE || height > MAX_EDGE {
            return Err(format!(
                "PNG dimensions {width}x{height} exceed the {MAX_EDGE}-pixel edge limit"
            ));
        }
        if u64::from(width) * u64::from(height) > MAX_PIXELS {
            return Err(format!(
                "PNG dimensions {width}x{height} exceed the {MAX_PIXELS}-pixel limit"
            ));
        }

        check_color_chunks(bytes)?;
        let reader = decoder
            .read_info()
            .map_err(|error| format!("cannot read PNG: {error}"))?;
        let info = reader.info();
        if info.animation_control.is_some() {
            return Err("APNG animation is not supported for PNG transforms or previews".into());
        }
        if info
            .gama_chunk
            .is_some_and(|gamma| gamma.into_scaled() != 45_455)
        {
            return Err("PNG gAMA is not the supported sRGB gamma".into());
        }
        if info
            .chrm_chunk
            .is_some_and(|chromaticities| chromaticities != srgb_chromaticities())
        {
            return Err("PNG cHRM is not the supported sRGB chromaticity".into());
        }
        // Untagged pixels and omitted components of otherwise standard sRGB declarations are
        // interpreted as sRGB. EXIF/XMP orientation is deliberately not applied: crop and preview
        // both use encoded pixel coordinates.
        let intent = info.srgb.unwrap_or(SrgbRenderingIntent::Perceptual);
        let decoded_bytes = reader
            .output_buffer_size()
            .ok_or("PNG decoded buffer is too large")?;
        if decoded_bytes as u64 > MAX_PIXELS * 8 {
            return Err("decoded PNG exceeds the pixel buffer limit".into());
        }
        Ok(Self {
            reader,
            width,
            height,
            intent,
        })
    }

    fn decode(mut self) -> Result<DecodedPng, String> {
        let size = self
            .reader
            .output_buffer_size()
            .ok_or("PNG decoded buffer is too large")?;
        let mut pixels = vec![0; size];
        let output = self
            .reader
            .next_frame(&mut pixels)
            .map_err(|error| format!("cannot decode PNG: {error}"))?;
        self.reader
            .finish()
            .map_err(|error| format!("cannot finish PNG: {error}"))?;
        pixels.truncate(output.buffer_size());
        if !matches!(output.bit_depth, BitDepth::Eight | BitDepth::Sixteen)
            || output.color_type == ColorType::Indexed
        {
            return Err(format!(
                "unsupported decoded PNG format {:?} {:?}",
                output.color_type, output.bit_depth
            ));
        }
        Ok(DecodedPng {
            pixels,
            width: self.width,
            color: output.color_type,
            depth: output.bit_depth,
        })
    }
}

// png 0.18 ignores malformed iCCP payloads and can skip invalid color chunks. Observe its
// chunk events only up to IDAT so a declared profile is not mistaken for an untagged image.
// Pixel data is decoded once by Reader; this pass does not decompress the image.
fn check_color_chunks(bytes: &[u8]) -> Result<(), String> {
    let mut decoder = png::StreamingDecoder::new();
    decoder.set_ignore_text_chunk(true);
    let mut offset = 0;
    while offset < bytes.len() {
        let (consumed, event) = decoder
            .update(&bytes[offset..], None)
            .map_err(|error| format!("cannot read PNG metadata: {error}"))?;
        offset += consumed;
        match event {
            Decoded::ChunkBegin(_, png::chunk::iCCP) => {
                return Err("PNG ICC profiles are not supported for transforms or previews".into());
            }
            Decoded::ChunkBegin(_, png::chunk::cICP) => {
                return Err(
                    "PNG cICP color declarations are not supported for transforms or previews"
                        .into(),
                );
            }
            Decoded::BadAncillaryChunk(png::chunk::acTL) => {
                return Err("invalid APNG animation declaration".into());
            }
            Decoded::BadAncillaryChunk(png::chunk::sRGB | png::chunk::gAMA | png::chunk::cHRM) => {
                return Err("invalid PNG color metadata".into());
            }
            Decoded::ChunkBegin(_, png::chunk::IDAT) => return Ok(()),
            _ => {}
        }
    }
    Err("PNG is missing image data".into())
}

fn srgb_chromaticities() -> png::SourceChromaticities {
    use png::ScaledFloat as S;
    png::SourceChromaticities {
        white: (S::from_scaled(31_270), S::from_scaled(32_900)),
        red: (S::from_scaled(64_000), S::from_scaled(33_000)),
        green: (S::from_scaled(30_000), S::from_scaled(60_000)),
        blue: (S::from_scaled(15_000), S::from_scaled(6_000)),
    }
}

struct DecodedPng {
    pixels: Vec<u8>,
    width: u32,
    color: ColorType,
    depth: BitDepth,
}

impl DecodedPng {
    fn rgba_at(&self, x: u32, y: u32) -> [f32; 4] {
        let samples = self.color.samples();
        let sample_bytes = if self.depth == BitDepth::Sixteen {
            2
        } else {
            1
        };
        let offset = (y as usize * self.width as usize + x as usize) * samples * sample_bytes;
        let sample = |index: usize| {
            let offset = offset + index * sample_bytes;
            if sample_bytes == 2 {
                u16::from_be_bytes([self.pixels[offset], self.pixels[offset + 1]]) as f32 / 65_535.0
            } else {
                f32::from(self.pixels[offset]) / 255.0
            }
        };
        match self.color {
            ColorType::Grayscale => [sample(0), sample(0), sample(0), 1.0],
            ColorType::GrayscaleAlpha => [sample(0), sample(0), sample(0), sample(1)],
            ColorType::Rgb => [sample(0), sample(1), sample(2), 1.0],
            ColorType::Rgba => [sample(0), sample(1), sample(2), sample(3)],
            ColorType::Indexed => unreachable!("PNG EXPAND transforms indexed color"),
        }
    }
}

fn checked_crop(
    crop: Option<(u32, u32, u32, u32)>,
    width: u32,
    height: u32,
) -> Result<(u32, u32, u32, u32), String> {
    let (x, y, crop_width, crop_height) = crop.unwrap_or((0, 0, width, height));
    if crop_width == 0
        || crop_height == 0
        || x >= width
        || y >= height
        || crop_width > width - x
        || crop_height > height - y
    {
        return Err(format!(
            "crop ({x}, {y}, {crop_width}, {crop_height}) is outside the {width}x{height} PNG"
        ));
    }
    Ok((x, y, crop_width, crop_height))
}

fn fit_size(
    width: u32,
    height: u32,
    max_width: u32,
    max_height: u32,
) -> Result<(u32, u32), String> {
    if max_width == 0 || max_height == 0 {
        return Err("PNG fit width and height must be nonzero".into());
    }
    if width <= max_width && height <= max_height {
        return Ok((width, height));
    }
    let (width, height, max_width, max_height) = (
        u64::from(width),
        u64::from(height),
        u64::from(max_width),
        u64::from(max_height),
    );
    let result = if width * max_height >= height * max_width {
        (max_width, ((height * max_width + width / 2) / width).max(1))
    } else {
        (
            ((width * max_height + height / 2) / height).max(1),
            max_height,
        )
    };
    Ok((result.0 as u32, result.1 as u32))
}

fn render_rgba(
    source: &DecodedPng,
    crop: (u32, u32, u32, u32),
    width: u32,
    height: u32,
) -> RgbaImage {
    let (left, top, crop_width, crop_height) = crop;
    if (crop_width, crop_height) == (width, height) {
        let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
        for y in top..top + crop_height {
            for x in left..left + crop_width {
                rgba.extend(source.rgba_at(x, y).into_iter().map(to_u8));
            }
        }
        return RgbaImage::from_raw(width, height, rgba).expect("one RGBA pixel per output pixel");
    }

    // imageops::resize assumes linear light and premultiplied alpha. Preserve 16-bit input
    // precision through filtering, then unpremultiply and quantize once to the output's RGBA8.
    let mut rgba = Vec::with_capacity(crop_width as usize * crop_height as usize * 4);
    for y in top..top + crop_height {
        for x in left..left + crop_width {
            let [red, green, blue, alpha] = source.rgba_at(x, y);
            rgba.extend_from_slice(&[
                srgb_to_linear(red) * alpha,
                srgb_to_linear(green) * alpha,
                srgb_to_linear(blue) * alpha,
                alpha,
            ]);
        }
    }
    let linear = Rgba32FImage::from_raw(crop_width, crop_height, rgba)
        .expect("one RGBA pixel per cropped pixel");
    let resized = imageops::resize(&linear, width, height, FilterType::Triangle);
    drop(linear);
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for pixel in resized.pixels() {
        let alpha = pixel.0[3].clamp(0.0, 1.0);
        if alpha > 0.0 {
            for component in &pixel.0[..3] {
                rgba.push(to_u8(linear_to_srgb((component / alpha).clamp(0.0, 1.0))));
            }
        } else {
            rgba.extend_from_slice(&[0, 0, 0]);
        }
        rgba.push(to_u8(alpha));
    }
    RgbaImage::from_raw(width, height, rgba).expect("one RGBA pixel per output pixel")
}

fn srgb_to_linear(value: f32) -> f32 {
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(value: f32) -> f32 {
    if value <= 0.003_130_8 {
        value * 12.92
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    }
}

fn to_u8(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn encode_png(image: &RgbaImage, intent: SrgbRenderingIntent) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, image.width(), image.height());
    encoder.set_color(ColorType::Rgba);
    encoder.set_depth(BitDepth::Eight);
    encoder.set_source_srgb(intent);
    let mut writer = encoder
        .write_header()
        .map_err(|error| format!("cannot encode PNG header: {error}"))?;
    writer
        .write_image_data(image.as_raw())
        .map_err(|error| format!("cannot encode PNG: {error}"))?;
    writer
        .finish()
        .map_err(|error| format!("cannot finish PNG encoding: {error}"))?;
    if bytes.len() > MAX_PNG_BYTES {
        return Err(format!("encoded PNG exceeds {MAX_PNG_BYTES} bytes"));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::{MAX_PNG_BYTES, preview_png, srgb_chromaticities, transform_png};
    use png::{BitDepth, ColorType, ScaledFloat, SrgbRenderingIntent};

    fn png(info: png::Info<'static>, pixels: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let encoder = png::Encoder::with_info(&mut bytes, info).unwrap();
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(pixels).unwrap();
        writer.finish().unwrap();
        bytes
    }

    fn rgba_png(width: u32, height: u32, pixels: &[u8]) -> Vec<u8> {
        let mut info = png::Info::with_size(width, height);
        info.color_type = ColorType::Rgba;
        png(info, pixels)
    }

    fn decode_rgba(bytes: &[u8]) -> Vec<u8> {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
        decoder.set_transformations(png::Transformations::EXPAND);
        let mut reader = decoder.read_info().unwrap();
        assert_eq!(reader.info().srgb, Some(SrgbRenderingIntent::Perceptual));
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let output = reader.next_frame(&mut pixels).unwrap();
        assert_eq!(
            (output.color_type, output.bit_depth),
            (ColorType::Rgba, BitDepth::Eight)
        );
        reader.finish().unwrap();
        pixels
    }

    #[test]
    fn crop_uses_original_coordinates_and_preview_decodes_the_result() {
        let mut pixels = Vec::new();
        for y in 0_u8..3 {
            for x in 0_u8..4 {
                pixels.extend_from_slice(&[x * 40, y * 60, (x + 4 * y) * 7, 255]);
            }
        }
        let source = rgba_png(4, 3, &pixels);
        let original = source.clone();
        let result = transform_png(&source, Some((1, 1, 2, 2)), None).unwrap();
        assert_eq!(source, original);
        assert_eq!((result.original_width, result.original_height), (4, 3));
        assert_eq!((result.width, result.height), (2, 2));
        assert_eq!(
            decode_rgba(&result.bytes),
            [
                40, 60, 35, 255, 80, 60, 42, 255, 40, 120, 63, 255, 80, 120, 70, 255
            ]
        );
        let preview = preview_png(&result.bytes, 10, 10).unwrap();
        assert_eq!(preview.source_bytes, result.bytes.len());
        assert_eq!((preview.source_width, preview.source_height), (2, 2));
        assert_eq!((preview.width, preview.height), (2, 2));
        assert_eq!(preview.rgba, decode_rgba(&result.bytes));
    }

    #[test]
    fn crop_then_fit_preserves_aspect_and_never_enlarges() {
        let source = rgba_png(6, 4, &[128; 6 * 4 * 4]);
        let result = transform_png(&source, Some((1, 0, 4, 3)), Some((2, 2))).unwrap();
        assert_eq!((result.width, result.height), (2, 2));
        let larger = transform_png(&source, Some((1, 0, 4, 3)), Some((100, 100))).unwrap();
        assert_eq!((larger.width, larger.height), (4, 3));
        let preview = preview_png(&larger.bytes, 2, 2).unwrap();
        assert_eq!((preview.width, preview.height), (2, 2));
        assert_eq!(preview.rgba.len(), 16);
        assert!(
            transform_png(&source, Some((5, 0, 2, 1)), None)
                .unwrap_err()
                .contains("crop")
        );
        assert!(
            transform_png(&source, None, Some((0, 2)))
                .unwrap_err()
                .contains("nonzero")
        );
    }

    #[test]
    fn triangle_resize_uses_linear_light_and_premultiplied_alpha() {
        let gray = rgba_png(2, 1, &[0, 0, 0, 255, 255, 255, 255, 255]);
        let resized = transform_png(&gray, None, Some((1, 1))).unwrap();
        assert_eq!(decode_rgba(&resized.bytes), [188, 188, 188, 255]);
        let edge = rgba_png(2, 1, &[255, 0, 0, 255, 0, 0, 255, 0]);
        let resized = transform_png(&edge, None, Some((1, 1))).unwrap();
        let pixel = decode_rgba(&resized.bytes);
        assert_eq!(pixel, [255, 0, 0, 128]);
        assert_eq!(preview_png(&resized.bytes, 1, 1).unwrap().rgba, pixel);
    }

    #[test]
    fn sixteen_bit_png_is_converted_to_rgba8() {
        let samples = [0_u16, u16::MAX, 0x8080, 0x8000];
        let pixels: Vec<u8> = samples.into_iter().flat_map(u16::to_be_bytes).collect();
        let mut info = png::Info::with_size(1, 1);
        info.color_type = ColorType::Rgba;
        info.bit_depth = BitDepth::Sixteen;
        let result = transform_png(&png(info, &pixels), None, Some((1, 1))).unwrap();
        assert_eq!(decode_rgba(&result.bytes), [0, 255, 128, 128]);
    }

    #[test]
    fn accepts_srgb_and_standard_gamma_and_chromaticities() {
        let pixels = [20, 40, 60, 255];
        let mut info = png::Info::with_size(1, 1);
        info.color_type = ColorType::Rgba;
        info.srgb = Some(SrgbRenderingIntent::Perceptual);
        let srgb = png(info.clone(), &pixels);
        assert_eq!(
            decode_rgba(&transform_png(&srgb, None, Some((1, 1))).unwrap().bytes),
            pixels
        );
        info.srgb = None;
        info.source_gamma = Some(ScaledFloat::from_scaled(45_455));
        info.source_chromaticities = Some(srgb_chromaticities());
        let standard = png(info.clone(), &pixels);
        assert_eq!(preview_png(&standard, 1, 1).unwrap().rgba, pixels);
        info.source_gamma = Some(ScaledFloat::from_scaled(100_000));
        assert!(
            preview_png(&png(info.clone(), &pixels), 1, 1)
                .unwrap_err()
                .contains("gAMA")
        );
        info.source_gamma = Some(ScaledFloat::from_scaled(45_455));
        let mut nonstandard = srgb_chromaticities();
        nonstandard.red.0 = ScaledFloat::from_scaled(68_000);
        info.source_chromaticities = Some(nonstandard);
        assert!(
            preview_png(&png(info, &pixels), 1, 1)
                .unwrap_err()
                .contains("cHRM")
        );
    }

    #[test]
    fn rejects_icc_and_cicp_even_if_icc_is_malformed() {
        for (kind, payload, label) in [
            (png::chunk::iCCP, b"profile\0\0bad-zlib".as_slice(), "ICC"),
            (png::chunk::cICP, &[1, 13, 0, 1], "cICP"),
        ] {
            let mut bytes = Vec::new();
            let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
            encoder.set_color(ColorType::Rgba);
            let mut writer = encoder.write_header().unwrap();
            writer.write_chunk(kind, payload).unwrap();
            writer.write_image_data(&[20, 40, 60, 255]).unwrap();
            writer.finish().unwrap();
            assert!(preview_png(&bytes, 1, 1).unwrap_err().contains(label));
        }
    }

    #[test]
    fn exif_and_xmp_do_not_change_encoded_coordinates() {
        let mut info = png::Info::with_size(2, 1);
        info.color_type = ColorType::Rgba;
        // TIFF orientation 6 requests rotation, but this operation uses the encoded coordinates.
        info.exif_metadata = Some(
            vec![
                b'I', b'I', 42, 0, 8, 0, 0, 0, 1, 0, 0x12, 1, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0,
                0, 0,
            ]
            .into(),
        );
        let mut bytes = Vec::new();
        let mut writer = png::Encoder::with_info(&mut bytes, info)
            .unwrap()
            .write_header()
            .unwrap();
        writer
            .write_chunk(png::chunk::iTXt, b"XML:com.adobe.xmp\0\0\0\0\0<xmp/>")
            .unwrap();
        writer
            .write_image_data(&[255, 0, 0, 255, 0, 0, 255, 255])
            .unwrap();
        writer.finish().unwrap();
        let result = transform_png(&bytes, Some((1, 0, 1, 1)), None).unwrap();
        assert_eq!(decode_rgba(&result.bytes), [0, 0, 255, 255]);
    }

    #[test]
    fn rejects_apng_and_bad_png_data() {
        let mut apng = Vec::new();
        let mut encoder = png::Encoder::new(&mut apng, 1, 1);
        encoder.set_color(ColorType::Rgba);
        encoder.set_animated(1, 0).unwrap();
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[1, 2, 3, 255]).unwrap();
        writer.finish().unwrap();
        assert!(
            png::Decoder::new(std::io::Cursor::new(&apng))
                .read_info()
                .unwrap()
                .info()
                .animation_control
                .is_some()
        );
        assert!(
            transform_png(&apng, None, Some((1, 1)))
                .unwrap_err()
                .contains("APNG")
        );
        let mut damaged = rgba_png(1, 1, &[1, 2, 3, 255]);
        let idat = damaged
            .windows(4)
            .position(|window| window == b"IDAT")
            .unwrap();
        damaged[idat + 4] ^= 0xff;
        assert!(transform_png(&damaged, None, Some((1, 1))).is_err());
        damaged.truncate(damaged.len() - 1);
        assert!(preview_png(&damaged, 1, 1).is_err());
    }

    #[test]
    fn rejects_real_pngs_over_input_and_dimension_limits() {
        let mut oversized = Vec::new();
        let mut writer = png::Encoder::new(&mut oversized, 1, 1)
            .write_header()
            .unwrap();
        let mut text = b"Comment\0".to_vec();
        text.resize(MAX_PNG_BYTES, b'x');
        writer.write_chunk(png::chunk::tEXt, &text).unwrap();
        writer.write_image_data(&[0]).unwrap();
        writer.finish().unwrap();
        assert!(
            transform_png(&oversized, None, Some((1, 1)))
                .unwrap_err()
                .contains("input exceeds")
        );
        let wide = png(png::Info::with_size(16_385, 1), &vec![0; 16_385]);
        assert!(
            transform_png(&wide, None, Some((1, 1)))
                .unwrap_err()
                .contains("edge limit")
        );
        let pixels = vec![0; 4096 * 2049];
        let too_many = png(png::Info::with_size(4096, 2049), &pixels);
        assert!(too_many.len() <= MAX_PNG_BYTES);
        assert!(
            transform_png(&too_many, None, Some((1, 1)))
                .unwrap_err()
                .contains("pixel limit")
        );
    }

    #[test]
    fn rejects_rgba_output_over_four_mib_from_a_small_indexed_png() {
        let (width, height) = (1600_u32, 1600_u32);
        let mut state = 0x1234_5678_u32;
        let packed: Vec<u8> = (0..width * height / 2)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect();
        let palette: Vec<u8> = (0..16)
            .flat_map(|index| {
                [
                    (index * 137 + 53) as u8,
                    (index * 197 + 79) as u8,
                    (index * 223 + 11) as u8,
                ]
            })
            .collect();
        let mut info = png::Info::with_size(width, height);
        info.color_type = ColorType::Indexed;
        info.bit_depth = BitDepth::Four;
        info.palette = Some(palette.into());
        let source = png(info, &packed);
        assert!(source.len() <= MAX_PNG_BYTES);
        assert!(
            transform_png(&source, None, Some((1440, 1440)))
                .unwrap_err()
                .contains("encoded PNG exceeds")
        );
    }
}
