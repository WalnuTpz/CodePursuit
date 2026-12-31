use codepursuit_platform::{ProcessCaptureEnd, ProcessOutput, ProcessTermination};
use sha2::{Digest, Sha256};

pub(crate) const MAX_DIFF_PAGE_BYTES: usize = 48 * 1024;

/// Metadata preceding the displayed stdout and stderr of a successful `git.diff` page.
pub(crate) struct DiffPageHeader<'a> {
    fields: &'a str,
    pub(crate) offset: u64,
    pub(crate) returned: u64,
    pub(crate) size: u64,
    pub(crate) utf8_replacements: u64,
}

impl<'a> DiffPageHeader<'a> {
    pub(crate) fn parse(result: &'a str, workspace_id: &str) -> Option<Self> {
        let header = result
            .strip_prefix("workspace_id: ")?
            .strip_prefix(workspace_id)?
            .strip_prefix('\n')?;
        let (fields, _) = header.split_once("\n\n")?;
        let number = |name| header_field(fields, name)?.parse().ok();
        Some(Self {
            fields,
            offset: number("byte_offset")?,
            returned: number("returned_bytes")?,
            size: number("size_bytes")?,
            utf8_replacements: number("utf8_replacements")?,
        })
    }

    pub(crate) fn field(&self, name: &str) -> Option<&'a str> {
        header_field(self.fields, name)
    }
}

fn header_field<'a>(fields: &'a str, name: &str) -> Option<&'a str> {
    fields
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
}

/// Git's empty tree is the hash of the object header `tree 0\0`.
/// A resolved commit identifies the repository's object format.
pub(crate) fn empty_tree_oid(commit: &str) -> &'static str {
    match commit.len() {
        40 => "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
        64 => "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321",
        _ => unreachable!("Git has resolved a full SHA-1 or SHA-256 commit ID"),
    }
}

pub(crate) fn full_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(Debug)]
pub(crate) enum GitCommitQueryError {
    GitFailed,
    IncompleteOutput,
    InvalidOutput,
    NoCommonAncestor,
    MultipleCommonAncestors(usize),
}

/// Interpret rev-parse --verify or merge-base --all before using its result
/// as a pinned endpoint. Git reports unrelated histories with an empty exit 1.
pub(crate) fn git_commit_query_result(
    output: &ProcessOutput,
    merge_base: bool,
) -> Result<&str, GitCommitQueryError> {
    let complete = matches!(output.stdout_capture_end(), ProcessCaptureEnd::Eof)
        && matches!(output.stderr_capture_end(), ProcessCaptureEnd::Eof)
        && !output.stdout().was_truncated()
        && !output.stderr().was_truncated();
    match output.termination() {
        ProcessTermination::Exited { code: Some(0) } => {}
        ProcessTermination::Exited { code: Some(1) }
            if merge_base
                && complete
                && output.stdout().bytes().is_empty()
                && output.stderr().bytes().is_empty() =>
        {
            return Err(GitCommitQueryError::NoCommonAncestor);
        }
        _ => return Err(GitCommitQueryError::GitFailed),
    }
    if !complete {
        return Err(GitCommitQueryError::IncompleteOutput);
    }
    let text = std::str::from_utf8(output.stdout().bytes())
        .ok()
        .and_then(|text| text.strip_suffix('\n'))
        .ok_or(GitCommitQueryError::InvalidOutput)?;
    let mut ids = text.split('\n');
    let first = ids
        .next()
        .filter(|id| full_oid(id))
        .ok_or(GitCommitQueryError::InvalidOutput)?;
    let mut count = 1;
    for id in ids {
        if !full_oid(id) {
            return Err(GitCommitQueryError::InvalidOutput);
        }
        count += 1;
    }
    match count {
        1 => Ok(first),
        count if merge_base => Err(GitCommitQueryError::MultipleCommonAncestors(count)),
        _ => Err(GitCommitQueryError::InvalidOutput),
    }
}

pub(crate) struct DiffCapture {
    hasher: Sha256,
    offset: u64,
    count: usize,
    text: String,
    size_bytes: u64,
    utf8_replacements: u64,
    valid_offset: bool,
    page_complete: bool,
    pending: [u8; 3],
    pending_len: usize,
    snapshot: Option<BoundedSnapshot>,
}

struct BoundedSnapshot {
    text: String,
    limit: usize,
}

pub(crate) struct DiffWindow {
    pub(crate) text: String,
    pub(crate) size_bytes: u64,
    pub(crate) raw_digest: [u8; 32],
    pub(crate) utf8_replacements: u64,
    pub(crate) valid_offset: bool,
}

impl DiffCapture {
    pub(crate) fn new(offset: u64, count: usize) -> Self {
        Self {
            hasher: Sha256::new(),
            offset,
            count,
            text: String::new(),
            size_bytes: 0,
            utf8_replacements: 0,
            valid_offset: true,
            page_complete: false,
            pending: [0; 3],
            pending_len: 0,
            snapshot: None,
        }
    }

    pub(crate) fn with_snapshot(mut self, limit: usize) -> Self {
        self.snapshot = Some(BoundedSnapshot {
            text: String::new(),
            limit,
        });
        self
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) {
        self.hasher.update(bytes);
        let mut remaining = bytes;

        // Complete or reject a sequence split across chunks before decoding the rest.
        while self.pending_len != 0 && !remaining.is_empty() {
            let mut prefix = [0; 4];
            prefix[..self.pending_len].copy_from_slice(&self.pending[..self.pending_len]);
            prefix[self.pending_len] = remaining[0];
            let prefix_len = self.pending_len + 1;
            self.pending_len = 0;
            self.decode(&prefix[..prefix_len]);
            remaining = &remaining[1..];
        }

        if !remaining.is_empty() {
            self.decode(remaining);
        }
    }

    pub(crate) fn finish(self) -> DiffWindow {
        self.finish_with_snapshot().0
    }

    pub(crate) fn finish_with_snapshot(mut self) -> (DiffWindow, Option<String>) {
        if self.pending_len != 0 {
            self.utf8_replacements += 1;
            self.observe("\u{fffd}");
        }

        let window = DiffWindow {
            text: self.text,
            size_bytes: self.size_bytes,
            raw_digest: self.hasher.finalize().into(),
            utf8_replacements: self.utf8_replacements,
            valid_offset: self.valid_offset && self.offset <= self.size_bytes,
        };
        (window, self.snapshot.map(|snapshot| snapshot.text))
    }

    fn decode(&mut self, mut bytes: &[u8]) {
        loop {
            match std::str::from_utf8(bytes) {
                Ok(text) => {
                    self.observe(text);
                    return;
                }
                Err(error) => {
                    let (valid, invalid) = bytes.split_at(error.valid_up_to());
                    self.observe(
                        std::str::from_utf8(valid)
                            .expect("valid_up_to identifies a valid UTF-8 prefix"),
                    );
                    match error.error_len() {
                        Some(length) => {
                            self.utf8_replacements += 1;
                            self.observe("\u{fffd}");
                            bytes = &invalid[length..];
                        }
                        None => {
                            self.pending[..invalid.len()].copy_from_slice(invalid);
                            self.pending_len = invalid.len();
                            return;
                        }
                    }
                }
            }
        }
    }

    fn observe(&mut self, text: &str) {
        if let Some(snapshot) = &mut self.snapshot {
            let required = snapshot.text.len().saturating_add(text.len());
            if required > snapshot.limit {
                self.snapshot = None;
            } else {
                if required > snapshot.text.capacity() {
                    let capacity = required
                        .max(snapshot.text.capacity().saturating_mul(2))
                        .min(snapshot.limit);
                    snapshot.text.reserve_exact(capacity - snapshot.text.len());
                }
                snapshot.text.push_str(text);
            }
        }
        let start = self.size_bytes;
        self.size_bytes += text.len() as u64;
        if self.offset >= self.size_bytes {
            return;
        }

        let first = if self.offset > start {
            (self.offset - start) as usize
        } else {
            0
        };
        if !text.is_char_boundary(first) {
            self.valid_offset = false;
            return;
        }
        if !self.valid_offset || self.page_complete {
            return;
        }

        let remaining = self.count - self.text.len();
        let mut end = first + remaining.min(text.len() - first);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        self.text.push_str(&text[first..end]);
        if end != text.len() {
            self.page_complete = true;
        }
    }
}

impl DiffWindow {
    pub(crate) fn from_snapshot(
        text: &str,
        offset: u64,
        count: usize,
        raw_digest: [u8; 32],
        utf8_replacements: u64,
    ) -> Self {
        let size_bytes = text.len() as u64;
        let valid_offset = offset <= size_bytes && text.is_char_boundary(offset as usize);
        let page = if valid_offset {
            let start = offset as usize;
            let mut end = start.saturating_add(count).min(text.len());
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text[start..end].to_owned()
        } else {
            String::new()
        };
        Self {
            text: page,
            size_bytes,
            raw_digest,
            utf8_replacements,
            valid_offset,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DiffCapture, DiffWindow, MAX_DIFF_PAGE_BYTES};
    use sha2::{Digest, Sha256};

    #[test]
    fn every_chunk_partition_matches_lossy_utf8() {
        let cases: &[(&[u8], u64)] = &[
            (b"a\xf0\x9f\x92\xa9\xff\xe2\x82b\xf0\x9f", 3),
            (b"\xed\xa0\x80\xf4\x90\x80\x80\xc0\x80", 9),
            (b"\xef\xbf\xbd\xf0\x9f\x98\x80", 0),
            (b"\xe0\xa0\x80\xf0\x90\x80\x80", 0),
        ];

        for &(bytes, replacements) in cases {
            let expected = String::from_utf8_lossy(bytes);
            let digest: [u8; 32] = Sha256::digest(bytes).into();
            for partition in 0..(1usize << (bytes.len() - 1)) {
                let mut capture = DiffCapture::new(0, expected.len());
                let mut start = 0;
                for end in 1..bytes.len() {
                    if partition & (1 << (end - 1)) != 0 {
                        capture.push(&bytes[start..end]);
                        assert!(capture.pending_len <= 3);
                        start = end;
                    }
                }
                capture.push(&bytes[start..]);
                assert!(capture.pending_len <= 3);
                let window = capture.finish();
                assert!(window.valid_offset);
                assert_eq!(
                    window.text.as_str(),
                    expected.as_ref(),
                    "partition {partition:b}"
                );
                assert_eq!(window.size_bytes, expected.len() as u64);
                assert_eq!(window.raw_digest, digest);
                assert_eq!(window.utf8_replacements, replacements);
            }
        }
    }

    #[test]
    fn pages_concatenate_without_skipping_multibyte_characters() {
        let bytes = b"a\xf0\x9f\x92\xa9\xe2\x82x\xff\xe4\xb8\xad end\xf0\x9f";
        let expected = String::from_utf8_lossy(bytes);

        for count in [4, 5, 7] {
            let mut joined = String::new();
            while joined.len() < expected.len() {
                let mut capture = DiffCapture::new(joined.len() as u64, count);
                for chunk in bytes.chunks(2) {
                    capture.push(chunk);
                }
                let window = capture.finish();
                assert!(window.valid_offset);
                assert!(!window.text.is_empty());
                assert!(window.text.len() <= count);
                assert!(expected[joined.len()..].starts_with(&window.text));
                joined.push_str(&window.text);
            }
            assert_eq!(joined.as_str(), expected.as_ref());
        }

        // A later chunk must not fill space left by a character that did not fit.
        let mut capture = DiffCapture::new(0, 2);
        capture.push(b"a");
        capture.push("€b".as_bytes());
        assert_eq!(capture.finish().text, "a");
    }

    #[test]
    fn offsets_require_boundaries_and_allow_exact_eof() {
        let bytes = b"a\xf0\x9f\x92\xa9\xc3\xa9\xffz\xe2\x82";
        let expected = String::from_utf8_lossy(bytes);
        let digest: [u8; 32] = Sha256::digest(bytes).into();

        for offset in 0..=expected.len() + 1 {
            for count in [4, 5, 7, MAX_DIFF_PAGE_BYTES] {
                let mut capture = DiffCapture::new(offset as u64, count);
                for chunk in bytes.chunks(3) {
                    capture.push(chunk);
                }
                let window = capture.finish();
                let valid = offset <= expected.len() && expected.is_char_boundary(offset);
                assert_eq!(window.valid_offset, valid, "offset {offset}");
                assert_eq!(window.size_bytes, expected.len() as u64);
                assert_eq!(window.raw_digest, digest);
                assert_eq!(window.utf8_replacements, 2);
                if valid {
                    let mut end = (offset + count).min(expected.len());
                    while !expected.is_char_boundary(end) {
                        end -= 1;
                    }
                    assert_eq!(window.text.as_str(), &expected[offset..end]);
                } else {
                    assert!(window.text.is_empty());
                }
            }
        }

        let empty = DiffCapture::new(0, 4).finish();
        assert!(empty.valid_offset);
        assert!(empty.text.is_empty());
        assert_eq!(empty.size_bytes, 0);
        assert_eq!(empty.raw_digest, <[u8; 32]>::from(Sha256::digest([])));
        assert!(!DiffCapture::new(1, 4).finish().valid_offset);
    }

    #[test]
    fn large_stream_retains_only_the_selected_page() {
        let pattern = b"prefix \xf0\x9f\x92\xa9 \xe2\x82x \xff suffix\n";
        let repetitions = 512 * 1024 / pattern.len() + 1;
        let bytes = pattern.repeat(repetitions);
        assert!(bytes.len() > 512 * 1024);
        let expected = String::from_utf8_lossy(&bytes);
        let mut offset = expected.len() / 2;
        while !expected.is_char_boundary(offset) {
            offset -= 1;
        }

        let mut capture = DiffCapture::new(offset as u64, MAX_DIFF_PAGE_BYTES);
        for chunk in bytes.chunks(4093) {
            capture.push(chunk);
            assert!(capture.pending_len <= 3);
            assert!(capture.text.len() <= MAX_DIFF_PAGE_BYTES);
        }
        let window = capture.finish();
        let mut end = (offset + MAX_DIFF_PAGE_BYTES).min(expected.len());
        while !expected.is_char_boundary(end) {
            end -= 1;
        }
        assert!(window.valid_offset);
        assert_eq!(window.text.as_str(), &expected[offset..end]);
        assert_eq!(window.size_bytes, expected.len() as u64);
        assert_eq!(window.raw_digest, <[u8; 32]>::from(Sha256::digest(&bytes)));
        assert_eq!(window.utf8_replacements, repetitions as u64 * 2);
    }

    #[test]
    fn snapshot_captures_complete_lossy_output_from_a_middle_page() {
        let mut bytes = vec![b'a'; 640_000];
        bytes.extend_from_slice(b"\xf0\x9f\x92\xa9\xff\xe2\x82x end");
        let expected = String::from_utf8_lossy(&bytes);
        let offset = 639_998;
        let mut capture = DiffCapture::new(offset, 12).with_snapshot(8 * 1024 * 1024);
        for chunk in bytes.chunks(4093) {
            capture.push(chunk);
        }
        let (original, snapshot) = capture.finish_with_snapshot();
        let snapshot = snapshot.unwrap();
        assert_eq!(snapshot, expected);
        assert_eq!(
            original.raw_digest,
            <[u8; 32]>::from(Sha256::digest(&bytes))
        );
        assert_eq!(original.utf8_replacements, 2);
        let from_snapshot = DiffWindow::from_snapshot(
            &snapshot,
            offset,
            12,
            original.raw_digest,
            original.utf8_replacements,
        );
        assert_eq!(from_snapshot.text, original.text);
        assert_eq!(from_snapshot.size_bytes, original.size_bytes);
        assert!(from_snapshot.valid_offset);
        let inside_character = DiffWindow::from_snapshot(&snapshot, 640_001, 12, [0; 32], 0);
        assert!(!inside_character.valid_offset);
        let eof = DiffWindow::from_snapshot(&snapshot, snapshot.len() as u64, 12, [0; 32], 0);
        assert!(eof.valid_offset && eof.text.is_empty());
    }

    #[test]
    fn snapshot_eight_mib_limit_counts_decoded_bytes_and_keeps_requested_page() {
        let limit = 8 * 1024 * 1024;
        let prefix = vec![b'x'; limit - 1];
        let mut exact = DiffCapture::new(4, 4).with_snapshot(limit);
        exact.push(&prefix);
        exact.push(b"y");
        let (window, snapshot) = exact.finish_with_snapshot();
        assert_eq!(window.text, "xxxx");
        assert_eq!(snapshot.unwrap().len(), limit);

        let mut over = DiffCapture::new(4, 4).with_snapshot(limit);
        over.push(&prefix);
        over.push(b"\xff");
        let (window, snapshot) = over.finish_with_snapshot();
        assert_eq!(window.text, "xxxx");
        assert_eq!(window.size_bytes, (limit + 2) as u64);
        assert_eq!(window.utf8_replacements, 1);
        assert!(snapshot.is_none());
    }
}
