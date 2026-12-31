use similar::algorithms::{Capture, Replace, diff_slices_deadline};
use similar::{Algorithm, DiffTag};
use std::ops::Range;
use std::time::Instant;

// Bound both the output (at most the two edited inputs) and the diff's per-line storage.
const MAX_INPUT_BYTES: usize = 32 * 1024 * 1024;
const MAX_LINES: usize = 100_000;

fn check_time(deadline: Instant) -> Result<(), String> {
    if Instant::now() >= deadline {
        return Err("coding integration merge timed out".into());
    }
    Ok(())
}

fn lines(bytes: &[u8]) -> Result<Vec<&[u8]>, String> {
    let lines: Vec<_> = bytes
        .split_inclusive(|&byte| byte == b'\n')
        .take(MAX_LINES + 1)
        .collect();
    if lines.len() > MAX_LINES {
        return Err(format!(
            "coding integration merge exceeds {MAX_LINES} lines per file"
        ));
    }
    Ok(lines)
}

struct Edit<'a> {
    range: Range<usize>,
    replacement: &'a [&'a [u8]],
    span: Range<usize>,
}

impl Edit<'_> {
    fn line_aligned(&self) -> bool {
        self.range.len() == self.replacement.len()
    }

    // Split a one-for-one replacement at a base line boundary.
    fn take_prefix(&mut self, end: usize) -> Self {
        let range = self.range.start..end;
        let (replacement, rest) = self.replacement.split_at(range.len());
        self.range.start = end;
        self.span.start = end;
        self.replacement = rest;
        Self {
            span: range.clone(),
            range,
            replacement,
        }
    }

    fn precedes(&self, next: &Self) -> bool {
        self.span.end < next.span.start
            || (self.span.end == next.span.start
                && !(self.range.is_empty() && next.range.is_empty()))
    }
}

fn edits<'a>(
    base: &[&[u8]],
    side: &'a [&'a [u8]],
    deadline: Instant,
) -> Result<Vec<Edit<'a>>, String> {
    check_time(deadline)?;
    // Keep Myers' base coordinates. Compact can shift an insertion into a
    // preceding deletion when the replacement repeats a neighboring line.
    let mut capture = Replace::new(Capture::new());
    diff_slices_deadline(Algorithm::Myers, &mut capture, base, side, Some(deadline))
        .expect("Capture is infallible");
    // Myers can return an approximate edit script on timeout.
    check_time(deadline)?;
    let mut changes = capture
        .into_inner()
        .into_ops()
        .into_iter()
        .filter(|op| op.tag() != DiffTag::Equal)
        .peekable();
    let mut edits = Vec::new();
    let mut previous = 0;
    while let Some(op) = changes.next() {
        let range = op.old_range();
        let replacement = &side[op.new_range()];
        let next = changes.peek().map_or(base.len(), |op| op.old_range().start);

        // An insertion or deletion can slide across repeated lines. Include all
        // equivalent positions in conflict checks, bounded by neighboring edits.
        let repeated = if range.is_empty() {
            replacement
        } else if replacement.is_empty() {
            &base[range.clone()]
        } else {
            &[]
        };
        let left = base[previous..range.start]
            .iter()
            .rev()
            .zip(repeated.iter().rev().cycle())
            .take_while(|(a, b)| a == b)
            .count();
        let right = base[range.end..next]
            .iter()
            .zip(repeated.iter().cycle())
            .take_while(|(a, b)| a == b)
            .count();
        previous = range.end;
        edits.push(Edit {
            span: range.start - left..range.end + right,
            range,
            replacement,
        });
    }
    Ok(edits)
}

fn conflict(line: usize) -> String {
    format!(
        "coding integration conflict at base line {line}. Resolve the changes before integrating."
    )
}

#[cfg(test)]
pub(super) fn merge(
    base: &[u8],
    parent: &[u8],
    candidate: &[u8],
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    merge_with_edits(base, parent, candidate, deadline).map(|(combined, _)| combined)
}

// Each parent-only edit maps a half-open byte range in the merged output to
// the range of base bytes it replaced. Shared changes belong to the candidate.
pub(super) fn merge_with_edits(
    base: &[u8],
    parent: &[u8],
    candidate: &[u8],
    deadline: Instant,
) -> Result<(Vec<u8>, Vec<[usize; 4]>), String> {
    check_time(deadline)?;
    if [base, parent, candidate]
        .iter()
        .any(|input| input.len() > MAX_INPUT_BYTES)
    {
        return Err(format!(
            "coding integration merge exceeds {MAX_INPUT_BYTES} bytes per file"
        ));
    }
    let finish = |result| check_time(deadline).map(|()| result);
    if parent == candidate || parent == base {
        return finish((candidate.to_vec(), Vec::new()));
    }
    if candidate == base {
        return finish((parent.to_vec(), vec![[0, parent.len(), 0, base.len()]]));
    }

    let capacity = parent.len().max(candidate.len());
    let base = lines(base)?;
    let parent = lines(parent)?;
    let candidate = lines(candidate)?;
    let mut ours = edits(&base, &parent, deadline)?.into_iter().peekable();
    let mut theirs = edits(&base, &candidate, deadline)?.into_iter().peekable();
    let mut result = Vec::with_capacity(capacity);
    let mut parent_edits = Vec::new();
    let mut base_offset = 0;
    let mut pos = 0;
    loop {
        let (next, parent_only) = match (ours.peek_mut(), theirs.peek_mut()) {
            (Some(a), Some(b)) if a.range == b.range && a.replacement == b.replacement => {
                ours.next();
                (theirs.next(), false)
            }
            (Some(a), Some(b)) if a.precedes(b) => (ours.next(), true),
            (Some(a), Some(b)) if b.precedes(a) => (theirs.next(), false),
            // Myers groups adjacent replacements. Emit any unshared prefix
            // first, then consume the matching overlap once as candidate bytes.
            (Some(a), Some(b)) if a.line_aligned() && b.line_aligned() => {
                if a.range.start < b.range.start {
                    (Some(a.take_prefix(b.range.start)), true)
                } else if b.range.start < a.range.start {
                    (Some(b.take_prefix(a.range.start)), false)
                } else if let Some(offset) = a
                    .replacement
                    .iter()
                    .zip(b.replacement)
                    .position(|(x, y)| x != y)
                {
                    return Err(conflict(a.range.start + offset + 1));
                } else if a.range.end < b.range.end {
                    b.take_prefix(a.range.end);
                    (ours.next(), false)
                } else {
                    a.take_prefix(b.range.end);
                    (theirs.next(), false)
                }
            }
            (Some(a), Some(b)) => return Err(conflict(a.span.start.max(b.span.start) + 1)),
            (Some(_), None) => (ours.next(), true),
            (None, _) => (theirs.next(), false),
        };
        let Some(edit) = next else { break };
        // Removing the final newline and appending another line would fuse them.
        if !result.is_empty() && !result.ends_with(b"\n") {
            return Err(conflict(pos));
        }
        for line in &base[pos..edit.range.start] {
            result.extend_from_slice(line);
            base_offset += line.len();
        }
        let base_start = base_offset;
        base_offset += base[edit.range.clone()]
            .iter()
            .map(|line| line.len())
            .sum::<usize>();
        let start = result.len();
        for line in edit.replacement {
            result.extend_from_slice(line);
        }
        if parent_only {
            parent_edits.push([start, result.len(), base_start, base_offset]);
        }
        pos = edit.range.end;
    }
    for line in &base[pos..] {
        result.extend_from_slice(line);
    }
    finish((result, parent_edits))
}

pub(super) fn restore_candidate(
    base: &[u8],
    combined: &[u8],
    edits: &[[usize; 4]],
) -> Result<Vec<u8>, String> {
    if base.len() > MAX_INPUT_BYTES
        || combined.len() > 2 * MAX_INPUT_BYTES
        || edits.len() > MAX_LINES
    {
        return Err("coding integration restore exceeds the byte or edit limit".into());
    }
    let mut size = combined.len();
    let (mut previous, mut base_previous) = (0, 0);
    for &[start, end, from, to] in edits {
        if start < previous
            || start > end
            || end > combined.len()
            || from < base_previous
            || from > to
            || to > base.len()
            || (start == end && from == to)
        {
            return Err("invalid or overlapping coding integration edit ranges".into());
        }
        size = size - (end - start) + (to - from);
        previous = end;
        base_previous = to;
    }
    if size > MAX_INPUT_BYTES {
        return Err("restored coding candidate exceeds the byte limit".into());
    }
    let mut result = Vec::with_capacity(size);
    let mut pos = 0;
    for &[start, end, from, to] in edits {
        result.extend_from_slice(&combined[pos..start]);
        result.extend_from_slice(&base[from..to]);
        pos = end;
    }
    result.extend_from_slice(&combined[pos..]);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    fn merged(base: &[u8], parent: &[u8], candidate: &[u8], expected: &[u8]) {
        for (a, b) in [(parent, candidate), (candidate, parent)] {
            let (combined, edits) = merge_with_edits(base, a, b, deadline()).unwrap();
            assert_eq!(combined, expected);
            assert_eq!(restore_candidate(base, &combined, &edits).unwrap(), b);
        }
    }

    fn rejected(base: &[u8], parent: &[u8], candidate: &[u8], line: usize) {
        for (a, b) in [(parent, candidate), (candidate, parent)] {
            let error = merge(base, a, b, deadline()).unwrap_err();
            assert!(
                error.contains(&format!("conflict at base line {line}.")),
                "{error}"
            );
        }
    }

    #[test]
    fn adjacent_shared_changes_preserve_only_the_parent_specific_ranges() {
        let base = b"a\nb\nc\n";
        let parent = b"A\nB\nc\n";
        let candidate = b"A\nb\nC\n";
        let (combined, edits) = merge_with_edits(base, parent, candidate, deadline()).unwrap();
        assert_eq!(combined, b"A\nB\nC\n");
        assert_eq!(edits, [[2, 4, 2, 4]]);
        assert_eq!(
            restore_candidate(base, &combined, &edits).unwrap(),
            candidate
        );
        merged(base, candidate, parent, b"A\nB\nC\n");
        merged(base, parent, b"a\nB\nC\n", b"A\nB\nC\n");

        let parent = b"A\r\nlonger\nC";
        let candidate = b"a\nlonger\nc\n";
        let (combined, edits) = merge_with_edits(base, parent, candidate, deadline()).unwrap();
        assert_eq!(combined, parent);
        assert_eq!(edits, [[0, 3, 0, 2], [10, 11, 4, 6]]);
        assert_eq!(
            restore_candidate(base, &combined, &edits).unwrap(),
            candidate
        );
    }

    #[test]
    fn adjacent_shared_changes_still_reject_disagreement_or_ambiguous_alignment() {
        let base = b"a\nb\nc\n";
        rejected(base, b"A\nB\nc\n", b"A\nX\nC\n", 2);
        rejected(base, b"A\nB\nextra\nc\n", b"A\nb\nC\n", 1);
        rejected(base, b"A\nc\n", b"A\nb\nC\n", 1);
        rejected(base, b"A\nB\nc\n", b"a\nextra\nb\nc\n", 2);
    }

    #[test]
    fn restore_keeps_shared_edits_and_reverts_only_parent_bytes() {
        let base = b"old\nkeep\nparent\nkeep\nchild\n";
        let parent = b"shared\nkeep\nP\nkeep\nchild\n";
        let candidate = b"shared\nkeep\nparent\nkeep\nC\n";
        let (combined, edits) = merge_with_edits(base, parent, candidate, deadline()).unwrap();
        assert_eq!(combined, b"shared\nkeep\nP\nkeep\nC\n");
        assert_eq!(edits, [[12, 14, 9, 16]]);
        assert_eq!(
            restore_candidate(base, &combined, &edits).unwrap(),
            candidate
        );
        assert!(
            merge_with_edits(base, parent, parent, deadline())
                .unwrap()
                .1
                .is_empty()
        );
    }

    #[test]
    fn restore_maps_insertions_and_deletions_after_multibyte_text() {
        let base = b"a\nb\nc\nd\n";
        let parent = b"a\nb\nnew\r\nc\n";
        let candidate = "甲\nb\nc\nd\n".as_bytes();
        let (combined, edits) = merge_with_edits(base, parent, candidate, deadline()).unwrap();
        assert_eq!(combined, "甲\nb\nnew\r\nc\n".as_bytes());
        assert_eq!(edits, [[6, 11, 4, 4], [13, 13, 6, 8]]);
        assert_eq!(
            restore_candidate(base, &combined, &edits).unwrap(),
            candidate
        );
        merged(b"a\nb\nc\n", b"b\n", b"a\nc\n", b"");
    }

    #[test]
    fn restore_rejects_invalid_ranges_and_excess_edits() {
        let invalid =
            |edits: &[[usize; 4]]| assert!(restore_candidate(b"abc", b"xyz", edits).is_err());
        invalid(&[[0, usize::MAX, 0, 1]]);
        invalid(&[[0, 1, 0, 4]]);
        invalid(&[[1, 0, 0, 1]]);
        invalid(&[[0, 1, 1, 0]]);
        invalid(&[[0, 2, 0, 1], [1, 3, 1, 2]]);
        invalid(&[[0, 1, 0, 2], [1, 2, 1, 3]]);
        invalid(&[[1, 1, 1, 1]]);
        let many = vec![[0; 4]; MAX_LINES + 1];
        assert!(
            restore_candidate(b"", b"", &many)
                .unwrap_err()
                .contains("limit")
        );
    }

    #[test]
    fn preserves_line_endings_whitespace_and_unterminated_last_line() {
        merged(
            b"a\r\nb\n\n c\t",
            b"\tA  \r\nb\n\n c\t",
            b"a\r\nB \n\n C\t",
            b"\tA  \r\nB \n\n C\t",
        );
        merged(b"x\ny\n", b"x\r\ny\n", b"x\nY", b"x\r\nY");
        merged(b"a\nb", b"A\nb", b"a\nb\n", b"A\nb\n");
    }

    #[test]
    fn merges_insertions_deletions_and_shared_changes_once() {
        merged(b"a\nb\nc\n", b"X\na\nb\nc\n", b"a\nc\nY", b"X\na\nc\nY");
        merged(b"a\nb\nc\n", b"a\nX\nb\nc\n", b"a\nB\nc\n", b"a\nX\nB\nc\n");
        merged(
            b"a\nb\nc\n",
            b"X\na\nb\nC\n",
            b"X\na\nb\nc\n",
            b"X\na\nb\nC\n",
        );
        merged(b"a\nb\nc\n", b"A\nb\nC\n", b"A\nb\nc\n", b"A\nb\nC\n");
        merged(b"", b"", b"new", b"new");
        merged(b"old", b"", b"", b"");
    }

    #[test]
    fn rejects_overlaps_and_competing_insertions_with_base_line_numbers() {
        rejected(b"a\nb\nc\n", b"a\nB\nc\n", b"a\nX\nc\n", 2);
        rejected(b"a\nb\nc\n", b"a\n", b"a\nb\nC\n", 3);
        rejected(b"a\nb\nc\n", b"a\n", b"a\nb\nX\nc\n", 3);
        rejected(b"a\nb\n", b"a\nX\nb\n", b"a\nY\nb\n", 2);
        rejected(b"", b"x", b"y", 1);
        rejected(b"a\nb\n", b"a\nb", b"a\nb\nc\n", 2);
    }

    #[test]
    fn ambiguous_repeated_lines_only_block_nearby_edits() {
        rejected(b"a\na\nb\n", b"a\nb\n", b"A\na\nb\n", 1);
        rejected(b"a\na\nb\n", b"a\nb\n", b"a\nA\nb\n", 2);
        merged(b"a\na\nb\n", b"a\nb\n", b"a\na\nB\n", b"a\nB\n");
    }

    #[test]
    fn replacing_lines_with_a_duplicate_of_the_next_line_keeps_base_coordinates() {
        merged(b"a\na\nb\n", b"a\na\nB\n", b"b\nb\nb\n", b"b\nb\nB\n");
        rejected(b"a\na\nb\n", b"", b"b\nb\nb\n", 1);
    }

    #[test]
    fn bounds_work_before_diffing() {
        assert!(
            merge(b"a", b"b", b"c", Instant::now())
                .unwrap_err()
                .contains("timed out")
        );
        let dense = vec![b'\n'; MAX_LINES + 1];
        assert!(
            merge(b"a", &dense, b"c", deadline())
                .unwrap_err()
                .contains("lines")
        );
    }
}
