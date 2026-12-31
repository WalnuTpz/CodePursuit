use codepursuit::{
    BuiltinToolExecutor, BuiltinToolPlanner, WORKSPACE_READ_OPERATION, WORKSPACE_SEARCH_OPERATION,
};
use codepursuit_platform::ManagedWorkspace;
use codepursuit_protocol::{EffectOutcome, ModelAttemptId, ToolCallId, WorkspaceId};
use serde_json::{Value, json};
use std::fs;

fn run(
    workspace: &ManagedWorkspace,
    operation: &str,
    arguments: Value,
    expected: EffectOutcome,
) -> String {
    let intent = BuiltinToolPlanner::new(workspace)
        .plan_intent(
            &ModelAttemptId::new("attempt-f1").unwrap(),
            ToolCallId::new("call-f1").unwrap(),
            operation,
            &arguments.to_string(),
        )
        .unwrap();
    let result = BuiltinToolExecutor::new(workspace)
        .execute_intent(&intent)
        .unwrap();
    let text = result.result().content().as_str();
    assert_eq!(result.outcome(), expected, "{text}");
    text.to_owned()
}

fn search(workspace: &ManagedWorkspace, arguments: Value) -> String {
    run(
        workspace,
        WORKSPACE_SEARCH_OPERATION,
        arguments,
        EffectOutcome::Applied,
    )
}

const TARGET: &str = "REFUND-RULE-17";
const MARKER: &str = r#""rule":"REFUND-RULE-17","cents":19317"#;

fn rows() -> (tempfile::TempDir, ManagedWorkspace) {
    let root = tempfile::tempdir().unwrap();
    for index in 1..=20 {
        let rule = if index == 17 {
            MARKER
        } else {
            r#""rule":"other","cents":0"#
        };
        let mut text = format!(
            r#"{{"pad":"{}",{rule},"tail":""#,
            "x".repeat(32 * 1024 - 24)
        );
        text.push_str(&"y".repeat(66_000 - text.len() - 2));
        text.push_str("\"}");
        fs::write(root.path().join(format!("row-{index:02}.json")), text).unwrap();
    }
    let workspace =
        ManagedWorkspace::open(root.path(), WorkspaceId::new("workspace-f1").unwrap()).unwrap();
    (root, workspace)
}

#[test]
fn git_metadata_case_variants_cannot_consume_the_first_readable_hit() {
    let (root, workspace) = rows();
    let metadata = root.path().join(".GIT");
    fs::create_dir(&metadata).unwrap();
    fs::copy(root.path().join("row-17.json"), metadata.join("a")).unwrap();
    let result = search(
        &workspace,
        json!({"pattern":TARGET,"locations_only":true,"byte_offset":0}),
    );
    let (header, matches) = result.split_once("\n\nresults:\n").unwrap();
    assert_eq!(matches, "row-17.json:1\n");
    let hit: Value = serde_json::from_str(field(header, "first_long_match")).unwrap();
    assert_eq!(hit["path"], "row-17.json");
    assert!(hit["read_version"].is_string());
    let refused = run(
        &workspace,
        WORKSPACE_SEARCH_OPERATION,
        json!({"pattern":TARGET,"path":".GIT/a"}),
        EffectOutcome::Failed,
    );
    assert!(refused.contains("path_disallowed"), "{refused}");
}

#[test]
fn incomplete_utf8_at_a_real_line_end_is_a_visible_byte_match() {
    let root = tempfile::tempdir().unwrap();
    let workspace =
        ManagedWorkspace::open(root.path(), WorkspaceId::new("bytes").unwrap()).unwrap();
    let mut line = vec![b'x'; 66_000];
    line.push(0xe2);
    for ending in [b"".as_slice(), b"\n"] {
        fs::write(
            root.path().join("broken"),
            [line.as_slice(), ending].concat(),
        )
        .unwrap();
        let result = search(&workspace, json!({"pattern":r"(?-u:\xE2)","byte_offset":0}));
        let hit: Value = serde_json::from_str(field(&result, "first_long_match")).unwrap();
        assert_eq!(hit["match_byte"], 66_000);
        assert!(result.ends_with("x�\n"), "{result}");
    }
}

#[test]
fn literal_finds_the_only_matching_single_line_json_without_a_path() {
    let (_root, workspace) = rows();
    let result = search(&workspace, json!({"pattern":TARGET, "locations_only":true}));
    let (header, matches) = result.split_once("\n\nresults:\n").unwrap();
    assert_eq!(matches, "row-17.json:1\n", "{result}");
    assert!(header.contains("scan_complete: true\n"));
    assert!(!result.contains(MARKER));
}

#[test]
fn literal_spans_the_line_limit_and_later_blocks_without_crossing_lf_or_nul() {
    let root = tempfile::tempdir().unwrap();
    let workspace =
        ManagedWorkspace::open(root.path(), WorkspaceId::new("boundaries").unwrap()).unwrap();
    for start in [65536 - 3, 8192 * 13 - 3] {
        let mut bytes = "x".repeat(start);
        bytes.push_str(TARGET);
        bytes.push_str(TARGET);
        bytes.push_str("\nREFUND-RULE-\n17\n");
        bytes.push_str(&"x".repeat(start));
        bytes.push_str(TARGET);
        bytes.push_str("\0\n");
        bytes.push_str(TARGET);
        fs::write(root.path().join("bytes"), bytes).unwrap();
        let result = search(&workspace, json!({"pattern":TARGET, "locations_only":true}));
        assert!(result.ends_with("\n\nresults:\nbytes:1\n"), "{result}");
        let hit: Value = serde_json::from_str(field(&result, "first_long_match")).unwrap();
        assert_eq!(hit["match_byte"], start);
        assert!(result.contains("binary_files_detected: 1\n"));
    }
}

fn field<'a>(text: &'a str, name: &str) -> &'a str {
    text.lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
        .unwrap_or_else(|| panic!("missing {name} in {text}"))
}

#[test]
fn a_search_hit_opens_the_matching_bytes_and_rejects_a_changed_file() {
    let (root, workspace) = rows();
    let result = search(&workspace, json!({"pattern":TARGET}));
    assert!(result.contains(MARKER), "{result}");
    assert!(result.len() < 2048);
    let locations = search(
        &workspace,
        json!({"pattern":TARGET,"locations_only":true,"byte_offset":0}),
    );
    let hit: Value = serde_json::from_str(field(&locations, "first_long_match")).unwrap();
    assert_eq!(hit["path"], "row-17.json");
    assert_eq!(hit["line"], 1);
    let path = root.path().join(hit["path"].as_str().unwrap());
    let contents = fs::read_to_string(&path).unwrap();
    let start = contents.find(TARGET).unwrap();
    assert!(start < 32 * 1024 && start + TARGET.len() > 32 * 1024);
    assert_eq!(hit["match_byte"], start);
    let request = json!({"path":hit["path"], "byte_offset":hit["byte_offset"], "byte_count":512, "read_version":hit["read_version"]});
    let read = run(
        &workspace,
        WORKSPACE_READ_OPERATION,
        request.clone(),
        EffectOutcome::Applied,
    );
    assert!(read.contains(MARKER), "{read}");
    // The preview and location stay the same when the tail changes.
    fs::write(path, contents.replace("yyyyy", "zzzzz")).unwrap();
    let stale = run(
        &workspace,
        WORKSPACE_READ_OPERATION,
        request,
        EffectOutcome::Failed,
    );
    assert!(stale.contains("version_changed"), "{stale}");
    let stale = run(
        &workspace,
        WORKSPACE_SEARCH_OPERATION,
        json!({"pattern":TARGET,"locations_only":true,"byte_offset":4,"search_version":field(&locations,"search_version")}),
        EffectOutcome::Failed,
    );
    assert!(stale.contains("version_changed"), "{stale}");
}

#[test]
fn every_regex_omission_can_be_paged_and_unlisted_edits_expire_the_page() {
    let (root, workspace) = rows();
    let mut query = json!({"pattern":"REFUND-RULE-[0-9]+"});
    let summary = search(&workspace, query.clone());
    assert_eq!(field(&summary, "omitted_lines_unlisted"), "12");
    assert!(summary.contains("omissions_only=true"), "{summary}");
    query["omissions_only"] = json!(true);
    query["byte_offset"] = json!(0);
    query["byte_count"] = json!(59);
    let mut joined = String::new();
    loop {
        let page = search(&workspace, query.clone());
        let (header, body) = page.split_once("\n\nresults:\n").unwrap();
        assert_eq!(field(header, "scan_complete"), "false");
        assert_eq!(field(header, "overlong_lines_skipped"), "20");
        assert_eq!(field(header, "results_kind"), "omitted_lines");
        assert_eq!(field(header, "byte_offset"), joined.len().to_string());
        joined.push_str(body);
        if field(header, "eof") == "true" {
            break;
        }
        assert!(!body.is_empty());
        query["byte_offset"] = json!(field(header, "next_byte").parse::<usize>().unwrap());
        query["search_version"] = json!(field(header, "search_version"));
    }
    assert_eq!(
        joined,
        (1..=20)
            .map(|n| format!("row-{n:02}.json:1\n"))
            .collect::<String>()
    );
    let mut matches = query.clone();
    matches["omissions_only"] = json!(false);
    let stale = run(
        &workspace,
        WORKSPACE_SEARCH_OPERATION,
        matches,
        EffectOutcome::Failed,
    );
    assert!(stale.contains("version_changed"), "{stale}");
    let path = root.path().join("row-17.json");
    let content = fs::read_to_string(&path).unwrap();
    fs::write(path, content.replace(TARGET, "REFUND-RULE-42")).unwrap();
    let stale = run(
        &workspace,
        WORKSPACE_SEARCH_OPERATION,
        query,
        EffectOutcome::Failed,
    );
    assert!(stale.contains("version_changed"), "{stale}");
}

#[test]
fn escaped_literal_keeps_file_offsets_and_utf8_context_across_blocks() {
    let root = tempfile::tempdir().unwrap();
    let workspace =
        ManagedWorkspace::open(root.path(), WorkspaceId::new("utf8-file").unwrap()).unwrap();
    let mut text = String::from("普通行\r\n");
    text.push_str(&"x".repeat(8192 * 10 - text.len() - 132));
    text.push('🙂');
    text.push_str(&"y".repeat(127));
    let start = text.len();
    text.push_str("金额.元=19317");
    text.push_str(&"界".repeat(200));
    text.push_str("\n金额.元=20\n");
    fs::write(root.path().join("ledger"), &text).unwrap();
    let result = search(&workspace, json!({"pattern":r"金额\.元"}));
    let hit: Value = serde_json::from_str(field(&result, "first_long_match")).unwrap();
    assert_eq!(hit["line"], 2);
    assert_eq!(hit["match_byte"], start);
    let offset = hit["byte_offset"].as_u64().unwrap() as usize;
    assert!(text.is_char_boundary(offset));
    assert!(result.contains("金额.元=19317"));
    assert!(result.contains("ledger:3:金额.元=20"));
    assert!(!result.contains('�'));
}

#[test]
fn generated_and_ignored_copies_do_not_redirect_a_scoped_search() {
    let (root, workspace) = rows();
    let source = "row-17.json";
    let original = fs::read_to_string(root.path().join(source)).unwrap();
    for (dir, value) in [("generated", "99999"), ("ignored", "88888")] {
        fs::create_dir(root.path().join(dir)).unwrap();
        fs::write(
            root.path().join(dir).join(source),
            original.replace("19317", value),
        )
        .unwrap();
    }
    fs::write(root.path().join(".gitignore"), "ignored/\n").unwrap();
    let all = search(&workspace, json!({"pattern":TARGET,"locations_only":true}));
    assert_eq!(
        all.split_once("\n\nresults:\n").unwrap().1,
        "generated/row-17.json:1\nrow-17.json:1\n"
    );
    let copy: Value = serde_json::from_str(field(&all, "first_long_match")).unwrap();
    assert_eq!(copy["path"], "generated/row-17.json");
    let scoped = search(&workspace, json!({"pattern":TARGET,"path":source}));
    let actual: Value = serde_json::from_str(field(&scoped, "first_long_match")).unwrap();
    assert_eq!(actual["path"], source);
    assert_ne!(copy["read_version"], actual["read_version"]);
    assert!(scoped.contains(MARKER));
    let stale = run(
        &workspace,
        WORKSPACE_READ_OPERATION,
        json!({"path":source,"byte_offset":copy["byte_offset"],"byte_count":512,
               "read_version":copy["read_version"]}),
        EffectOutcome::Failed,
    );
    assert!(stale.contains("version_changed"), "{stale}");
}
