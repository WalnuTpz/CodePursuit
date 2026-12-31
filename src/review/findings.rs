use pulldown_cmark::{Event, Options, Parser, Tag};
use std::ops::Range;

/// Returns complete source lines, without line endings, for a consecutive F1..Fn sequence.
/// Returns None when no sequence is present or a numbered line is malformed or ambiguous.
pub(crate) fn original_headers(summary: &str) -> Option<Vec<&str>> {
    let mut headers = Vec::new();
    for line in numbered_lines(summary) {
        let (digits, suffix) = number_prefix(line);
        if digits.is_empty() {
            // Other bracketed words, such as [File], are ordinary prose.
            if suffix
                .chars()
                .next()
                .is_none_or(|c| c.is_numeric() || c.is_whitespace() || matches!(c, ']' | '+' | '-'))
            {
                return None;
            }
            continue;
        }
        let id = canonical_id(digits)?;
        let body = suffix.strip_prefix(']')?;
        if id != headers.len() + 1 || !has_body(body) {
            return None;
        }
        headers.push(line);
    }
    (!headers.is_empty()).then_some(headers)
}

/// The parent keeps the original, short evidence lines even if the prose summary ends earlier.
/// The Workspace and child Session are bound by the corresponding review start record.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Finding {
    pub(crate) number: usize,
    pub(crate) header: String,
    pub(crate) path: String,
    line: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    read_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    diff_version: Option<String>,
    /// Identifies the enclosing patch, never a file content version.
    #[serde(skip_serializing_if = "Option::is_none")]
    aggregate_diff_version: Option<String>,
}

fn location<'a>(header: &str, workspace: &str, paths: &'a [String]) -> Option<(&'a str, u64)> {
    let (_, body) = header.split_once("] ")?;
    let (priority, text) = body.split_once(' ')?;
    if !matches!(
        priority,
        "[P0]" | "[P1]" | "[P2]" | "[P3]" | "P0" | "P1" | "P2" | "P3"
    ) {
        return None;
    }
    paths.iter().find_map(|path| {
        let (line, evidence) = evidence_line(text, workspace, path)?;
        // Treat the review template's explicit section labels as notes, even
        // when the author also gave them an ID and priority.
        let token = evidence.split_whitespace().next()?;
        let label = token.trim_matches(['[', ']', ':', '.', '：', '。']);
        if ["Excluded", "Suggestion", "Suggestions", "Coverage"]
            .iter()
            .any(|word| label.eq_ignore_ascii_case(word))
            && (label != token || token == evidence)
        {
            return None;
        }
        Some((path.as_str(), line))
    })
}

fn evidence_line<'a>(text: &'a str, workspace: &str, path: &str) -> Option<(u64, &'a str)> {
    let location = text
        .strip_prefix(workspace)
        .and_then(|s| s.strip_prefix(' '))
        .unwrap_or(text);
    let suffix = location.strip_prefix(path)?.strip_prefix(':')?;
    let (line, evidence) = suffix.split_once(char::is_whitespace)?;
    let line = line.strip_suffix(':').unwrap_or(line).parse::<u64>().ok()?;
    let evidence = evidence.trim();
    (line != 0 && !evidence.is_empty()).then_some((line, evidence))
}

pub(crate) fn index(
    answer: &str,
    review: &codepursuit_protocol::ReviewStartedPayload,
    coverage: Option<&super::coverage::ReviewCoverage>,
) -> Result<(Vec<Finding>, usize), &'static str> {
    let Some(headers) = original_headers(answer) else {
        return Ok((Vec::new(), 0));
    };
    let mut items = Vec::new();
    let mut missing_evidence = 0;
    let mut bytes = 2;
    for (index, header) in headers.into_iter().enumerate() {
        let Some((path, line)) =
            location(header, review.workspace_id.as_str(), &review.selected_paths)
        else {
            continue;
        };
        let finding = Finding {
            number: index + 1,
            header: header.to_owned(),
            path: path.to_owned(),
            line,
            read_version: coverage
                .filter(|_| review.scope != "staged")
                .and_then(|c| c.read_version(path))
                .map(str::to_owned),
            diff_version: coverage
                .and_then(|c| c.patch_version(path))
                .map(str::to_owned),
            aggregate_diff_version: coverage
                .and_then(|c| c.aggregate_version(path))
                .map(str::to_owned),
        };
        if finding.read_version.is_none()
            && finding.diff_version.is_none()
            && finding.aggregate_diff_version.is_none()
        {
            missing_evidence += 1;
            continue;
        }
        // Do not publish a partial index or send an unbounded list back to the child.
        bytes += usize::from(!items.is_empty())
            + serde_json::to_vec(&finding)
                .expect("finding is serializable")
                .len();
        if bytes > super::MAX_REVIEW_TASK_BYTES {
            return Err(
                "The finding index exceeded 8 KiB. Narrow the review selection to recheck these findings by number.",
            );
        }
        items.push(finding);
    }
    Ok((items, missing_evidence))
}

pub(crate) fn recheck(
    summary: &mut String,
    originals: &[Finding],
    coverage: Option<&super::coverage::ReviewCoverage>,
    workspace: &codepursuit_platform::ManagedWorkspace,
    includes_index: bool,
) -> (serde_json::Value, bool) {
    let mut reported = serde_json::Map::new();
    let mut versions = std::collections::BTreeMap::new();

    let workspace_id = workspace.binding().workspace_id().as_str();
    let outcomes = parse_dispositions(
        summary,
        &originals.iter().map(|f| f.number).collect::<Vec<_>>(),
    );
    for (finding, outcome) in originals.iter().zip(outcomes) {
        let Some(mut status) = located_disposition(outcome, workspace_id, &finding.path) else {
            continue;
        };
        if status == "resolved" {
            let path = &finding.path;
            let read = coverage.and_then(|c| c.read_version(path));
            let verified = !includes_index
                && read.is_some_and(|version| {
                    if finding
                        .read_version
                        .as_deref()
                        .is_none_or(|old| old == version)
                    {
                        return false;
                    }
                    versions
                        .entry(path)
                        .or_insert_with(|| {
                            let target =
                                codepursuit_core::WorkspaceRelativePathV1::new(path).ok()?;
                            Some(
                                workspace
                                    .read_file_metadata(&target)
                                    .ok()?
                                    .read_version()
                                    .to_owned(),
                            )
                        })
                        .as_deref()
                        == Some(version)
                });
            if !verified {
                status = "unverified";
            }
        }
        reported.insert(format!("F{}", finding.number), serde_json::json!(status));
    }
    let suppressed_fix = suppress_unconfirmed(summary, &reported);
    (serde_json::Value::Object(reported), suppressed_fix)
}

/// Keep the child answer intact. Only a verified, unambiguous resolution may
/// appear as resolved in the parent. Return whether a fix claim was suppressed.
pub(crate) fn suppress_unconfirmed(
    summary: &mut String,
    reported: &serde_json::Map<String, serde_json::Value>,
) -> bool {
    use pulldown_cmark::TagEnd;

    // Only a top-level disposition can earn a verified status. A formatted
    // claim with the same ID must not inherit that status in the parent.
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut parents = Vec::new();
    let mut first = false;
    let mut replacements = Vec::new();
    let mut suppressed_fix = false;
    for (event, range) in Parser::new_ext(summary, options).into_offset_iter() {
        let top = matches!(parents.as_slice(), [TagEnd::Paragraph]);
        let in_heading = matches!(parents.last(), Some(TagEnd::Heading(_)));
        let in_list = matches!(parents.first(), Some(TagEnd::List(_)))
            && matches!(parents.last(), Some(TagEnd::Item | TagEnd::Paragraph));
        let at_start = std::mem::take(&mut first);
        match event {
            Event::Start(tag) => {
                parents.push(tag.to_end());
                first = matches!(tag, Tag::Paragraph | Tag::Item | Tag::Heading { .. });
                if !matches!(tag, Tag::Strong | Tag::Emphasis | Tag::Link { .. }) {
                    continue;
                }
            }
            Event::End(_) => {
                parents.pop();
                continue;
            }
            Event::SoftBreak | Event::HardBreak | Event::TaskListMarker(_) => {
                first = true;
                continue;
            }
            Event::Text(_) => {}
            _ => continue,
        }
        if !(at_start && (top || in_list || in_heading)) {
            continue;
        }
        let start = range.start;
        let line = summary[start..].split(['\r', '\n']).next().unwrap();
        let marker = line.trim_start_matches(['*', '_']);
        if !marker.starts_with("[F") {
            continue;
        }
        let (digits, suffix) = number_prefix(marker);
        let Some(id) = canonical_id(digits) else {
            continue;
        };
        let status = reported.get(&format!("F{id}")).and_then(|s| s.as_str());
        let canonical = top
            && marker == line
            && (start == 0 || matches!(summary.as_bytes()[start - 1], b'\n' | b'\r'));
        let rejected_fix =
            suffix.starts_with(" resolved]") && (!canonical || status != Some("resolved"));
        if rejected_fix || (suffix.starts_with(" still present]") && status == Some("unverified")) {
            suppressed_fix |= rejected_fix;
            // Keep optional closing hashes on ATX headings outside the claim.
            let mut claim = line;
            if in_heading {
                let text = line.trim_end_matches([' ', '\t']).trim_end_matches('#');
                if text.ends_with([' ', '\t']) {
                    claim = text.trim_end_matches([' ', '\t']);
                }
            }
            replacements.push((start..start + claim.len(), id));
        }
    }
    for (range, id) in replacements.into_iter().rev() {
        summary.replace_range(range, &format!("[F{id} unverified]"));
    }
    suppressed_fix
}

/// Matches explicit recheck outcomes to the original IDs, retaining omissions.
/// Repeated mentions of a canonical original ID are ambiguous, even if malformed.
#[cfg(test)]
fn dispositions(summary: &str, count: usize) -> Vec<Option<&'static str>> {
    dispositions_for(summary, &(1..=count).collect::<Vec<_>>())
}

#[cfg(test)]
fn dispositions_for(summary: &str, numbers: &[usize]) -> Vec<Option<&'static str>> {
    parse_dispositions(summary, numbers)
        .into_iter()
        .map(|outcome| outcome.map(|(status, _)| status))
        .collect()
}

fn located_disposition(
    outcome: Option<(&'static str, &str)>,
    workspace: &str,
    path: &str,
) -> Option<&'static str> {
    let (status, body) = outcome?;
    // A revision may move both findings in one file. Check the path for this ID
    // and require a current location without pinning the original line.
    if matches!(status, "resolved" | "still present")
        && evidence_line(body, workspace, path).is_none()
    {
        return Some("unverified");
    }
    Some(status)
}

fn parse_dispositions<'a>(
    summary: &'a str,
    numbers: &[usize],
) -> Vec<Option<(&'static str, &'a str)>> {
    let mut outcomes = vec![None; numbers.len()];
    let mut seen = vec![false; numbers.len()];
    for line in numbered_lines(summary) {
        let (digits, suffix) = number_prefix(line);
        let Some(index) = canonical_id(digits).and_then(|id| numbers.binary_search(&id).ok())
        else {
            continue;
        };
        if !suffix.is_empty()
            && !suffix.starts_with(']')
            && !suffix.starts_with(char::is_whitespace)
        {
            continue;
        }
        if seen[index] {
            outcomes[index] = Some(("ambiguous", ""));
        } else {
            seen[index] = true;
            outcomes[index] = disposition(suffix);
        }
    }
    outcomes
}

fn disposition(suffix: &str) -> Option<(&'static str, &str)> {
    let (status, body) = suffix.strip_prefix(' ')?.split_once(']')?;
    let status = match status {
        "resolved" => "resolved",
        "still present" => "still present",
        "unverified" => "unverified",
        _ => return None,
    };
    has_body(body).then_some((status, body.trim_start()))
}

fn has_body(body: &str) -> bool {
    body.starts_with(char::is_whitespace) && !body.trim().is_empty()
}

fn number_prefix(line: &str) -> (&str, &str) {
    // Callers pass a line or link source beginning with this literal prefix.
    let rest = &line[2..];
    let end = rest.bytes().take_while(u8::is_ascii_digit).count();
    rest.split_at(end)
}

fn canonical_id(digits: &str) -> Option<usize> {
    if digits.is_empty() || digits.starts_with('0') {
        return None;
    }
    digits.parse().ok()
}

fn numbered_link_source(source: &str) -> bool {
    if !source.starts_with("[F") {
        return false;
    }
    let (digits, suffix) = number_prefix(source);
    !digits.is_empty()
        && matches!(
            suffix,
            "]" | " resolved]" | " still present]" | " unverified]"
        )
}

/// Source offsets of Markdown soft breaks adjacent to top-level numbered lines.
pub(crate) fn display_line_breaks(summary: &str) -> Vec<usize> {
    let mut breaks = Vec::new();
    let mut numbered_end = None;
    let mut previous_break: Option<Range<usize>> = None;
    for part in paragraph_parts(summary) {
        match part {
            ParagraphPart::NumberedLine { start, line } => {
                let (digits, suffix) = number_prefix(line);
                if !digits.is_empty() && (suffix.starts_with(']') || suffix.starts_with(' ')) {
                    if let Some(range) = &previous_break
                        && range.end == start
                        && breaks.last() != Some(&range.start)
                    {
                        breaks.push(range.start);
                    }
                    numbered_end = Some(start + line.len());
                }
            }
            ParagraphPart::SoftBreak(range) => {
                if numbered_end == Some(range.start) {
                    breaks.push(range.start);
                }
                previous_break = Some(range);
            }
        }
    }
    breaks
}

enum ParagraphPart<'a> {
    NumberedLine { start: usize, line: &'a str },
    SoftBreak(Range<usize>),
}

// Markdown's lazy block quote and list continuations may start at column zero.
// Select source lines from top-level paragraphs instead of filtering line prefixes.
fn numbered_lines(summary: &str) -> impl Iterator<Item = &str> {
    paragraph_parts(summary).filter_map(|part| match part {
        ParagraphPart::NumberedLine { line, .. } => Some(line),
        ParagraphPart::SoftBreak(_) => None,
    })
}

fn paragraph_parts(summary: &str) -> impl Iterator<Item = ParagraphPart<'_>> {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut depth = 0;
    let mut in_paragraph = false;
    Parser::new_ext(summary, options)
        .into_offset_iter()
        .filter_map(move |(event, range)| {
            let in_top_paragraph = in_paragraph && depth == 1;
            let is_text = in_top_paragraph
                && match &event {
                    Event::Text(_) => true,
                    Event::Start(Tag::Link { .. }) => numbered_link_source(&summary[range.clone()]),
                    _ => false,
                };
            let is_soft_break = in_top_paragraph && matches!(&event, Event::SoftBreak);
            match event {
                Event::Start(tag) => {
                    if depth == 0 {
                        in_paragraph = matches!(tag, Tag::Paragraph);
                    }
                    depth += 1;
                }
                Event::End(_) => {
                    depth -= 1;
                    if depth == 0 {
                        in_paragraph = false;
                    }
                }
                _ => {}
            }
            if is_soft_break {
                return Some(ParagraphPart::SoftBreak(range));
            }
            if !is_text
                || (range.start != 0
                    && !matches!(summary.as_bytes()[range.start - 1], b'\n' | b'\r'))
            {
                return None;
            }
            let line = summary[range.start..].split(['\r', '\n']).next()?;
            line.starts_with("[F")
                .then_some(ParagraphPart::NumberedLine {
                    start: range.start,
                    line,
                })
        })
}

#[cfg(test)]
mod tests {
    use super::{display_line_breaks, dispositions, original_headers};

    fn recheck_dispositions(
        summary: &str,
        originals: &[(usize, &str)],
    ) -> Vec<Option<&'static str>> {
        let numbers = originals.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        super::parse_dispositions(summary, &numbers)
            .into_iter()
            .zip(originals)
            .map(|(outcome, (_, path))| super::located_disposition(outcome, "checkout", path))
            .collect()
    }

    #[test]
    fn recheck_requires_the_original_workspace_and_path_for_each_id() {
        let originals = [(1, "stock/ledger.py"), (2, "stock/report.py")];
        let mut summary = "[F2 still present] checkout stock/ledger.py:5 Duplicate ID.\n\
                           [F1 resolved] checkout stock/report.py:2 End date is now exclusive."
            .to_owned();
        let outcomes = recheck_dispositions(&summary, &originals);
        assert_eq!(outcomes, vec![Some("unverified"), Some("unverified")]);
        let reported = originals
            .iter()
            .zip(outcomes)
            .map(|((id, _), status)| (format!("F{id}"), serde_json::json!(status)))
            .collect();
        assert!(super::suppress_unconfirmed(&mut summary, &reported));
        assert_eq!(summary, "[F2 unverified]\n[F1 unverified]");

        for claim in [
            "other stock/ledger.py:5 Warehouse is in the key.",
            "stock/ledger.py.bak:5 Warehouse is in the key.",
            "Warehouse is in the key.",
            "checkout stock/ledger.py No line.",
            "checkout stock/ledger.py:0 No line.",
            "checkout stock/ledger.py:5",
        ] {
            let text = format!("[F1 resolved] {claim}");
            assert_eq!(
                recheck_dispositions(&text, &originals),
                vec![Some("unverified"), None],
                "{claim}"
            );
        }
    }

    #[test]
    fn recheck_accepts_moved_lines_in_one_file_in_any_order() {
        let originals = [(1, "billing/refund.py"), (3, "billing/refund.py")];
        for prefix in ["", "checkout "] {
            let summary = format!(
                "[F3 still present] {prefix}billing/refund.py:8: Fee still exceeds its cap.\n\
                 [F1 resolved] {prefix}billing/refund.py:4 Refund now uses cents."
            );
            assert_eq!(
                recheck_dispositions(&summary, &originals),
                vec![Some("resolved"), Some("still present")]
            );
        }
    }

    #[test]
    fn recheck_detects_a_conflict_beyond_the_summary_limit() {
        let mut text = format!(
            "[F1 resolved] fixed\n\n{}\n\n[F1 still present] regression",
            "x".repeat(12 * 1024)
        );
        assert_eq!(
            super::dispositions_for(&text, &[1]),
            vec![Some("ambiguous")]
        );
        super::suppress_unconfirmed(&mut text, &serde_json::Map::new());
        let (summary, _) = crate::research::split_summary(text);
        assert!(summary.starts_with("[F1 unverified]"));
        assert!(!summary.contains("[F1 resolved]"));
        assert!(summary.len() <= 8192);
    }

    #[test]
    fn rejected_or_duplicate_resolutions_do_not_show_as_fixed() {
        let mut summary = "[F3 resolved] complete\n[F1 resolved] duplicate\n[F1 still present] remains\n[F2 resolved] excluded\n\n~~~\n[F4 resolved] example\n~~~".to_owned();
        assert_eq!(
            super::dispositions_for(&summary, &[1, 3]),
            vec![Some("ambiguous"), Some("resolved")]
        );
        let mut reported = serde_json::Map::new();
        reported.insert("F3".to_owned(), serde_json::json!("resolved"));
        let bytes = summary.len();
        super::suppress_unconfirmed(&mut summary, &reported);
        assert!(summary.len() <= bytes);
        assert!(summary.contains("[F3 resolved] complete"));
        assert!(summary.contains("[F4 resolved] example"));
        assert!(summary.contains("[F1 unverified]"));
        assert!(summary.contains("[F2 unverified]"));
        assert!(!summary.contains("[F1 resolved]"));
        assert!(!summary.contains("[F2 resolved]"));
    }

    #[test]
    fn a_number_alone_does_not_make_an_observation_a_defect() {
        let paths = vec![
            "stock/report.py".to_owned(),
            "stock/legacy report.py".to_owned(),
        ];
        let parse = |s: &str| super::location(s, "checkout", &paths);
        assert_eq!(
            parse("[F2] [P0] checkout stock/report.py:2 End day counted twice"),
            Some(("stock/report.py", 2))
        );
        assert_eq!(
            parse("[F1] P1 checkout stock/report.py:3: shipping_cents(5000) = 799"),
            Some(("stock/report.py", 3))
        );
        assert_eq!(
            parse("[F1] [P1] stock/legacy report.py:7 Loses a row"),
            Some(("stock/legacy report.py", 7))
        );
        assert_eq!(
            parse("[F1] [P1] checkout stock/report.py:3 Excluded days still pass the filter"),
            Some(("stock/report.py", 3))
        );
        for line in [
            "[F2] [P2] checkout stock/report.py:3 Excluded. Equivalent sort. No regression.",
            "[F3] [P1] checkout stock/report.py:2 Suggestion: improve the tests.",
            "[F4] [P0] checkout stock/report.py:1 [Coverage] Read the whole file.",
            "[F3] Excluded checkout stock/report.py:3 Sort equivalent. No regression.",
            "[F4] Suggestion add another test",
            "[F5] Coverage stock/report.py:3 read",
            "[F6] [P1] other.py:4 Not a selected path",
            "[F7] [P1] checkout stock/report.py:0 Missing line",
            "[F8] [P2] checkout stock/report.py:3",
        ] {
            assert_eq!(parse(line), None, "{line}");
        }
    }

    #[test]
    fn original_headers_preserves_source_lines_across_messages() {
        let summary = "审查结果：\r\n[F1] src/billing.rs:12 退款金额错误  \r\n\
                       [F2] src/billing.rs:28 免运费门槛错误\r\n\r\n\
                       第二条消息：\r\n[F3] src/购物.rs:7 库存不足\r\n";
        assert_eq!(
            original_headers(summary),
            Some(vec![
                "[F1] src/billing.rs:12 退款金额错误  ",
                "[F2] src/billing.rs:28 免运费门槛错误",
                "[F3] src/购物.rs:7 库存不足",
            ])
        );
    }

    #[test]
    fn original_headers_rejects_malformed_or_ambiguous_numbering() {
        for summary in [
            "No actionable findings.",
            "[F1]",
            "[F1]   ",
            "[F1]missing space",
            "[F0] zero",
            "[F01] leading zero",
            "[F1] one\n[F3] gap",
            "[F2] two\n[F1] out of order",
            "[F1] one\n[F1] duplicate",
            "[F1] one\n[F2]",
            "[F1] one\n[F2 missing bracket",
            "[F1] one\n[F2x] malformed ID",
            "[F1] one\n[F-2] negative ID",
            "[F1] one\n[F２] non-ASCII ID",
            "[F9999999999999999999999999999999999999999] overflow",
        ] {
            assert_eq!(original_headers(summary), None, "{summary:?}");
        }
        assert_eq!(
            original_headers("[File] prose\n[F1] valid"),
            Some(vec!["[F1] valid"])
        );
    }

    #[test]
    fn ignores_markdown_examples_including_lazy_container_continuations() {
        let summary = "# Examples\n\n\
                       > Quoted text\n\
                       [F9] lazy quote continuation\n\n\
                       - List item\n\
                       [F8] lazy list continuation\n\n\
                       ````markdown\n```\n[F7] fenced example\n```\n````\n\n\
                       ~~~text\n[F6] tilde fence\n~~~\n\n    [F5] indented code\n\n\
                       An inline `code span\n[F4] spanning lines\n` is not prose.\n\n\
                       [F1] actual finding\n[F2] another finding";
        assert_eq!(
            original_headers(summary),
            Some(vec!["[F1] actual finding", "[F2] another finding"])
        );

        let recheck = "[F1 resolved] fixed\n\n\
                       > quoted\n[F1 still present] lazy quote\n\n\
                       - example\n[F1 unverified] lazy list\n\n\
                       ```text\n[F1 unverified] fenced\n```\n\n\
                       [F2 still present] current evidence";
        assert_eq!(
            dispositions(recheck, 2),
            vec![Some("resolved"), Some("still present")]
        );
    }

    #[test]
    fn numbered_lines_must_be_top_level_prose_even_inside_inline_markup() {
        let summary = "*Emphasized example\n[F9] only part of the example*\n\n\
                       A [linked example\n[F8] also inside the link](https://example.test)\n\n\
                       [F1] actual finding\n\n[F1]: https://example.test/finding";
        assert_eq!(original_headers(summary), Some(vec!["[F1] actual finding"]));

        let recheck = "*[F1 resolved] this line is emphasized*\n\n\
                       *Example\n[F1 resolved] nested text*\n\n\
                       [F1 unverified] current evidence";
        assert_eq!(dispositions(recheck, 1), vec![Some("unverified")]);
    }

    #[test]
    fn ordinary_f1_links_do_not_hide_numbered_review() {
        for link in ["[F1 help](docs/help.md)", "[F1](docs/f1.md)", "[F1 help]"] {
            let summary = format!(
                "See\n{link}\nfor instructions.\n\n[F1] actual finding\n\n\
                 [F1 help]: docs/help.md\n[F1]: docs/finding.md"
            );
            assert_eq!(
                original_headers(&summary),
                Some(vec!["[F1] actual finding"]),
                "{summary:?}"
            );
        }
    }

    #[test]
    fn ordinary_f1_links_do_not_make_explicit_dispositions_ambiguous() {
        for link in ["[F1 help](docs/help.md)", "[F1](docs/f1.md)", "[F1 help]"] {
            for status in ["resolved", "still present", "unverified"] {
                let summary = format!(
                    "See\n{link}\nfor instructions.\n\n[F1 {status}] evidence\n\n\
                     [F1 help]: docs/help.md\n[F1 {status}]: docs/evidence.md"
                );
                assert_eq!(dispositions(&summary, 1), vec![Some(status)], "{summary:?}");
            }
        }
    }

    #[test]
    fn recheck_matches_ids_even_when_order_and_lines_change() {
        let initial = "[F1] billing.py:12 refund loses cents\n\
                       [F2] billing.py:28 shipping threshold is wrong\n\
                       [F3] inventory.py:8 missing stock check";
        let headers = original_headers(initial).unwrap();
        let recheck = "[F3 unverified] inventory.py was unavailable\n\n\
                       [F2 still present] billing.py:50 threshold remains wrong\n\n\
                       [F1 resolved] billing.py:19 refund now uses cents";
        assert_eq!(
            dispositions(recheck, headers.len()),
            vec![Some("resolved"), Some("still present"), Some("unverified")]
        );
        assert_eq!(headers[0], "[F1] billing.py:12 refund loses cents");
        assert_eq!(headers[1], "[F2] billing.py:28 shipping threshold is wrong");
    }

    #[test]
    fn same_file_omission_and_unknown_ids_do_not_infer_a_disposition() {
        let headers = original_headers(
            "[F1] billing.py:12 refund is wrong\n[F2] billing.py:28 threshold is wrong",
        )
        .unwrap();
        let recheck = "[F1 resolved] billing.py:19 refund fixed\n\
                       [F3 still present] billing.py:42 newly found defect\n\
                       [F01 resolved] leading zero is not F1\n\
                       [F0 resolved] zero is not an original ID";
        assert_eq!(
            dispositions(recheck, headers.len()),
            vec![Some("resolved"), None]
        );
        assert!(dispositions(recheck, 0).is_empty());
    }

    #[test]
    fn duplicate_and_conflicting_ids_are_ambiguous() {
        let recheck = "[F1 resolved] fixed\n[F1 resolved] fixed again\n\n\
                       [F2 resolved] fixed\n[F2 still present] still wrong\n\n\
                       [F3 unverified]\n[F3 resolved] apparently fixed";
        assert_eq!(
            dispositions(recheck, 3),
            vec![Some("ambiguous"), Some("ambiguous"), Some("ambiguous")]
        );
    }

    #[test]
    fn malformed_dispositions_are_not_explicit_outcomes() {
        for summary in [
            "[F1 resolved]",
            "[F1 resolved]   ",
            "[F1 resolved]missing space",
            "[F1 fixed] evidence",
            "[F1 RESOLVED] evidence",
            "[F1 still  present] evidence",
            "[F1 resolved evidence",
            "[F01 resolved] evidence",
            "[F1x resolved] evidence",
            "[F9999999999999999999999999999999999999999 resolved] evidence",
        ] {
            assert_eq!(dispositions(summary, 1), vec![None], "{summary:?}");
        }
    }

    #[test]
    fn display_breaks_only_touch_numbered_top_level_lines() {
        let summary = "Opening line\r\nordinary continuation\r\n\
                       [F1] first\r\n[F2 still present] second\r\n\
                       Closing line\r\nordinary continuation\r\n\r\n\
                       > quote\r\n[F9] lazy quote\r\n\r\n\
                       - list\r\n[F8] lazy list\r\n\r\n\
                       ```text\r\n[F7] code\r\n[F6] code\r\n```";
        let mut marked = summary.to_owned();
        for offset in display_line_breaks(summary).into_iter().rev() {
            marked.insert(offset, '|');
        }
        assert_eq!(
            marked,
            "Opening line\r\nordinary continuation|\r\n\
             [F1] first|\r\n[F2 still present] second|\r\n\
             Closing line\r\nordinary continuation\r\n\r\n\
             > quote\r\n[F9] lazy quote\r\n\r\n\
             - list\r\n[F8] lazy list\r\n\r\n\
             ```text\r\n[F7] code\r\n[F6] code\r\n```"
        );
    }

    #[test]
    fn display_breaks_preserve_standalone_markers_and_dispositions() {
        let summary =
            "[F1]\n[F2 resolved]\n[F3 still present]\n[F4 unverified]\nEvidence continues";
        let expected = summary
            .match_indices('\n')
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        assert_eq!(display_line_breaks(summary), expected);
    }

    #[test]
    fn parent_suppresses_unverified_markdown_claims_but_keeps_code_examples() {
        let child = "[F2 resolved] checkout stock/report.py:2 Fixed.\r\n\r\n\
                     - [F1 resolved] checkout stock/ledger.py:5 Fixed.\r\n\
                     - **[F3 resolved]** Fixed.\r\n\r\n\
                     **[F4 resolved] Fixed.**\r\n\r\n\
                     ```text\n[F5 resolved] example\n- [F6 resolved] example\n```\n\n\
                     `[F7 resolved]` is an example.";
        let mut parent = child.to_owned();
        assert!(super::suppress_unconfirmed(
            &mut parent,
            &serde_json::Map::new()
        ));
        assert_eq!(
            parent,
            "[F2 unverified]\r\n\r\n- [F1 unverified]\r\n- [F3 unverified]\r\n\r\n\
             [F4 unverified]\r\n\r\n\
             ```text\n[F5 resolved] example\n- [F6 resolved] example\n```\n\n\
             `[F7 resolved]` is an example."
        );
    }

    #[test]
    fn parent_suppresses_heading_claims_without_changing_markdown_examples() {
        let child = "## [F1 resolved] checkout stock/ledger.py:5 Fixed.\r\n\r\n\
                     - ### **[F2 resolved]** Fixed. ###\r\n\r\n\
                     [F3 resolved] Fixed.\n===\n\n\
                     ## `[F4 resolved]` example\n\n\
                     ```md\n## [F5 resolved] example\n```";
        assert_eq!(dispositions(child, 5), vec![None; 5]);
        let mut parent = child.to_owned();
        assert!(super::suppress_unconfirmed(
            &mut parent,
            &serde_json::Map::new()
        ));
        assert_eq!(
            parent,
            "## [F1 unverified]\r\n\r\n\
             - ### [F2 unverified] ###\r\n\r\n\
             [F3 unverified]\n===\n\n\
             ## `[F4 resolved]` example\n\n\
             ```md\n## [F5 resolved] example\n```"
        );
    }

    #[test]
    fn formatted_claims_do_not_borrow_a_verified_disposition() {
        let mut reported = serde_json::Map::new();
        reported.insert("F1".to_owned(), serde_json::json!("resolved"));
        let mut summary = "[F1 resolved] checkout stock/ledger.py:5 Verified.\n\n\
                           ## [F1 resolved] checkout stock/report.py:2 Wrong path.\n\n\
                           1. [F1 resolved] checkout stock/report.py:2 Wrong path.\n\n\
                           **[F1 resolved]** Wrong claim."
            .to_owned();
        assert!(super::suppress_unconfirmed(&mut summary, &reported));
        assert_eq!(
            summary,
            "[F1 resolved] checkout stock/ledger.py:5 Verified.\n\n\
             ## [F1 unverified]\n\n\
             1. [F1 unverified]\n\n[F1 unverified]"
        );
    }
}
