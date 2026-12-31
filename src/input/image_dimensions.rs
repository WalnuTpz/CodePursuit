/// Read the encoded dimensions from an image header without decoding pixels.
/// These are file dimensions, before any EXIF orientation or Provider handling.
pub(crate) fn encoded_image_size(media_type: &str, bytes: &[u8]) -> Option<(u32, u32)> {
    match media_type {
        "image/png" => png_size(bytes),
        "image/jpeg" => jpeg_size(bytes),
        "image/webp" => webp_size(bytes),
        _ => None,
    }
}

fn nonzero_size(width: u32, height: u32) -> Option<(u32, u32)> {
    (width != 0 && height != 0).then_some((width, height))
}

fn png_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.get(..16)? != b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR" {
        return None;
    }
    // Require the complete IHDR chunk; the data itself is not decoded.
    bytes.get(..33)?;
    let width = u32::from_be_bytes(bytes.get(16..20)?.try_into().ok()?);
    let height = u32::from_be_bytes(bytes.get(20..24)?.try_into().ok()?);
    nonzero_size(width, height)
}

fn jpeg_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if !bytes.starts_with(b"\xff\xd8") {
        return None;
    }
    let mut cursor = 2;
    while cursor < bytes.len() {
        if *bytes.get(cursor)? != 0xff {
            return None;
        }
        while bytes.get(cursor) == Some(&0xff) {
            cursor += 1;
        }
        let marker = *bytes.get(cursor)?;
        cursor += 1;
        match marker {
            0x00 | 0xd9 | 0xda => return None,
            0x01 | 0xd0..=0xd8 => continue,
            _ => {}
        }
        let length = u16::from_be_bytes(bytes.get(cursor..cursor + 2)?.try_into().ok()?) as usize;
        if length < 2 {
            return None;
        }
        let segment = bytes.get(cursor..cursor.checked_add(length)?)?;
        if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
            if segment.len() < 8 {
                return None;
            }
            let height = u16::from_be_bytes(segment[3..5].try_into().ok()?) as u32;
            let width = u16::from_be_bytes(segment[5..7].try_into().ok()?) as u32;
            return nonzero_size(width, height);
        }
        cursor += length;
    }
    None
}

fn webp_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.get(..4)? != b"RIFF" || bytes.get(8..12)? != b"WEBP" {
        return None;
    }
    let riff_size = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?);
    let chunk = bytes.get(12..16)?;
    let chunk_size = u32::from_le_bytes(bytes.get(16..20)?.try_into().ok()?);
    let contained_size = 12_u64 + u64::from(chunk_size) + u64::from(chunk_size & 1);
    if u64::from(riff_size) < contained_size {
        return None;
    }
    match chunk {
        b"VP8 " if chunk_size >= 10 => {
            let header = bytes.get(20..30)?;
            if header[0] & 1 != 0 || &header[3..6] != b"\x9d\x01\x2a" {
                return None;
            }
            let width = u16::from_le_bytes(header[6..8].try_into().ok()?) & 0x3fff;
            let height = u16::from_le_bytes(header[8..10].try_into().ok()?) & 0x3fff;
            nonzero_size(width as u32, height as u32)
        }
        b"VP8L" if chunk_size >= 5 => {
            let header = bytes.get(20..25)?;
            if header[0] != 0x2f {
                return None;
            }
            let dimensions = u32::from_le_bytes(header[1..5].try_into().ok()?);
            if dimensions >> 29 != 0 {
                return None;
            }
            Some(((dimensions & 0x3fff) + 1, ((dimensions >> 14) & 0x3fff) + 1))
        }
        b"VP8X" if chunk_size == 10 => {
            let header = bytes.get(20..30)?;
            let width = u32::from_le_bytes([header[4], header[5], header[6], 0]) + 1;
            let height = u32::from_le_bytes([header[7], header[8], header[9], 0]) + 1;
            Some((width, height))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::encoded_image_size;

    const PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8,
        0xcf, 0xc0, 0xf0, 0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    fn jpeg(marker: u8, width: u16, height: u16) -> Vec<u8> {
        let mut bytes = b"\xff\xd8\xff\xe1\x00\x06exif\xff\xff".to_vec();
        bytes.extend([marker, 0x00, 0x0b, 0x08]);
        bytes.extend(height.to_be_bytes());
        bytes.extend(width.to_be_bytes());
        bytes.extend([1, 1, 0x11, 0]);
        bytes
    }

    fn webp(chunk: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let chunk_size = data.len() as u32;
        let riff_size = 12 + chunk_size + (chunk_size & 1);
        let mut bytes = b"RIFF".to_vec();
        bytes.extend(riff_size.to_le_bytes());
        bytes.extend(b"WEBP");
        bytes.extend(chunk);
        bytes.extend(chunk_size.to_le_bytes());
        bytes.extend(data);
        if chunk_size & 1 != 0 {
            bytes.push(0);
        }
        bytes
    }

    #[test]
    fn png_uses_ihdr_encoded_size() {
        assert_eq!(encoded_image_size("image/png", PNG), Some((1, 1)));
    }

    #[test]
    fn jpeg_finds_baseline_and_progressive_sof_after_segments() {
        assert_eq!(
            encoded_image_size("image/jpeg", &jpeg(0xc0, 640, 480)),
            Some((640, 480))
        );
        assert_eq!(
            encoded_image_size("image/jpeg", &jpeg(0xc2, 1024, 768)),
            Some((1024, 768))
        );
    }

    #[test]
    fn webp_reads_lossy_lossless_and_extended_canvas_sizes() {
        let vp8 = webp(
            b"VP8 ",
            &[0x10, 0, 0, 0x9d, 0x01, 0x2a, 0x80, 0x82, 0xe0, 0xc1],
        );
        assert_eq!(encoded_image_size("image/webp", &vp8), Some((640, 480)));

        let dimensions: u32 = (1024 - 1) | ((768 - 1) << 14) | (1 << 28);
        let mut vp8l_header = vec![0x2f];
        vp8l_header.extend(dimensions.to_le_bytes());
        let vp8l = webp(b"VP8L", &vp8l_header);
        assert_eq!(encoded_image_size("image/webp", &vp8l), Some((1024, 768)));

        let vp8x = webp(b"VP8X", &[0x02, 0, 0, 0, 0x3f, 0x06, 0, 0x83, 0x03, 0]);
        assert_eq!(encoded_image_size("image/webp", &vp8x), Some((1600, 900)));
    }

    #[test]
    fn truncated_or_invalid_headers_have_unknown_size() {
        for length in 0..33 {
            assert_eq!(encoded_image_size("image/png", &PNG[..length]), None);
        }
        let mut zero_png = PNG.to_vec();
        zero_png[16..20].fill(0);
        assert_eq!(encoded_image_size("image/png", &zero_png), None);
        for bytes in [
            b"\xff\xd8\xff\xe1\0\0".as_slice(),
            b"\xff\xd8\xff\xe1\0\x01".as_slice(),
            b"\xff\xd8\xff\xe1\0\x06ab".as_slice(),
            b"\xff\xd8\xff\xda".as_slice(),
        ] {
            assert_eq!(encoded_image_size("image/jpeg", bytes), None);
        }
        assert_eq!(encoded_image_size("image/jpeg", &jpeg(0xc2, 0, 10)), None);

        for chunk in [b"VP8 ", b"VP8L", b"VP8X"] {
            let incomplete = webp(chunk, &[0; 2]);
            assert_eq!(encoded_image_size("image/webp", &incomplete), None);
        }
        let invalid_vp8 = webp(b"VP8 ", &[0; 10]);
        assert_eq!(encoded_image_size("image/webp", &invalid_vp8), None);
        let invalid_vp8l = webp(b"VP8L", &[0; 5]);
        assert_eq!(encoded_image_size("image/webp", &invalid_vp8l), None);
    }
}
