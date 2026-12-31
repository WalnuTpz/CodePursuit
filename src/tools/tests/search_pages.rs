use super::*;
use serde_json::{Value, json};
use std::fs;

const MATCH_LINE: &str = "// REFUND_RULE Δ🙂";
const OTHER_LINE: &str = "// ordinary ledger entry";

struct Roots {
    workspace: ManagedWorkspace,
    other_workspace: ManagedWorkspace,
    references: Vec<ReferenceDirectory>,
    _directory: tempfile::TempDir,
}

impl Roots {
    fn new(contents: &[u8]) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let paths: Vec<_> = [
            "workspace",
            "other-workspace",
            "reference",
            "other-reference",
        ]
        .into_iter()
        .map(|name| {
            let path = directory.path().join(name);
            fs::create_dir(&path).unwrap();
            fs::write(path.join("ledger.rs"), contents).unwrap();
            path
        })
        .collect();
        Self {
            workspace: ManagedWorkspace::open(&paths[0], WorkspaceId::new("primary").unwrap())
                .unwrap(),
            other_workspace: ManagedWorkspace::open(&paths[1], WorkspaceId::new("other").unwrap())
                .unwrap(),
            references: vec![
                ReferenceDirectory::open("library", &paths[2]).unwrap(),
                ReferenceDirectory::open("other", &paths[3]).unwrap(),
            ],
            _directory: directory,
        }
    }

    fn root(&self, operation: &str) -> &Path {
        if operation == WORKSPACE_SEARCH_OPERATION {
            self.workspace.root_path()
        } else {
            self.references[0].root_path()
        }
    }

    fn execute(&self, operation: &str, arguments: Value) -> (EffectOutcome, String) {
        execute(&self.workspace, &self.references, operation, arguments)
    }
}

fn execute(
    workspace: &ManagedWorkspace,
    references: &[ReferenceDirectory],
    operation: &str,
    arguments: Value,
) -> (EffectOutcome, String) {
    let intent = plan_with_references(
        workspace,
        references,
        "search-page",
        operation,
        &arguments.to_string(),
    )
    .unwrap();
    let result = BuiltinToolExecutor::new(workspace)
        .with_references(references)
        .execute_intent(&intent)
        .unwrap();
    (
        result.outcome(),
        result.result().content().as_str().to_owned(),
    )
}

fn arguments(operation: &str) -> Value {
    let mut arguments = json!({"path": "ledger.rs", "pattern": "REFUND_RULE"});
    if operation == REFERENCE_SEARCH_OPERATION {
        arguments["reference"] = json!("library");
    }
    arguments
}

fn dense_ledger(moved: bool) -> String {
    (1..=4096)
        .map(|line| {
            let matched = match line {
                2048 => !moved,
                2049 => moved,
                _ => line % 2 == 0,
            };
            format!("{}\n", if matched { MATCH_LINE } else { OTHER_LINE })
        })
        .collect()
}

fn dense_results(moved: bool, locations_only: bool) -> String {
    (1..=4096)
        .filter(|line| match *line {
            2048 => !moved,
            2049 => moved,
            _ => line % 2 == 0,
        })
        .map(|line| {
            if locations_only {
                format!("ledger.rs:{line}\n")
            } else {
                format!("ledger.rs:{line}:{MATCH_LINE}\n")
            }
        })
        .collect()
}

fn field<'a>(header: &'a str, name: &str) -> &'a str {
    header
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
        .unwrap_or_else(|| panic!("missing {name} in {header}"))
}

fn page<'a>(
    outcome: EffectOutcome,
    text: &'a str,
    expected: &str,
    offset: usize,
    scan_complete: bool,
) -> (&'a str, &'a str, Option<usize>) {
    assert_eq!(outcome, EffectOutcome::Applied, "{text}");
    assert!(text.len() <= MAX_TOOL_RESULT_BYTES);
    let (header, body) = text.split_once("\n\nresults:\n").unwrap();
    assert_eq!(field(header, "scan_complete"), scan_complete.to_string());
    assert_eq!(field(header, "byte_offset"), offset.to_string());
    assert_eq!(field(header, "returned_bytes"), body.len().to_string());
    assert_eq!(field(header, "size_bytes"), expected.len().to_string());
    assert_eq!(expected.get(offset..offset + body.len()), Some(body));
    let omitted = expected.len() - body.len();
    assert_eq!(field(header, "output_omitted_bytes"), omitted.to_string());
    assert_eq!(field(header, "output_truncated"), (omitted > 0).to_string());
    let end = offset + body.len();
    let eof = end == expected.len();
    assert_eq!(field(header, "eof"), eof.to_string());
    let next = header
        .lines()
        .find_map(|line| line.strip_prefix("next_byte: "));
    if eof {
        assert_eq!(next, None);
        (header, body, None)
    } else {
        assert!(!body.is_empty());
        assert_eq!(next.unwrap().parse::<usize>().unwrap(), end);
        (header, body, Some(end))
    }
}

fn assert_failure(outcome: EffectOutcome, text: &str, kind: &str) {
    assert_eq!(outcome, EffectOutcome::Failed, "{text}");
    let error: Value = serde_json::from_str(text).unwrap();
    assert_eq!(error["error"], kind, "{text}");
}

#[test]
fn search_pages_reassemble_dense_results() {
    for operation in [WORKSPACE_SEARCH_OPERATION, REFERENCE_SEARCH_OPERATION] {
        let ledger = dense_ledger(false);
        let expected = dense_results(false, false);
        assert!(expected.len() > 49152);
        let roots = Roots::new(ledger.as_bytes());

        let (outcome, summary) = roots.execute(operation, arguments(operation));
        assert_eq!(outcome, EffectOutcome::Applied, "{summary}");
        let (header, body) = summary.split_once("\n\nresults:\n").unwrap();
        assert_eq!(field(header, "scan_complete"), "true");
        assert_eq!(field(header, "output_truncated"), "true");
        assert!(!body.contains("ledger.rs:2048:"));

        let mut first_arguments = arguments(operation);
        first_arguments["byte_offset"] = json!(0);
        first_arguments["byte_count"] = json!(4);
        let (outcome, first) = roots.execute(operation, first_arguments);
        let (header, body, next) = page(outcome, &first, &expected, 0, true);
        assert_eq!(body, "ledg", "a page may split a result record");
        let version = field(header, "search_version").to_owned();
        assert!(!version.is_empty());
        let mut joined = body.to_owned();
        let mut offset = next.unwrap();
        while offset < expected.len() {
            let mut next_arguments = arguments(operation);
            next_arguments["byte_offset"] = json!(offset);
            next_arguments["search_version"] = json!(version);
            let (outcome, result) = roots.execute(operation, next_arguments);
            let (header, body, next) = page(outcome, &result, &expected, offset, true);
            assert_eq!(field(header, "search_version"), version);
            assert!(body.len() <= 49152);
            joined.push_str(body);
            match next {
                Some(next) => offset = next,
                None => break,
            }
        }
        assert_eq!(joined, expected);
        assert!(joined.contains(&format!("ledger.rs:2048:{MATCH_LINE}\n")));
        assert_eq!(joined.lines().count(), 2048);

        let mut default_arguments = arguments(operation);
        default_arguments["byte_offset"] = json!(0);
        let (outcome, default_page) = roots.execute(operation, default_arguments);
        let (header, body, _) = page(outcome, &default_page, &expected, 0, true);
        let mut end = 49152;
        while !expected.is_char_boundary(end) {
            end -= 1;
        }
        assert_eq!(body, &expected[..end]);
        assert_eq!(field(header, "search_version"), version);
    }
}

#[test]
fn search_pages_detect_moved_matches_and_changed_raw_lines() {
    for operation in [WORKSPACE_SEARCH_OPERATION, REFERENCE_SEARCH_OPERATION] {
        let roots = Roots::new(dense_ledger(false).as_bytes());
        let mut query = arguments(operation);
        query["locations_only"] = json!(true);
        query["byte_offset"] = json!(0);
        query["byte_count"] = json!(4);
        let (outcome, first) = roots.execute(operation, query.clone());
        assert_eq!(outcome, EffectOutcome::Applied, "{first}");
        let (header, body) = first.split_once("\n\nresults:\n").unwrap();
        assert_eq!(body, "ledg");
        let version = field(header, "search_version").to_owned();

        fs::write(roots.root(operation).join("ledger.rs"), dense_ledger(true)).unwrap();
        query["byte_offset"] = json!(4);
        query["search_version"] = json!(version);
        let (outcome, stale) = roots.execute(operation, query);
        assert_failure(outcome, &stale, "version_changed");

        let mut restart = arguments(operation);
        restart["locations_only"] = json!(true);
        restart["byte_offset"] = json!(0);
        let moved_locations = dense_results(true, true);
        let (outcome, moved) = roots.execute(operation, restart);
        let (_, body, next) = page(outcome, &moved, &moved_locations, 0, true);
        assert_eq!(next, None);
        assert!(body.contains("ledger.rs:2049\n"));
        assert!(!body.contains("ledger.rs:2048\n"));
        assert_eq!(body.lines().count(), 2048);

        fs::write(
            roots.root(operation).join("ledger.rs"),
            b"REFUND_RULE raw \xff\nREFUND_RULE again\n",
        )
        .unwrap();
        let mut query = arguments(operation);
        query["locations_only"] = json!(true);
        query["byte_offset"] = json!(0);
        query["byte_count"] = json!(4);
        let (outcome, first) = roots.execute(operation, query.clone());
        assert_eq!(outcome, EffectOutcome::Applied, "{first}");
        let (header, body) = first.split_once("\n\nresults:\n").unwrap();
        assert_eq!(body, "ledg");
        let version = field(header, "search_version").to_owned();
        fs::write(
            roots.root(operation).join("ledger.rs"),
            b"REFUND_RULE raw \xfe\nREFUND_RULE again\n",
        )
        .unwrap();
        query["byte_offset"] = json!(4);
        query["search_version"] = json!(version);
        let (outcome, stale) = roots.execute(operation, query);
        assert_failure(outcome, &stale, "version_changed");

        let mut restart = arguments(operation);
        restart["locations_only"] = json!(true);
        restart["byte_offset"] = json!(0);
        let expected = "ledger.rs:1\nledger.rs:2\n";
        let (outcome, current) = roots.execute(operation, restart);
        let (header, body, next) = page(outcome, &current, expected, 0, true);
        assert_eq!(body, expected);
        assert_eq!(next, None);
        assert_ne!(field(header, "search_version"), version);
    }
}

#[test]
fn search_pages_bind_root_and_query() {
    for operation in [WORKSPACE_SEARCH_OPERATION, REFERENCE_SEARCH_OPERATION] {
        let roots = Roots::new(b"REFUND_RULE hello\nother\nREFUND_RULE again\n");
        let mut original = arguments(operation);
        original["locations_only"] = json!(true);
        original["byte_offset"] = json!(0);
        original["byte_count"] = json!(4);
        let (outcome, first) = roots.execute(operation, original.clone());
        assert_eq!(outcome, EffectOutcome::Applied, "{first}");
        let (header, _) = first.split_once("\n\nresults:\n").unwrap();
        let version = field(header, "search_version").to_owned();
        original["byte_offset"] = json!(4);
        original["search_version"] = json!(version);

        let mut path = original.clone();
        path["path"] = json!(".");
        let mut pattern = original.clone();
        pattern["pattern"] = json!("REFUND_RULE|NEVER_MATCH");
        let mut include = original.clone();
        include["include"] = json!("*.rs");
        let mut locations = original.clone();
        locations["locations_only"] = json!(false);
        for query in [path, pattern, include, locations] {
            let (outcome, stale) = roots.execute(operation, query);
            assert_failure(outcome, &stale, "version_changed");
        }

        let (outcome, stale) = if operation == WORKSPACE_SEARCH_OPERATION {
            execute(
                &roots.other_workspace,
                &roots.references,
                operation,
                original,
            )
        } else {
            original["reference"] = json!("other");
            roots.execute(operation, original)
        };
        assert_failure(outcome, &stale, "version_changed");

        let cross_operation = if operation == WORKSPACE_SEARCH_OPERATION {
            REFERENCE_SEARCH_OPERATION
        } else {
            WORKSPACE_SEARCH_OPERATION
        };
        let mut cross = arguments(cross_operation);
        cross["locations_only"] = json!(true);
        cross["byte_offset"] = json!(4);
        cross["byte_count"] = json!(4);
        cross["search_version"] = json!(version);
        let (outcome, stale) = roots.execute(cross_operation, cross);
        assert_failure(outcome, &stale, "version_changed");
    }
}

#[test]
fn search_pages_distinguish_eof_from_incomplete_scan_and_respect_utf8() {
    for operation in [WORKSPACE_SEARCH_OPERATION, REFERENCE_SEARCH_OPERATION] {
        let mut contents = "REFUND_RULE €🙂\n".as_bytes().to_vec();
        contents.extend(std::iter::repeat_n(b'x', 65537));
        contents.push(b'\n');
        let roots = Roots::new(&contents);
        let expected = "ledger.rs:1:REFUND_RULE €🙂\n";
        let mut query = arguments(operation);
        query["pattern"] = json!("REFUND_RUL[eE]");
        query["byte_offset"] = json!(0);
        query["byte_count"] = json!(4);
        let (outcome, first) = roots.execute(operation, query.clone());
        let (header, _, _) = page(outcome, &first, expected, 0, false);
        assert_eq!(field(header, "overlong_lines_skipped"), "1");
        assert!(
            header
                .lines()
                .any(|line| line == "omitted_line: ledger.rs:2")
        );
        let version = field(header, "search_version").to_owned();

        let euro = expected.find('€').unwrap();
        query["byte_offset"] = json!(euro);
        query["search_version"] = json!(version);
        let (outcome, boundary) = roots.execute(operation, query.clone());
        let (_, body, next) = page(outcome, &boundary, expected, euro, false);
        assert_eq!(body, "€");
        assert_eq!(next, Some(euro + '€'.len_utf8()));

        query["byte_offset"] = json!(expected.len());
        let (outcome, eof) = roots.execute(operation, query.clone());
        let (header, body, next) = page(outcome, &eof, expected, expected.len(), false);
        assert!(body.is_empty());
        assert_eq!(next, None);
        assert_eq!(field(header, "overlong_lines_skipped"), "1");

        for (offset, kind) in [
            (euro + 1, "invalid_byte_offset"),
            (expected.len() + 1, "offset_out_of_bounds"),
        ] {
            query["byte_offset"] = json!(offset);
            let (outcome, failure) = roots.execute(operation, query.clone());
            assert_failure(outcome, &failure, kind);
        }

        contents.extend(std::iter::repeat_n(b'y', 65537));
        contents.push(b'\n');
        fs::write(roots.root(operation).join("ledger.rs"), contents).unwrap();
        query["byte_offset"] = json!(4);
        let (outcome, stale) = roots.execute(operation, query);
        assert_failure(outcome, &stale, "version_changed");

        let mut no_matches = arguments(operation);
        no_matches["pattern"] = json!("NEVER_MATC[hH]");
        no_matches["byte_offset"] = json!(0);
        let (outcome, empty) = roots.execute(operation, no_matches);
        let (header, body, next) = page(outcome, &empty, "", 0, false);
        assert!(body.is_empty());
        assert_eq!(next, None);
        assert_eq!(field(header, "overlong_lines_skipped"), "2");
    }
}

#[test]
fn search_page_arguments_follow_byte_window_contract() {
    let roots = Roots::new(b"");
    for operation in [WORKSPACE_SEARCH_OPERATION, REFERENCE_SEARCH_OPERATION] {
        for count in [4, 49152] {
            let mut query = arguments(operation);
            query["byte_offset"] = json!(0);
            query["byte_count"] = json!(count);
            plan_with_references(
                &roots.workspace,
                &roots.references,
                "search-args",
                operation,
                &query.to_string(),
            )
            .unwrap();
        }
        for (offset, count) in [
            (json!(1), None),
            (json!(-1), None),
            (json!(0), Some(3)),
            (json!(0), Some(49153)),
        ] {
            let mut query = arguments(operation);
            query["byte_offset"] = offset;
            if let Some(count) = count {
                query["byte_count"] = json!(count);
            }
            assert!(
                matches!(
                    plan_with_references(
                        &roots.workspace,
                        &roots.references,
                        "search-args",
                        operation,
                        &query.to_string()
                    ),
                    Err(BuiltinToolError::InvalidArguments(_))
                ),
                "{operation}: {query}"
            );
        }
    }
}

#[test]
fn search_pages_separate_regex_omissions_from_matches_and_bind_reference_reads() {
    let mut content = b"REFUND_RULE before\n".to_vec();
    content.extend(std::iter::repeat_n(b'x', 65536));
    content.extend_from_slice(b"REFUND_RULE tail\nREFUND_RULE after\n");
    let roots = Roots::new(&content);
    for operation in [WORKSPACE_SEARCH_OPERATION, REFERENCE_SEARCH_OPERATION] {
        let mut query = arguments(operation);
        query["pattern"] = json!("REFUND_RULE.*");
        query["byte_offset"] = json!(0);
        let (outcome, matches) = roots.execute(operation, query.clone());
        page(
            outcome,
            &matches,
            "ledger.rs:1:REFUND_RULE before\nledger.rs:3:REFUND_RULE after\n",
            0,
            false,
        );
        query["omissions_only"] = json!(true);
        let (outcome, omissions) = roots.execute(operation, query);
        page(outcome, &omissions, "ledger.rs:2\n", 0, false);
    }

    let (_, result) = roots.execute(
        REFERENCE_SEARCH_OPERATION,
        arguments(REFERENCE_SEARCH_OPERATION),
    );
    let hit: Value = serde_json::from_str(field(&result, "first_long_match")).unwrap();
    assert_eq!(hit["line"], 2);
    assert!(!hit["content_version"].is_null());
    let mut read = json!({"reference":"library","path":hit["path"],"byte_offset":hit["byte_offset"],
        "byte_count":256,"content_version":hit["content_version"]});
    let (outcome, context) = roots.execute(REFERENCE_READ_OPERATION, read.clone());
    assert_eq!(outcome, EffectOutcome::Applied, "{context}");
    assert!(context.contains("REFUND_RULE tail"));
    read["reference"] = json!("other");
    let (outcome, stale) = roots.execute(REFERENCE_READ_OPERATION, read);
    assert_failure(outcome, &stale, "version_changed");
}
