//! Choose the text window after the byte reader has checked ownership and range.
use codepursuit_storage::ToolOutputPage;

/// Foreground offsets count retained bytes. End the page at a capture gap so
/// unrelated head and tail bytes cannot decode as a single character.
pub(crate) fn retained(mut page: ToolOutputPage) -> Result<ToolOutputPage, &'static str> {
    let end = page.offset + page.bytes.len() as u64;
    if page.unavailable_bytes > 0 && page.offset < page.head_bytes && end >= page.head_bytes {
        page.bytes
            .truncate((page.head_bytes - page.offset) as usize);
        page.next_offset = (page.head_bytes < page.stored_bytes).then_some(page.head_bytes);
        return Ok(page);
    }
    align_end(page, false)
}

/// Background offsets count original bytes. Only live EOF can acquire the
/// missing suffix of a character after the current snapshot.
pub(crate) fn background(page: ToolOutputPage) -> Result<ToolOutputPage, &'static str> {
    let end = page.offset + page.bytes.len() as u64;
    let at_eof = end == page.stored_bytes + page.unavailable_bytes;
    align_end(page, at_eof)
}

fn align_end(mut page: ToolOutputPage, at_eof: bool) -> Result<ToolOutputPage, &'static str> {
    let len = page.bytes.len();
    if page.next_offset != Some(page.offset + len as u64) {
        // Settled EOF or a jump over missing bytes. Nothing can complete a fragment here.
        return Ok(page);
    }
    // Check just the possible unfinished scalar. Earlier bytes can be binary.
    for n in 1..=len.min(3) {
        let suffix = &page.bytes[len - n..];
        if str::from_utf8(suffix).is_err_and(|error| error.error_len().is_none()) {
            if n == len && !at_eof {
                return Err(
                    "max_bytes is too small for the next UTF-8 character. Retry at the same offset with at least 4 bytes.",
                );
            }
            page.bytes.truncate(len - n);
            page.next_offset = Some(page.offset + (len - n) as u64);
            break;
        }
    }
    Ok(page)
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_storage::page_retained_background_output;

    #[test]
    fn every_utf8_split_survives_binary_prefixes_and_an_unbroken_head_tail_seam() {
        for ch in ["é", "路", "🧪"] {
            let data = [b"\xff\x00z", ch.as_bytes(), b"!"].concat();
            for n in 1..ch.len() {
                let (head, tail) = data.split_at(3 + n);
                for live in [true, false] {
                    let read = |offset| {
                        let raw = page_retained_background_output(
                            head,
                            tail,
                            0,
                            offset,
                            head.len() as u32,
                            live,
                        )
                        .unwrap();
                        background(raw).unwrap()
                    };
                    let first = read(0);
                    assert_eq!(first.bytes, b"\xff\x00z");
                    assert_eq!(first.next_offset, Some(3));
                    let next = read(first.next_offset.unwrap());
                    assert!(next.bytes.starts_with(ch.as_bytes()));
                    assert_eq!(next.bytes, data[3..3 + next.bytes.len()]);
                }
            }
        }
    }

    #[test]
    fn a_gap_never_completes_a_character_or_retries_the_head() {
        let (head, tail) = "🧪".as_bytes().split_at(2);
        let page = ToolOutputPage {
            bytes: [head, tail].concat(),
            offset: 0,
            stored_bytes: 4,
            head_bytes: 2,
            unavailable_bytes: 32,
            next_offset: None,
        };
        let first = retained(page).unwrap();
        assert_eq!(first.bytes, head);
        assert_eq!(first.next_offset, Some(2));
        for live in [true, false] {
            let read = |offset| {
                background(
                    page_retained_background_output(head, tail, 32, offset, 8, live).unwrap(),
                )
                .unwrap()
            };
            assert_eq!(read(0).bytes, head);
            assert_eq!(read(0).next_offset, Some(34));
            assert_eq!(read(17).next_offset, Some(34));
            assert_eq!(read(34).bytes, tail);
            assert_eq!(read(34).next_offset, live.then_some(36));
        }
    }

    #[test]
    fn incomplete_eof_is_pollable_only_while_live_and_a_tiny_limit_never_loops() {
        for n in 1..4 {
            let emoji = "🧪".as_bytes();
            let prefix = &emoji[..n];
            let page = |bytes: &[u8], live| {
                background(
                    page_retained_background_output(bytes, b"", 0, 0, n as u32, live).unwrap(),
                )
            };
            let live = page(prefix, true).unwrap();
            assert!(live.bytes.is_empty());
            assert_eq!(live.next_offset, Some(0));
            let closed = page(prefix, false).unwrap();
            assert_eq!(closed.bytes, prefix);
            assert_eq!(closed.next_offset, None);
            assert!(page(emoji, false).unwrap_err().contains("max_bytes"));
        }
    }
}
