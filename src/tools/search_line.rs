use super::*;
use regex_syntax::hir::HirKind;
use std::os::unix::fs::FileExt;

pub(super) struct SearchMatcher {
    pub(super) regex: Regex,
    pub(super) literal_len: Option<NonZeroUsize>,
}

impl SearchMatcher {
    pub(super) fn new(pattern: &str) -> Result<Self, regex::Error> {
        let regex = Regex::new(pattern)?;
        // Only a single literal is safe to split. Anchors, boundaries and greedy
        // expressions need the whole line even when they contain a fixed string.
        let hir = regex_syntax::ParserBuilder::new()
            .utf8(false)
            .build()
            .parse(pattern)
            .map_err(|error| regex::Error::Syntax(error.to_string()))?;
        let literal_len = match hir.kind() {
            HirKind::Literal(bytes) => NonZeroUsize::new(bytes.0.len()),
            _ => None,
        };
        Ok(Self { regex, literal_len })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum DiscoveryLineStatus {
    Eof,
    Complete {
        terminated: bool,
    },
    Long {
        len: u64,
        terminated: bool,
        match_at: Option<u64>,
        digest: Option<[u8; 32]>,
    },
    Binary,
    Cancelled,
}

pub(super) fn read_discovery_line<R: BufRead>(
    reader: &mut R,
    line: &mut Vec<u8>,
    matcher: &SearchMatcher,
    track_source: bool,
    cancellation: &ProcessCancellation,
) -> io::Result<DiscoveryLineStatus> {
    line.clear();
    let mut len = 0u64;
    let mut match_at = None;
    let mut digest = None;
    loop {
        if cancellation.is_cancelled() {
            return Ok(DiscoveryLineStatus::Cancelled);
        }
        let buffer = reader.fill_buf()?;
        let eof = buffer.is_empty();
        let size = buffer
            .iter()
            .position(|byte| *byte == b'\n')
            .unwrap_or(buffer.len());
        let terminated = size < buffer.len();
        let bytes = &buffer[..size];
        if bytes.contains(&0) {
            return Ok(DiscoveryLineStatus::Binary);
        }
        len += size as u64;
        if len <= MAX_DISCOVERY_LINE_BYTES as u64 {
            line.extend_from_slice(bytes);
        } else {
            if track_source {
                let hasher = digest.get_or_insert_with(|| Sha256::new_with_prefix(&*line));
                hasher.update(bytes);
            }
            if let Some(literal_len) = matcher.literal_len
                && match_at.is_none()
            {
                line.extend_from_slice(bytes);
                if let Some(found) = matcher.regex.find(line) {
                    match_at = Some(len - line.len() as u64 + found.start() as u64);
                } else {
                    // Retain exactly the possible prefix of a cross-block match.
                    let keep = literal_len.get() - 1;
                    line.drain(..line.len().saturating_sub(keep));
                }
            }
        }
        reader.consume(size + usize::from(terminated));
        if terminated || eof {
            return Ok(if len > MAX_DISCOVERY_LINE_BYTES as u64 {
                DiscoveryLineStatus::Long {
                    len,
                    terminated,
                    match_at,
                    digest: digest.map(|hasher| hasher.finalize().into()),
                }
            } else if eof && len == 0 {
                DiscoveryLineStatus::Eof
            } else {
                DiscoveryLineStatus::Complete { terminated }
            });
        }
    }
}

pub(super) struct LongMatch {
    pub(super) line: usize,
    pub(super) match_byte: u64,
    pub(super) byte_offset: u64,
    pub(super) preview: Vec<u8>,
}

impl LongMatch {
    pub(super) fn read(
        file: &std::fs::File,
        line: usize,
        start: u64,
        len: u64,
        match_at: u64,
    ) -> io::Result<Self> {
        let offset = match_at.saturating_sub(128);
        let remaining = len - offset;
        let mut preview = vec![0; remaining.min(512) as usize];
        file.read_exact_at(&mut preview, start + offset)?;
        // Keep the suggested byte read and the text excerpt on UTF-8 boundaries.
        let skip = preview
            .iter()
            .take((match_at - offset) as usize)
            .take_while(|byte| **byte & 0xc0 == 0x80)
            .count();
        preview.drain(..skip);
        // Only a cut made by the preview window may hide an incomplete code point.
        if remaining > 512
            && let Err(error) = std::str::from_utf8(&preview)
            && error.error_len().is_none()
        {
            preview.truncate(error.valid_up_to());
        }
        Ok(Self {
            line,
            match_byte: start + match_at,
            byte_offset: start + offset + skip as u64,
            preview,
        })
    }
}

#[test]
fn truncated_file_between_scan_and_excerpt_is_a_version_conflict() {
    let mut file = tempfile::tempfile().unwrap();
    std::io::Write::write_all(&mut file, &vec![b'x'; 66_000]).unwrap();
    std::io::Seek::rewind(&mut file).unwrap();
    let mut reader = BufReader::with_capacity(8192, &file);
    let line = read_discovery_line(
        &mut reader,
        &mut Vec::new(),
        &SearchMatcher::new("x").unwrap(),
        true,
        &ProcessCancellation::default(),
    )
    .unwrap();
    let DiscoveryLineStatus::Long {
        len,
        match_at: Some(at),
        ..
    } = line
    else {
        panic!("missing long hit");
    };
    file.set_len(1).unwrap();
    let Err(error) = LongMatch::read(&file, 1, 0, len, at) else {
        panic!("read succeeded after truncation");
    };
    let failure = search_read_error(error);
    for continuing in [false, true] {
        assert_eq!(
            search_failure_kind(&failure, continuing),
            Some("version_changed")
        );
    }
}
