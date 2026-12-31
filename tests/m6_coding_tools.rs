#[path = "support/scripted_tools.rs"]
mod scripted_tools;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use codepursuit::{
    BUILTIN_TOOL_SCHEMA_VERSION, BuiltinToolError, BuiltinToolExecutor, BuiltinToolPlanner,
    GIT_DIFF_OPERATION, GIT_READ_FILE_OPERATION, GIT_STATUS_OPERATION, PROCESS_RUN_OPERATION,
    Product, ProductConfig, UNMANAGED_PROCESS_MUTATION_COVERAGE, VERIFICATION_RUN_OPERATION,
    WORKSPACE_DELETE_OPERATION, WORKSPACE_GLOB_OPERATION, WORKSPACE_LIST_OPERATION,
    WORKSPACE_MOVE_OPERATION, WORKSPACE_PATCH_OPERATION, WORKSPACE_READ_OPERATION,
    WORKSPACE_SEARCH_OPERATION, WORKSPACE_WRITE_OPERATION,
};
use codepursuit_core::{
    EffectExecutor, EffectRecovery, MANAGED_MUTATION_OPERATION_NAME_V1, MAX_MANAGED_BLOB_BYTES,
    ToolIntent, ToolPlanner, ToolPrincipalKind,
};
use codepursuit_platform::{
    ManagedWorkspace, ProcessCancellation, ProcessExecutionError, ProcessToolchains,
};
use codepursuit_protocol::{
    EffectOutcome, MAX_TOOL_RESULT_BYTES, ModelAttemptId, ToolCallId, ToolResultContent,
    ToolResultInjectionBoundary, ToolResultSensitivity, WorkspaceId,
};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-m6-tools-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn managed_workspace(root: &Path, label: &str) -> ManagedWorkspace {
    ManagedWorkspace::open(
        root,
        WorkspaceId::new(format!("workspace-{label}")).unwrap(),
    )
    .unwrap()
}

fn tool_call(label: &str) -> ToolCallId {
    ToolCallId::new(format!("call-{label}")).unwrap()
}

fn attempt(label: &str) -> ModelAttemptId {
    ModelAttemptId::new(format!("attempt-{label}")).unwrap()
}

fn read_version(text: &str) -> &str {
    text.lines()
        .find_map(|line| line.strip_prefix("read_version: "))
        .expect("workspace.read returns its observed file version")
}

fn assert_planner(_planner: &impl ToolPlanner) {}
fn assert_executor(_executor: &impl EffectExecutor) {}

fn workspace_list_page(
    workspace: &ManagedWorkspace,
    arguments: Value,
) -> (EffectOutcome, Value, usize) {
    let intent = BuiltinToolPlanner::new(workspace)
        .plan_intent(
            &attempt("list-page"),
            tool_call("list-page"),
            WORKSPACE_LIST_OPERATION,
            &arguments.to_string(),
        )
        .unwrap();
    let execution = BuiltinToolExecutor::new(workspace)
        .execute_intent(&intent)
        .unwrap();
    let ToolResultContent::Json(encoded) = execution.result().content() else {
        panic!("workspace.list returns JSON")
    };
    (
        execution.outcome(),
        serde_json::from_str(encoded).unwrap(),
        encoded.len(),
    )
}

#[test]
fn workspace_read_and_list_plan_then_execute_through_anchored_bounded_apis() {
    let directory = TestDirectory::new("workspace");
    fs::create_dir(directory.path().join("src")).unwrap();
    fs::write(
        directory.path().join("src/main.rs"),
        "use std::io;\nfn main() { println!(\"hello\"); }\n// end\n",
    )
    .unwrap();
    fs::write(
        directory.path().join("src/lib.rs"),
        "pub fn answer() -> u8 { 42 }\n",
    )
    .unwrap();
    let workspace = managed_workspace(directory.path(), "workspace");
    let planner = BuiltinToolPlanner::new(&workspace);
    let executor = BuiltinToolExecutor::new(&workspace);
    assert_planner(&planner);
    assert_executor(&executor);

    let read = planner
        .plan_intent(
            &attempt("read"),
            tool_call("read"),
            WORKSPACE_READ_OPERATION,
            r#"{ "path": "src/main.rs", "line_start": 2, "line_count": 1 }"#,
        )
        .unwrap();
    assert_eq!(read.principal().kind(), ToolPrincipalKind::Builtin);
    assert_eq!(
        read.resources(),
        ["workspace:workspace-workspace:src/main.rs:read"]
    );
    assert!(read.egress_destinations().is_empty());
    assert_eq!(read.effect().recovery(), &EffectRecovery::SafeRetry);
    assert_eq!(
        read.normalized_arguments(),
        r#"{"schema_version":1,"path":"src/main.rs","workspace_id":"workspace-workspace","line_start":2,"line_count":1}"#
    );
    let read = executor.execute_intent(&read).unwrap();
    assert_eq!(read.outcome(), EffectOutcome::Applied);
    assert_eq!(
        read.result().sensitivity(),
        ToolResultSensitivity::Workspace
    );
    assert_eq!(
        read.result().injection_boundary(),
        ToolResultInjectionBoundary::ToolOutput
    );
    let ToolResultContent::Text(text) = read.result().content() else {
        panic!("workspace.read returns bounded text")
    };
    assert!(text.contains("2: fn main()"));
    assert!(text.contains("next_line: 3"));
    assert!(!text.contains("use std::io"));

    let list = planner
        .plan_intent(
            &attempt("list"),
            tool_call("list"),
            WORKSPACE_LIST_OPERATION,
            r#"{"path":"src"}"#,
        )
        .unwrap();
    assert_eq!(list.resources(), ["workspace:workspace-workspace:src:list"]);
    assert_eq!(list.effect().recovery(), &EffectRecovery::SafeRetry);
    let list = executor.execute_intent(&list).unwrap();
    let ToolResultContent::Json(result) = list.result().content() else {
        panic!("workspace.list returns bounded JSON")
    };
    let result: Value = serde_json::from_str(result).unwrap();
    assert_eq!(result["schema_version"], BUILTIN_TOOL_SCHEMA_VERSION);
    assert_eq!(result["entries"][0]["name"], "lib.rs");
    assert_eq!(result["entries"][1]["name"], "main.rs");
    assert_eq!(result["truncated"], false);
}

#[test]
fn workspace_list_treats_dot_as_the_workspace_root() {
    let directory = TestDirectory::new("workspace-list-root");
    fs::write(directory.path().join("demo.txt"), "old\n").unwrap();
    let workspace = managed_workspace(directory.path(), "workspace-list-root");
    let planner = BuiltinToolPlanner::new(&workspace);

    let list = planner
        .plan_intent(
            &attempt("list-root"),
            tool_call("list-root"),
            WORKSPACE_LIST_OPERATION,
            r#"{"schema_version":1,"path":"."}"#,
        )
        .unwrap();

    assert_eq!(
        list.normalized_arguments(),
        r#"{"schema_version":1,"path":null,"workspace_id":"workspace-workspace-list-root"}"#
    );
    assert_eq!(
        list.resources(),
        ["workspace:workspace-workspace-list-root:.:list"]
    );

    let list = BuiltinToolExecutor::new(&workspace)
        .execute_intent(&list)
        .unwrap();
    let ToolResultContent::Json(result) = list.result().content() else {
        panic!("workspace.list returns bounded JSON")
    };
    let result: Value = serde_json::from_str(result).unwrap();
    assert_eq!(result["path"], Value::Null);
    assert_eq!(result["entries"][0]["name"], "demo.txt");
}

#[test]
fn workspace_list_returns_a_cursor_when_the_first_page_has_more_than_128_entries() {
    let directory = TestDirectory::new("workspace-list-cursor");
    for index in 0..129 {
        fs::write(directory.path().join(format!("{index:03}.txt")), "").unwrap();
    }
    let workspace = managed_workspace(directory.path(), "workspace-list-cursor");
    let intent = BuiltinToolPlanner::new(&workspace)
        .plan_intent(
            &attempt("list-cursor"),
            tool_call("list-cursor"),
            WORKSPACE_LIST_OPERATION,
            "{}",
        )
        .unwrap();
    let execution = BuiltinToolExecutor::new(&workspace)
        .execute_intent(&intent)
        .unwrap();
    assert_eq!(execution.outcome(), EffectOutcome::Applied);
    let ToolResultContent::Json(result) = execution.result().content() else {
        panic!("workspace.list returns bounded JSON")
    };
    let result: Value = serde_json::from_str(result).unwrap();
    let entries = result["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 128);
    assert_eq!(entries[0]["name"], "000.txt");
    assert_eq!(entries[127]["name"], "127.txt");
    assert_eq!(result["truncated"], true);
    assert!(
        result["next_cursor"]
            .as_str()
            .is_some_and(|cursor| !cursor.is_empty()),
        "a truncated listing must include a next_cursor"
    );
    let (outcome, next, bytes) = workspace_list_page(
        &workspace,
        json!({"cursor": result["next_cursor"].as_str().unwrap()}),
    );
    assert_eq!(outcome, EffectOutcome::Applied);
    assert!(bytes <= MAX_TOOL_RESULT_BYTES);
    assert_eq!(next["entries"].as_array().unwrap().len(), 1);
    assert_eq!(next["entries"][0]["name"], "128.txt");
    assert_eq!(next["truncated"], false);
    assert!(next.get("next_cursor").is_none());
}

#[test]
fn workspace_list_shrinks_a_page_when_escaped_names_exceed_the_result_budget() {
    let directory = TestDirectory::new("workspace-list-escaped");
    let names: Vec<_> = (0..43)
        .map(|index| format!("{index:03}{}", "\u{1}".repeat(252)))
        .collect();
    for name in &names {
        fs::write(directory.path().join(name), "").unwrap();
    }
    let workspace = managed_workspace(directory.path(), "workspace-list-escaped");
    let intent = BuiltinToolPlanner::new(&workspace)
        .plan_intent(
            &attempt("list-escaped"),
            tool_call("list-escaped"),
            WORKSPACE_LIST_OPERATION,
            "{}",
        )
        .unwrap();
    let execution = BuiltinToolExecutor::new(&workspace)
        .execute_intent(&intent)
        .expect("escaped filenames must produce a smaller page, not a tool failure");
    assert_eq!(execution.outcome(), EffectOutcome::Applied);
    let ToolResultContent::Json(encoded) = execution.result().content() else {
        panic!("workspace.list returns bounded JSON")
    };
    assert!(encoded.len() <= MAX_TOOL_RESULT_BYTES);
    let mut result: Value = serde_json::from_str(encoded).unwrap();
    let entries = result["entries"].as_array().unwrap();
    assert!(!entries.is_empty() && entries.len() < names.len());
    for (index, entry) in entries.iter().enumerate() {
        assert_eq!(entry["name"].as_str(), Some(names[index].as_str()));
    }
    assert_eq!(result["truncated"], true);
    assert!(
        result["next_cursor"]
            .as_str()
            .is_some_and(|cursor| !cursor.is_empty()),
        "a budget-limited page must include a next_cursor"
    );
    let mut seen: Vec<String> = entries
        .iter()
        .map(|entry| entry["name"].as_str().unwrap().to_owned())
        .collect();
    while result["truncated"] == true {
        let cursor = result["next_cursor"].as_str().unwrap();
        let (outcome, next, bytes) = workspace_list_page(&workspace, json!({"cursor": cursor}));
        assert_eq!(outcome, EffectOutcome::Applied);
        assert!(bytes <= MAX_TOOL_RESULT_BYTES);
        let entries = next["entries"].as_array().unwrap();
        assert!(!entries.is_empty());
        seen.extend(
            entries
                .iter()
                .map(|entry| entry["name"].as_str().unwrap().to_owned()),
        );
        assert!(seen.len() <= names.len(), "each page must advance");
        result = next;
    }
    assert!(result.get("next_cursor").is_none());
    assert_eq!(seen, names);
}

#[test]
fn workspace_list_rejects_invalid_cursors_and_preserves_default_argument_bytes() {
    let directory = TestDirectory::new("workspace-list-cursor-arguments");
    let workspace = managed_workspace(directory.path(), "workspace-list-cursor-arguments");
    let planner = BuiltinToolPlanner::new(&workspace);
    let plan = |arguments: &str| {
        planner.plan_intent(
            &attempt("list-cursor-arguments"),
            tool_call("list-cursor-arguments"),
            WORKSPACE_LIST_OPERATION,
            arguments,
        )
    };
    let omitted = plan("{}").unwrap();
    let explicit_null = plan(r#"{"path":null,"cursor":null}"#).unwrap();
    assert_eq!(
        omitted.normalized_arguments(),
        r#"{"schema_version":1,"path":null,"workspace_id":"workspace-workspace-list-cursor-arguments"}"#
    );
    assert_eq!(
        omitted.normalized_arguments(),
        explicit_null.normalized_arguments()
    );
    assert_eq!(omitted.resources(), explicit_null.resources());
    assert_eq!(omitted.effect().recovery(), &EffectRecovery::SafeRetry);

    let mut wrong_format = vec![0; 34];
    wrong_format[0] = 2;
    wrong_format[33] = b'a';
    let mut invalid_name = vec![0; 34];
    invalid_name[0] = 1;
    invalid_name[33] = 0xff;
    for cursor in [
        String::new(),
        "***".to_owned(),
        "AA".to_owned(),
        "a".repeat(8193),
        URL_SAFE_NO_PAD.encode(wrong_format),
        URL_SAFE_NO_PAD.encode(invalid_name),
    ] {
        assert!(matches!(
            plan(&json!({"cursor": cursor}).to_string()),
            Err(BuiltinToolError::InvalidArguments(_))
        ));
    }
}

#[test]
fn workspace_list_cursor_detects_directory_changes_and_keeps_path_errors() {
    for change in [
        "add", "remove", "rename", "replace", "missing", "file", "symlink",
    ] {
        let directory = TestDirectory::new(&format!("workspace-list-{change}"));
        let listed = directory.path().join("items");
        fs::create_dir(&listed).unwrap();
        for index in 0..129 {
            fs::write(listed.join(format!("{index:03}.txt")), "old").unwrap();
        }
        let workspace = managed_workspace(directory.path(), &format!("workspace-list-{change}"));
        let (outcome, first, _) = workspace_list_page(&workspace, json!({"path":"items"}));
        assert_eq!(outcome, EffectOutcome::Applied);
        let cursor = first["next_cursor"].as_str().unwrap();

        match change {
            "add" => fs::write(listed.join("new.txt"), "new").unwrap(),
            "remove" => fs::remove_file(listed.join("000.txt")).unwrap(),
            "rename" => fs::rename(listed.join("000.txt"), listed.join("new.txt")).unwrap(),
            "replace" => {
                fs::rename(&listed, directory.path().join("old-items")).unwrap();
                fs::create_dir(&listed).unwrap();
            }
            "missing" => fs::remove_dir_all(&listed).unwrap(),
            "file" => {
                fs::remove_dir_all(&listed).unwrap();
                fs::write(&listed, "not a directory").unwrap();
            }
            "symlink" => {
                fs::rename(&listed, directory.path().join("old-items")).unwrap();
                std::os::unix::fs::symlink("old-items", &listed).unwrap();
            }
            _ => unreachable!(),
        }
        let (outcome, result, _) =
            workspace_list_page(&workspace, json!({"path":"items", "cursor":cursor}));
        assert_eq!(outcome, EffectOutcome::Failed, "{change}");
        assert_eq!(
            result["error"],
            if change == "symlink" {
                "path_disallowed"
            } else {
                "version_changed"
            },
            "{change}"
        );
    }
}

#[test]
fn workspace_list_cursor_survives_a_child_file_content_change() {
    let directory = TestDirectory::new("workspace-list-file-content");
    for index in 0..129 {
        fs::write(directory.path().join(format!("{index:03}.txt")), "old").unwrap();
    }
    let workspace = managed_workspace(directory.path(), "workspace-list-file-content");
    let (_, first, _) = workspace_list_page(&workspace, json!({}));
    let cursor = first["next_cursor"].as_str().unwrap();
    fs::write(directory.path().join("000.txt"), "new content").unwrap();
    let (outcome, next, _) = workspace_list_page(&workspace, json!({"cursor":cursor}));
    assert_eq!(outcome, EffectOutcome::Applied);
    assert_eq!(next["entries"][0]["name"], "128.txt");
    assert_eq!(next["truncated"], false);
}

#[test]
fn workspace_tool_paths_treat_dot_as_the_workspace_root() {
    let directory = TestDirectory::new("workspace-tool-root-paths");
    let workspace = managed_workspace(directory.path(), "workspace-tool-root-paths");
    let planner = BuiltinToolPlanner::new(&workspace);

    let glob = planner
        .plan_intent(
            &attempt("glob-root"),
            tool_call("glob-root"),
            WORKSPACE_GLOB_OPERATION,
            r#"{"schema_version":1,"pattern":"*.rs","path":"."}"#,
        )
        .unwrap();
    assert_eq!(
        glob.normalized_arguments(),
        r#"{"schema_version":1,"pattern":"*.rs","path":null,"workspace_id":"workspace-workspace-tool-root-paths"}"#
    );

    let search = planner
        .plan_intent(
            &attempt("search-root"),
            tool_call("search-root"),
            WORKSPACE_SEARCH_OPERATION,
            r#"{"schema_version":1,"pattern":"needle","path":"."}"#,
        )
        .unwrap();
    assert_eq!(
        search.normalized_arguments(),
        r#"{"schema_version":1,"pattern":"needle","path":null,"include":null,"workspace_id":"workspace-workspace-tool-root-paths"}"#
    );

    let diff = planner
        .plan_intent(
            &attempt("diff-root"),
            tool_call("diff-root"),
            GIT_DIFF_OPERATION,
            r#"{"schema_version":1,"staged":false,"path":"."}"#,
        )
        .unwrap();
    assert_eq!(
        diff.normalized_arguments(),
        r#"{"schema_version":1,"staged":false,"path":null,"workspace_id":"workspace-workspace-tool-root-paths"}"#
    );

    for operation in [PROCESS_RUN_OPERATION, VERIFICATION_RUN_OPERATION] {
        let intent = planner
            .plan_intent(
                &attempt(operation),
                tool_call(operation),
                operation,
                r#"{"schema_version":1,"argv":["/bin/true"],"cwd":".","timeout_ms":1000}"#,
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(intent.normalized_arguments()).unwrap()["cwd"],
            Value::Null
        );
    }
}

#[test]
fn git_diff_baseline_is_canonical_and_rejects_staged_or_empty_targets() {
    let directory = TestDirectory::new("git-diff-baseline-planning");
    let workspace = managed_workspace(directory.path(), "git-diff-baseline-planning");
    let planner = BuiltinToolPlanner::new(&workspace);

    let baseline = planner
        .plan_intent(
            &attempt("diff-baseline"),
            tool_call("diff-baseline"),
            GIT_DIFF_OPERATION,
            r#"{"schema_version":1,"staged":false,"path":"src/lib.rs","base":"HEAD~1"}"#,
        )
        .unwrap();
    assert_eq!(
        baseline.normalized_arguments(),
        r#"{"schema_version":1,"staged":false,"path":"src/lib.rs","base":"HEAD~1","workspace_id":"workspace-git-diff-baseline-planning"}"#
    );
    assert_eq!(
        baseline.resources(),
        [
            "git:workspace-git-diff-baseline-planning:.:diff:baseline",
            "workspace:workspace-git-diff-baseline-planning:src/lib.rs:read"
        ]
    );

    let omitted = planner
        .plan_intent(
            &attempt("diff-default-comparison"),
            tool_call("diff-default-comparison"),
            GIT_DIFF_OPERATION,
            r#"{"staged":false,"base":"HEAD","head":null,"merge_base":false}"#,
        )
        .unwrap();
    assert_eq!(
        omitted.normalized_arguments(),
        r#"{"schema_version":1,"staged":false,"path":null,"base":"HEAD","workspace_id":"workspace-git-diff-baseline-planning"}"#
    );
    for (merge_base, kind) in [(false, "commits"), (true, "merge_base")] {
        let intent = planner
            .plan_intent(
                &attempt("diff-commits"),
                tool_call("diff-commits"),
                GIT_DIFF_OPERATION,
                &json!({"staged":false,"base":"main","head":"feature","merge_base":merge_base})
                    .to_string(),
            )
            .unwrap();
        assert_eq!(
            intent.resources(),
            [
                format!("git:workspace-git-diff-baseline-planning:.:diff:{kind}"),
                "workspace:workspace-git-diff-baseline-planning:.:read".to_owned(),
            ]
        );
        assert!(intent.egress_destinations().is_empty());
        assert_eq!(intent.effect().recovery(), &EffectRecovery::SafeRetry);
    }

    for arguments in [
        r#"{"schema_version":1,"staged":true,"path":null,"base":"HEAD"}"#,
        r#"{"schema_version":1,"staged":false,"path":null,"base":""}"#,
        r#"{"schema_version":1,"staged":false,"path":null,"base":"HEAD\u0000bad"}"#,
        r#"{"staged":false,"head":"HEAD"}"#,
        r#"{"staged":false,"empty_tree":true}"#,
        r#"{"staged":true,"head":"HEAD","empty_tree":true}"#,
        r#"{"staged":false,"base":"main","head":"HEAD","empty_tree":true}"#,
        r#"{"staged":false,"head":"HEAD","empty_tree":true,"merge_base":true}"#,
        r#"{"staged":true,"base":"main","head":"HEAD"}"#,
        r#"{"staged":false,"base":"main","head":""}"#,
        r#"{"staged":false,"base":"main","head":"HEAD\u0000bad"}"#,
        r#"{"staged":false,"merge_base":true}"#,
        r#"{"staged":false,"base":"main","merge_base":true}"#,
        r#"{"staged":false,"head":"HEAD","merge_base":true}"#,
        r#"{"staged":false,"base":"main","head":"HEAD","merge_base":null}"#,
        r#"{"staged":false,"base":"main","head":"HEAD","merge_base":"true"}"#,
    ] {
        assert!(
            matches!(
                planner.plan_intent(
                    &attempt("diff-baseline-invalid"),
                    tool_call("diff-baseline-invalid"),
                    GIT_DIFF_OPERATION,
                    arguments,
                ),
                Err(BuiltinToolError::InvalidArguments(_))
            ),
            "invalid baseline arguments must be rejected: {arguments}"
        );
    }
}

#[test]
fn git_diff_pages_reach_the_middle_of_a_long_deleted_line() {
    let directory = TestDirectory::new("git-diff-long-deleted-line");
    let marker = "middle_marker_9c71";
    let deleted = format!("{}{marker}{}\n", "a".repeat(70_000), "b".repeat(70_000));
    fs::write(directory.path().join("long.txt"), deleted).unwrap();
    for args in [vec!["init", "-q"], vec!["add", "--", "long.txt"]] {
        assert!(
            Command::new("/usr/bin/git")
                .args(["-c", "core.autocrlf=false"])
                .args(args)
                .current_dir(directory.path())
                .status()
                .unwrap()
                .success()
        );
    }
    fs::write(directory.path().join("long.txt"), "replacement\n").unwrap();

    let workspace = managed_workspace(directory.path(), "git-diff-long-deleted-line");
    let planner = BuiltinToolPlanner::new(&workspace);
    let executor = BuiltinToolExecutor::new(&workspace);
    let mut offset = 0_u64;
    let mut version: Option<String> = None;
    let mut found_marker = false;
    for page_index in 0..8 {
        let mut arguments = json!({"staged": false, "path": "long.txt"});
        if let Some(version) = &version {
            arguments["byte_offset"] = json!(offset);
            arguments["diff_version"] = json!(version);
        }
        let intent = planner
            .plan_intent(
                &attempt("git-diff-page"),
                tool_call("git-diff-page"),
                GIT_DIFF_OPERATION,
                &arguments.to_string(),
            )
            .unwrap();
        assert_eq!(intent.effect().recovery(), &EffectRecovery::SafeRetry);
        let execution = match executor.execute_intent(&intent) {
            Ok(execution) => execution,
            Err(BuiltinToolError::Process(ProcessExecutionError::StrongSandboxUnavailable))
                if std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() =>
            {
                eprintln!("SKIP: outer host does not permit Strong Git inspection enforcement");
                return;
            }
            Err(error) => panic!("git.diff failed unexpectedly: {error}"),
        };
        assert_eq!(execution.outcome(), EffectOutcome::Applied);
        let ToolResultContent::Text(text) = execution.result().content() else {
            panic!("git.diff returns bounded text")
        };
        assert!(text.len() <= MAX_TOOL_RESULT_BYTES);
        let (header, streams) = text.split_once("\n\nstdout:\n").unwrap();
        let (stdout, _) = streams.rsplit_once("\n\nstderr:\n").unwrap();
        let observed_version = header
            .lines()
            .find_map(|line| line.strip_prefix("diff_version: "))
            .expect("git.diff must return a version for the complete diff");
        let digest = observed_version
            .strip_prefix("sha256:")
            .expect("diff version must identify SHA-256");
        assert_eq!(digest.len(), 64);
        assert!(
            digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        if let Some(version) = &version {
            assert_eq!(observed_version, version.as_str());
        } else {
            version = Some(observed_version.to_owned());
            assert!(stdout.starts_with("diff --git a/long.txt b/long.txt\n"));
            assert!(
                !stdout.contains(marker),
                "the marker must be beyond the first page"
            );
        }
        if stdout.contains(marker) {
            assert!(page_index > 0);
            found_marker = true;
            break;
        }
        let next: u64 = header
            .lines()
            .find_map(|line| line.strip_prefix("next_byte: "))
            .expect("an incomplete diff page must provide its next offset")
            .parse()
            .unwrap();
        assert_eq!(next, offset + stdout.len() as u64);
        assert!(next > offset);
        offset = next;
    }
    assert!(found_marker, "paging must expose the deleted line's middle");
}

fn git_diff_git(root: &Path, arguments: &[&str]) -> Vec<u8> {
    let output = Command::new("/usr/bin/git")
        .args(["-c", "core.autocrlf=false"])
        .args(arguments)
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", root)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git_diff_fixture(label: &str, original: &[u8], replacement: &[u8]) -> TestDirectory {
    let directory = TestDirectory::new(label);
    git_diff_git(directory.path(), &["init", "-q"]);
    git_diff_git(directory.path(), &["config", "core.autocrlf", "false"]);
    fs::write(directory.path().join("long.txt"), original).unwrap();
    git_diff_git(directory.path(), &["add", "--", "long.txt"]);
    fs::write(directory.path().join("long.txt"), replacement).unwrap();
    directory
}

fn git_diff_direct(root: &Path) -> Vec<u8> {
    git_diff_git(
        root,
        &[
            "--no-pager",
            "--no-optional-locks",
            "--literal-pathspecs",
            "-c",
            "core.fsmonitor=false",
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--",
            "long.txt",
        ],
    )
}

fn git_diff_execute(
    workspace: &ManagedWorkspace,
    arguments: Value,
) -> Option<(EffectOutcome, String)> {
    let intent = BuiltinToolPlanner::new(workspace)
        .plan_intent(
            &attempt("git-diff-contract"),
            tool_call("git-diff-contract"),
            GIT_DIFF_OPERATION,
            &arguments.to_string(),
        )
        .unwrap();
    let execution = match BuiltinToolExecutor::new(workspace).execute_intent(&intent) {
        Ok(execution) => execution,
        Err(BuiltinToolError::Process(ProcessExecutionError::StrongSandboxUnavailable))
            if std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() =>
        {
            eprintln!("SKIP: outer host does not permit Strong Git inspection enforcement");
            return None;
        }
        Err(error) => panic!("git.diff failed unexpectedly: {error}"),
    };
    Some((
        execution.outcome(),
        execution.result().content().as_str().to_owned(),
    ))
}

fn git_diff_streams(text: &str) -> (&str, &str) {
    let (header, streams) = text.split_once("\n\nstdout:\n").unwrap();
    let (stdout, _) = streams.rsplit_once("\n\nstderr:\n").unwrap();
    (header, stdout)
}

fn git_diff_field<'a>(header: &'a str, name: &str) -> &'a str {
    header
        .lines()
        .find_map(|line| {
            line.strip_prefix(name)
                .and_then(|value| value.strip_prefix(": "))
        })
        .unwrap_or_else(|| panic!("missing {name}: {header}"))
}

fn git_diff_json_string(header: &str, name: &str) -> String {
    serde_json::from_str(git_diff_field(header, name))
        .unwrap_or_else(|error| panic!("invalid JSON string for {name}: {error}"))
}

fn git_diff_oid(root: &Path, arguments: &[&str]) -> String {
    String::from_utf8(git_diff_git(root, arguments))
        .unwrap()
        .trim()
        .to_owned()
}

fn git_diff_commit_tree(root: &Path, tree: &str, parents: &[&str], message: &str) -> String {
    let mut arguments = vec![
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.test",
        "commit-tree",
        tree,
    ];
    for parent in parents {
        arguments.extend(["-p", parent]);
    }
    arguments.extend(["-m", message]);
    git_diff_oid(root, &arguments)
}

fn git_diff_snapshot_turn(
    product: &mut Product,
    provider: &mut scripted_tools::ScriptedProvider,
    arguments: Value,
) -> (EffectOutcome, String, String, String) {
    provider.calls.push_back((GIT_DIFF_OPERATION, arguments));
    let (_, diagnostics) = scripted_tools::run(product.parts_mut().0, provider);
    let (outcome, text) = scripted_tools::outcome_texts(provider)
        .last()
        .cloned()
        .unwrap_or_else(|| panic!("missing git.diff outcome: {diagnostics}"));
    let turn = product.parts_mut().0.projection().current_turn().unwrap();
    let attempt = turn
        .attempts()
        .iter()
        .find(|attempt| !attempt.tool_calls().is_empty())
        .expect("the turn dispatched its git.diff call");
    let intent = attempt.tool_calls()[0]
        .intent()
        .expect("the git.diff intent was recorded");
    (
        outcome,
        text,
        attempt.id().as_str().to_owned(),
        intent.effect().effect_id().as_str().to_owned(),
    )
}

#[test]
fn git_diff_captured_snapshot_survives_source_changes_and_is_bound_to_query() {
    let directory = TestDirectory::new("git-diff-captured-snapshot");
    let primary = directory.path().join("primary");
    let linked = directory.path().join("linked");
    fs::create_dir(&primary).unwrap();
    git_diff_git(&primary, &["init", "-q"]);
    git_diff_git(&primary, &["config", "gc.auto", "0"]);
    fs::write(primary.join(".gitattributes"), "*.txt diff\n").unwrap();
    let old_body = format!("{}OLD_MARKER{}\n", "a".repeat(320_000), "b".repeat(320_000));
    fs::write(primary.join("long.txt"), &old_body).unwrap();
    fs::write(primary.join("other.txt"), "other base\n").unwrap();
    git_diff_git(&primary, &["add", "--", "."]);
    let old_tree = git_diff_oid(&primary, &["write-tree"]);
    let base = git_diff_commit_tree(&primary, &old_tree, &[], "base");
    fs::write(primary.join("long.txt"), "new text\n").unwrap();
    fs::write(primary.join("other.txt"), "other head\n").unwrap();
    git_diff_git(&primary, &["add", "--", "."]);
    let new_tree = git_diff_oid(&primary, &["write-tree"]);
    let head = git_diff_commit_tree(&primary, &new_tree, &[&base], "head");
    git_diff_git(&primary, &["update-ref", "HEAD", &head]);
    git_diff_git(
        &primary,
        &["clone", "-q", "--no-local", ".", linked.to_str().unwrap()],
    );
    let blob = git_diff_oid(&primary, &["rev-parse", &format!("{base}:long.txt")]);
    let attr_source = format!("--attr-source={head}");
    let direct = git_diff_git(
        &primary,
        &[
            "--no-pager",
            "--no-optional-locks",
            "--literal-pathspecs",
            "-c",
            "core.fsmonitor=false",
            "--no-replace-objects",
            &attr_source,
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=dirty",
            "--submodule=short",
            &base,
            &head,
            "--",
            "long.txt",
        ],
    );
    let expected = String::from_utf8(direct).unwrap();
    assert!(expected.len() > 512 * 1024);
    let offset = expected.find("OLD_MARKER").unwrap();
    assert!(offset > 256 * 1024);

    let workspace =
        ManagedWorkspace::open(&primary, WorkspaceId::new("diff-snapshot-primary").unwrap())
            .unwrap();
    let Some((outcome, _)) = git_diff_execute(&workspace, json!({"staged":false})) else {
        return;
    };
    assert_eq!(outcome, EffectOutcome::Applied);
    drop(workspace);

    // Keep the full 640 KiB paging history; this fixed Provider does not implement compaction.
    let config = json!({
        "schema_version":2,
        "database_path":directory.path().join("session.db"),
        "workspace_root":&primary,
        "workspace_id":"diff-snapshot-primary",
        "linked_workspace":{"workspace_id":"diff-snapshot-linked","root":&linked},
        "session_id":"diff-snapshot-session",
        "provider":{
            "kind":"custom","api_surface":"chat_completions",
            "origin":"http://127.0.0.1:1","base_path":"/v1",
            "destination_fingerprint":"diff-snapshot-fixture","account_profile":null,
            "api_revision":"fixture","model":"scripted-no-network",
            "model_limits":{"scripted-no-network":{
                "context_tokens":500_000,"input_tokens":480_000,"output_tokens":20_000
            }},
            "transport_options_fingerprint":"diff-snapshot-fixture"
        },
        "builtin_policy":"read_only","approval_policy":"auto",
        "instruction_policy":"disabled","egress":{"expires_at_unix_ms":u64::MAX}
    })
    .to_string();
    let open = || {
        Product::open_or_create(
            ProductConfig::from_json(&config).unwrap(),
            ProcessCancellation::default(),
            |_| {},
        )
        .unwrap()
    };
    let mut product = open();
    let mut provider = scripted_tools::ScriptedProvider::default();
    let capture = json!({
        "staged":false,"base":base,"head":head,"path":"long.txt",
        "snapshot":"capture","byte_count":256
    });
    let (outcome, first, source_attempt, source_effect) =
        git_diff_snapshot_turn(&mut product, &mut provider, capture.clone());
    assert_eq!(outcome, EffectOutcome::Applied, "{first}");
    let (header, body) = git_diff_streams(&first);
    assert_eq!(body, &expected[..body.len()]);
    assert_eq!(git_diff_field(header, "snapshot_available"), "true");
    assert_eq!(git_diff_field(header, "output_source"), "current");
    assert_eq!(
        git_diff_json_string(header, "source_attempt_id"),
        source_attempt
    );
    assert_eq!(
        git_diff_json_string(header, "source_effect_id"),
        source_effect
    );
    let version = git_diff_field(header, "diff_version").to_owned();
    let snapshot_id = git_diff_field(header, "snapshot_id").to_owned();
    assert!(snapshot_id.starts_with("sha256:"), "{snapshot_id}");
    assert_eq!(snapshot_id.len(), "sha256:".len() + 64);
    let read = json!({
        "staged":false,"base":base,"head":head,"path":"long.txt",
        "snapshot":"read","snapshot_id":snapshot_id,"diff_version":version,
        "byte_offset":offset,"byte_count":256
    });
    // A full-length annotated tag object is not itself the resolved commit.
    let tag_file = directory.path().join("annotated-tag");
    fs::write(
        &tag_file,
        format!(
            "object {head}\ntype commit\ntag snapshot-fixture\ntagger Fixture <fixture@example.invalid> 1700000000 +0000\n\nfixture tag\n"
        ),
    )
    .unwrap();
    let tag = git_diff_oid(
        &primary,
        &["hash-object", "-t", "tag", "-w", tag_file.to_str().unwrap()],
    );
    assert_ne!(tag, head);
    assert_eq!(
        git_diff_oid(&primary, &["rev-parse", &format!("{tag}^{{commit}}")]),
        head
    );
    for field in ["base", "head"] {
        let mut tagged = capture.clone();
        tagged[field] = json!(tag);
        let (outcome, failure, _, _) = git_diff_snapshot_turn(&mut product, &mut provider, tagged);
        assert_eq!(outcome, EffectOutcome::Failed, "{failure}");
        assert_eq!(
            serde_json::from_str::<Value>(&failure).unwrap()["error"],
            "snapshot_requires_full_commit"
        );
    }
    // A complete saved read must not depend on even the repository metadata.
    // The ordinary query below still observes the live Git repository.
    let git_directory = primary.join(".git");
    let absent_git = directory.path().join("temporarily-absent-git");
    fs::rename(&git_directory, &absent_git).unwrap();
    let mut assembled = body.to_owned();
    let mut page_count = 0;
    while assembled.len() < expected.len() {
        let start = assembled.len();
        let mut arguments = read.clone();
        arguments["byte_offset"] = json!(start);
        arguments["byte_count"] = json!(49_152);
        let (outcome, page, _, _) = git_diff_snapshot_turn(&mut product, &mut provider, arguments);
        assert_eq!(outcome, EffectOutcome::Applied, "{page}");
        let (header, body) = git_diff_streams(&page);
        assert_eq!(git_diff_field(header, "output_source"), "captured");
        assert_eq!(git_diff_field(header, "snapshot_id"), snapshot_id);
        assert_eq!(git_diff_field(header, "diff_version"), version);
        assert_eq!(
            git_diff_json_string(header, "source_attempt_id"),
            source_attempt
        );
        assert_eq!(
            git_diff_json_string(header, "source_effect_id"),
            source_effect
        );
        assert_eq!(git_diff_field(header, "byte_offset"), start.to_string());
        assert_eq!(
            git_diff_field(header, "returned_bytes"),
            body.len().to_string()
        );
        assert!(!body.is_empty(), "a non-EOF page must advance");
        assembled.push_str(body);
        page_count += 1;
        if header.lines().any(|line| line == "eof: true") {
            assert_eq!(assembled.len(), expected.len());
            break;
        }
        assert_eq!(
            git_diff_field(header, "next_byte"),
            assembled.len().to_string()
        );
        assert!(page_count < 32, "snapshot paging did not finish");
    }
    assert!(page_count > 10);
    assert_eq!(assembled.as_bytes(), expected.as_bytes());
    fs::rename(absent_git, git_directory).unwrap();
    let assert_saved_page = |outcome: EffectOutcome, text: &str, attempt: &str, effect: &str| {
        assert_eq!(outcome, EffectOutcome::Applied, "{text}");
        let (header, body) = git_diff_streams(text);
        assert_eq!(git_diff_field(header, "output_source"), "captured");
        assert_eq!(git_diff_json_string(header, "source_attempt_id"), attempt);
        assert_eq!(git_diff_json_string(header, "source_effect_id"), effect);
        assert_eq!(git_diff_field(header, "diff_version"), version);
        assert_eq!(git_diff_field(header, "snapshot_id"), snapshot_id);
        assert_eq!(git_diff_field(header, "byte_offset"), offset.to_string());
        assert_eq!(body, &expected[offset..offset + body.len()]);
        assert!(body.starts_with("OLD_MARKER"));
    };
    let (outcome, page, read_attempt, read_effect) =
        git_diff_snapshot_turn(&mut product, &mut provider, read.clone());
    assert_ne!(read_attempt, source_attempt);
    assert_ne!(read_effect, source_effect);
    assert_saved_page(outcome, &page, &source_attempt, &source_effect);

    let mut current = read.clone();
    current.as_object_mut().unwrap().remove("snapshot");
    current.as_object_mut().unwrap().remove("snapshot_id");
    fs::write(primary.join(".git/info/attributes"), "*.txt -diff\n").unwrap();
    let (outcome, changed, _, _) =
        git_diff_snapshot_turn(&mut product, &mut provider, current.clone());
    assert_eq!(outcome, EffectOutcome::Failed, "{changed}");
    assert_eq!(
        serde_json::from_str::<Value>(&changed).unwrap()["error"],
        "version_changed"
    );
    let (outcome, page, _, _) = git_diff_snapshot_turn(&mut product, &mut provider, read.clone());
    assert_saved_page(outcome, &page, &source_attempt, &source_effect);

    fs::remove_file(primary.join(".git/info/attributes")).unwrap();
    git_diff_git(&primary, &["config", "diff.noprefix", "true"]);
    let (outcome, changed, _, _) =
        git_diff_snapshot_turn(&mut product, &mut provider, current.clone());
    assert_eq!(outcome, EffectOutcome::Failed, "{changed}");
    assert_eq!(
        serde_json::from_str::<Value>(&changed).unwrap()["error"],
        "version_changed"
    );
    let (outcome, page, _, _) = git_diff_snapshot_turn(&mut product, &mut provider, read.clone());
    assert_saved_page(outcome, &page, &source_attempt, &source_effect);
    git_diff_git(&primary, &["config", "--unset", "diff.noprefix"]);

    let object = primary
        .join(".git/objects")
        .join(&blob[..2])
        .join(&blob[2..]);
    let saved_object = directory.path().join("missing-blob");
    fs::rename(&object, &saved_object).unwrap();
    let (outcome, page, _, _) = git_diff_snapshot_turn(&mut product, &mut provider, read.clone());
    assert_saved_page(outcome, &page, &source_attempt, &source_effect);
    let (outcome, missing, _, _) =
        git_diff_snapshot_turn(&mut product, &mut provider, current.clone());
    assert_eq!(outcome, EffectOutcome::Failed, "{missing}");
    assert!(missing.contains("exit_code: Some(128)"), "{missing}");
    assert!(missing.contains("unable to read"), "{missing}");
    let (outcome, failed_capture, _, _) =
        git_diff_snapshot_turn(&mut product, &mut provider, capture.clone());
    assert_eq!(outcome, EffectOutcome::Failed, "{failed_capture}");
    assert!(
        failed_capture.contains("exit_code: Some(128)"),
        "{failed_capture}"
    );
    assert!(
        failed_capture.contains("unable to read"),
        "{failed_capture}"
    );
    let (outcome, page, _, _) = git_diff_snapshot_turn(&mut product, &mut provider, read.clone());
    assert_saved_page(outcome, &page, &source_attempt, &source_effect);
    fs::rename(saved_object, object).unwrap();

    for mismatched in [
        json!({"workspace_id":"diff-snapshot-linked"}),
        json!({"path":"other.txt"}),
        json!({"base":head}),
        json!({"head":base}),
        json!({"merge_base":true}),
        json!({"diff_version":format!("sha256:{}", "0".repeat(64))}),
        json!({"snapshot_id":format!("sha256:{}", "0".repeat(64))}),
    ] {
        let mut arguments = read.clone();
        arguments
            .as_object_mut()
            .unwrap()
            .extend(mismatched.as_object().unwrap().clone());
        let (outcome, missing, _, _) =
            git_diff_snapshot_turn(&mut product, &mut provider, arguments);
        assert_eq!(outcome, EffectOutcome::Failed, "{missing}");
        assert_eq!(
            serde_json::from_str::<Value>(&missing).unwrap()["error"],
            "snapshot_unavailable"
        );
    }
    let (outcome, page, _, _) = git_diff_snapshot_turn(&mut product, &mut provider, read.clone());
    assert_saved_page(outcome, &page, &source_attempt, &source_effect);

    let (outcome, replacement, replacement_attempt, replacement_effect) =
        git_diff_snapshot_turn(&mut product, &mut provider, capture);
    assert_eq!(outcome, EffectOutcome::Applied, "{replacement}");
    let (replacement_header, _) = git_diff_streams(&replacement);
    assert_eq!(
        git_diff_field(replacement_header, "snapshot_available"),
        "true"
    );
    assert_eq!(git_diff_field(replacement_header, "diff_version"), version);
    assert_ne!(
        git_diff_field(replacement_header, "snapshot_id"),
        snapshot_id
    );
    assert_ne!(replacement_attempt, source_attempt);
    assert_ne!(replacement_effect, source_effect);
    assert_eq!(
        git_diff_json_string(replacement_header, "source_attempt_id"),
        replacement_attempt
    );
    assert_eq!(
        git_diff_json_string(replacement_header, "source_effect_id"),
        replacement_effect
    );
    let (outcome, unavailable, _, _) =
        git_diff_snapshot_turn(&mut product, &mut provider, read.clone());
    assert_eq!(outcome, EffectOutcome::Failed, "{unavailable}");
    assert_eq!(
        serde_json::from_str::<Value>(&unavailable).unwrap()["error"],
        "snapshot_unavailable"
    );
    let mut replacement_read = read;
    replacement_read["diff_version"] = json!(git_diff_field(replacement_header, "diff_version"));
    replacement_read["snapshot_id"] = json!(git_diff_field(replacement_header, "snapshot_id"));
    drop(product);
    let mut reopened = open();
    let mut provider = scripted_tools::ScriptedProvider::default();
    let (outcome, unavailable, _, _) =
        git_diff_snapshot_turn(&mut reopened, &mut provider, replacement_read);
    assert_eq!(outcome, EffectOutcome::Failed, "{unavailable}");
    assert_eq!(
        serde_json::from_str::<Value>(&unavailable).unwrap()["error"],
        "snapshot_unavailable"
    );
    drop(reopened);

    // Forty hexadecimal characters are only a prefix in a SHA-256 repository.
    let sha256_root = directory.path().join("sha256");
    fs::create_dir(&sha256_root).unwrap();
    git_diff_git(&sha256_root, &["init", "-q", "--object-format=sha256"]);
    fs::write(sha256_root.join("change.txt"), "before\n").unwrap();
    git_diff_git(&sha256_root, &["add", "--", "change.txt"]);
    let tree = git_diff_oid(&sha256_root, &["write-tree"]);
    let sha256_base = git_diff_commit_tree(&sha256_root, &tree, &[], "sha256 base");
    fs::write(sha256_root.join("change.txt"), "after\n").unwrap();
    git_diff_git(&sha256_root, &["add", "--", "change.txt"]);
    let tree = git_diff_oid(&sha256_root, &["write-tree"]);
    let sha256_head = git_diff_commit_tree(&sha256_root, &tree, &[&sha256_base], "sha256 head");
    assert_eq!(sha256_head.len(), 64);
    git_diff_git(&sha256_root, &["update-ref", "HEAD", &sha256_head]);

    let mut sha256_config: Value = serde_json::from_str(&config).unwrap();
    sha256_config["database_path"] = json!(directory.path().join("sha256.db"));
    sha256_config["workspace_root"] = json!(sha256_root);
    sha256_config["workspace_id"] = json!("diff-snapshot-sha256");
    sha256_config["session_id"] = json!("diff-snapshot-sha256-session");
    sha256_config
        .as_object_mut()
        .unwrap()
        .remove("linked_workspace");
    let mut sha256_product = Product::open_or_create(
        ProductConfig::from_json(&sha256_config.to_string()).unwrap(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let mut provider = scripted_tools::ScriptedProvider::default();
    let mut abbreviated = json!({
        "staged":false,"base":sha256_base,"head":&sha256_head[..40],
        "path":"change.txt","snapshot":"capture"
    });
    let (outcome, failure, _, _) =
        git_diff_snapshot_turn(&mut sha256_product, &mut provider, abbreviated.clone());
    assert_eq!(outcome, EffectOutcome::Failed, "{failure}");
    assert_eq!(
        serde_json::from_str::<Value>(&failure).unwrap()["error"],
        "snapshot_requires_full_commit"
    );
    abbreviated.as_object_mut().unwrap().remove("snapshot");
    let (outcome, current, _, _) =
        git_diff_snapshot_turn(&mut sha256_product, &mut provider, abbreviated.clone());
    assert_eq!(outcome, EffectOutcome::Applied, "{current}");
    assert_eq!(
        git_diff_field(git_diff_streams(&current).0, "head"),
        sha256_head
    );

    abbreviated["head"] = json!(sha256_head);
    abbreviated["snapshot"] = json!("capture");
    let (outcome, full, _, _) =
        git_diff_snapshot_turn(&mut sha256_product, &mut provider, abbreviated.clone());
    assert_eq!(outcome, EffectOutcome::Applied, "{full}");
    let (header, patch) = git_diff_streams(&full);
    assert_eq!(git_diff_field(header, "head"), sha256_head);
    assert_eq!(git_diff_field(header, "snapshot_available"), "true");
    assert!(patch.contains("-before\n+after\n"), "{patch}");
    abbreviated["snapshot"] = json!("read");
    abbreviated["snapshot_id"] = json!(git_diff_field(header, "snapshot_id"));
    abbreviated["diff_version"] = json!(git_diff_field(header, "diff_version"));
    let (outcome, saved, _, _) =
        git_diff_snapshot_turn(&mut sha256_product, &mut provider, abbreviated);
    assert_eq!(outcome, EffectOutcome::Applied, "{saved}");
    let (saved_header, saved_patch) = git_diff_streams(&saved);
    assert_eq!(git_diff_field(saved_header, "output_source"), "captured");
    assert_eq!(saved_patch, patch);
}

#[test]
fn git_diff_from_empty_tree_reads_historical_mode_and_content_across_pages() {
    let directory = TestDirectory::new("empty-tree-diff");
    let root = directory.path();
    let path = "check totals";
    git_diff_git(root, &["init", "-q", "--object-format=sha256"]);
    fs::write(root.join(path), "historical totals\n").unwrap();
    git_diff_git(root, &["add", "--", path]);
    git_diff_git(root, &["update-index", "--chmod=+x", "--", path]);
    let tree = git_diff_oid(root, &["write-tree"]);
    let head = git_diff_commit_tree(root, &tree, &[], "first commit");
    fs::write(root.join(path), "live totals\n").unwrap();
    let workspace = managed_workspace(root, "empty-tree-diff");
    let mut args =
        json!({"staged":false,"empty_tree":true,"head":head,"path":path,"byte_count":48});
    let Some((outcome, first)) = git_diff_execute(&workspace, args.clone()) else {
        return;
    };
    assert_eq!(outcome, EffectOutcome::Applied, "{first}");
    let (header, first_part) = git_diff_streams(&first);
    assert_eq!(git_diff_field(header, "comparison"), "empty_tree");
    assert_eq!(git_diff_field(header, "head"), head);
    args["byte_offset"] = json!(git_diff_field(header, "next_byte").parse::<u64>().unwrap());
    args["diff_version"] = json!(git_diff_field(header, "diff_version"));
    args.as_object_mut().unwrap().remove("byte_count");
    let (outcome, next) = git_diff_execute(&workspace, args).unwrap();
    assert_eq!(outcome, EffectOutcome::Applied, "{next}");
    let (header, second_part) = git_diff_streams(&next);
    assert_eq!(git_diff_field(header, "eof"), "true");
    let patch = format!("{first_part}{second_part}");
    assert!(patch.contains("new file mode 100755"), "{patch}");
    assert!(patch.contains("+historical totals"), "{patch}");
    assert!(!patch.contains("live totals"), "{patch}");
}

#[test]
fn git_diff_fixed_commits_show_gitlink_pointer_changes() {
    let directory = TestDirectory::new("git-diff-gitlink");
    let root = directory.path();
    let path = "deps/library";
    git_diff_git(root, &["init", "-q"]);
    git_diff_git(root, &["config", "diff.submodule", "log"]);
    fs::write(
        root.join(".gitmodules"),
        "[submodule \"library\"]\n\tpath = deps/library\n\turl = ../library\n\tignore = all\n",
    )
    .unwrap();
    git_diff_git(root, &["add", "--", ".gitmodules"]);
    let tree = git_diff_oid(root, &["write-tree"]);
    let old = git_diff_commit_tree(root, &tree, &[], "old gitlink");
    let new = git_diff_commit_tree(root, &tree, &[&old], "new gitlink");

    git_diff_git(
        root,
        &["update-index", "--add", "--cacheinfo", "160000", &old, path],
    );
    let base_tree = git_diff_oid(root, &["write-tree"]);
    let base = git_diff_commit_tree(root, &base_tree, &[], "base");
    git_diff_git(root, &["update-index", "--cacheinfo", "160000", &new, path]);
    let head_tree = git_diff_oid(root, &["write-tree"]);
    let head = git_diff_commit_tree(root, &head_tree, &[&base], "head");
    git_diff_git(root, &["update-ref", "HEAD", &head]);

    let old_pointer = git_diff_oid(root, &["rev-parse", &format!("{base}:{path}")]);
    let new_pointer = git_diff_oid(root, &["rev-parse", &format!("{head}:{path}")]);
    assert_ne!(old_pointer, new_pointer);
    let workspace = managed_workspace(root, "git-diff-gitlink");
    let Some((outcome, result)) = git_diff_execute(
        &workspace,
        json!({"staged":false,"base":base,"head":head,"path":path}),
    ) else {
        return;
    };
    assert_eq!(outcome, EffectOutcome::Applied, "{result}");
    let (_, patch) = git_diff_streams(&result);
    for (sign, pointer) in [("-", &old_pointer), ("+", &new_pointer)] {
        let expected = format!("{sign}Subproject commit {pointer}");
        assert!(
            patch.lines().any(|line| line == expected.as_str()),
            "missing {expected} in:\n{patch}"
        );
    }
}

#[test]
fn git_diff_committed_attributes_follow_head_across_live_changes_and_pages() {
    let directory = TestDirectory::new("git-diff-committed-attributes");
    let root = directory.path();
    let attributes = root.join(".gitattributes");
    git_diff_git(root, &["init", "-q"]);
    let original = (0..80)
        .map(|index| format!("base_line_{index:03}\n"))
        .collect::<String>();
    let replacement = (0..80)
        .map(|index| format!("head_line_{index:03}\n"))
        .collect::<String>();
    fs::write(root.join("refund.py"), original).unwrap();
    git_diff_git(root, &["add", "--", "refund.py"]);
    git_diff_git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "-qm",
            "base",
        ],
    );
    let base = git_diff_oid(root, &["rev-parse", "HEAD"]);
    fs::write(root.join("refund.py"), replacement).unwrap();
    git_diff_git(root, &["add", "--", "refund.py"]);
    git_diff_git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "-qm",
            "text head",
        ],
    );
    let text_head = git_diff_oid(root, &["rev-parse", "HEAD"]);
    fs::write(&attributes, "*.py -diff\n").unwrap();
    let workspace = managed_workspace(root, "committed-attributes");

    let Some((outcome, full)) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":"refund.py","base":base,"head":text_head}),
    ) else {
        return;
    };
    assert_eq!(outcome, EffectOutcome::Applied);
    let (full_header, full_patch) = git_diff_streams(&full);
    assert_eq!(git_diff_field(full_header, "baseline"), base);
    assert_eq!(git_diff_field(full_header, "head"), text_head);
    assert!(full_patch.contains("-base_line_000"), "{full_patch}");
    assert!(full_patch.contains("+head_line_000"), "{full_patch}");
    assert!(!full_patch.contains("Binary files"), "{full_patch}");

    let (outcome, first) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":"refund.py","base":base,"head":text_head,"byte_count":64}),
    )
    .unwrap();
    assert_eq!(outcome, EffectOutcome::Applied);
    let (first_header, first_patch) = git_diff_streams(&first);
    let version = git_diff_field(first_header, "diff_version").to_owned();
    assert_eq!(version, git_diff_field(full_header, "diff_version"));
    let next: usize = git_diff_field(first_header, "next_byte").parse().unwrap();
    assert_eq!(first_patch, &full_patch[..next]);

    fs::write(&attributes, "*.py diff\n").unwrap();
    let (outcome, continuation) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":"refund.py","base":base,"head":text_head,"byte_offset":next,"byte_count":64,"diff_version":version}),
    )
    .unwrap();
    assert_eq!(outcome, EffectOutcome::Applied, "{continuation}");
    let (continuation_header, continuation_patch) = git_diff_streams(&continuation);
    assert_eq!(git_diff_field(continuation_header, "baseline"), base);
    assert_eq!(git_diff_field(continuation_header, "head"), text_head);
    assert_eq!(git_diff_field(continuation_header, "diff_version"), version);
    assert!(!continuation_patch.is_empty());
    assert!(full_patch[next..].starts_with(continuation_patch));
    assert_eq!(git_diff_oid(root, &["rev-parse", "HEAD"]), text_head);

    git_diff_git(root, &["add", "--", ".gitattributes"]);
    fs::write(&attributes, "*.py -diff\n").unwrap();
    let (outcome, dirty_attributes) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":"refund.py","base":base,"head":text_head}),
    )
    .unwrap();
    assert_eq!(outcome, EffectOutcome::Applied);
    assert_eq!(git_diff_streams(&dirty_attributes).1, full_patch);

    git_diff_git(root, &["add", "--", ".gitattributes"]);
    fs::remove_file(&attributes).unwrap();
    let (outcome, staged_attributes) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":"refund.py","base":base,"head":text_head}),
    )
    .unwrap();
    assert_eq!(outcome, EffectOutcome::Applied);
    assert_eq!(git_diff_streams(&staged_attributes).1, full_patch);

    fs::write(&attributes, "*.py -diff\n").unwrap();
    git_diff_git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "-qm",
            "binary attributes head",
        ],
    );
    let binary_head = git_diff_oid(root, &["rev-parse", "HEAD"]);
    fs::write(&attributes, "*.py diff\n").unwrap();
    git_diff_git(root, &["add", "--", ".gitattributes"]);
    fs::write(&attributes, "*.py diff\n# dirty\n").unwrap();
    let (outcome, committed_attributes) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":"refund.py","base":base,"head":binary_head,"merge_base":true}),
    )
    .unwrap();
    assert_eq!(outcome, EffectOutcome::Applied);
    let (committed_header, committed_patch) = git_diff_streams(&committed_attributes);
    assert_eq!(git_diff_field(committed_header, "baseline"), base);
    assert_eq!(git_diff_field(committed_header, "base_ref_commit"), base);
    assert_eq!(git_diff_field(committed_header, "head"), binary_head);
    assert_eq!(git_diff_field(committed_header, "comparison"), "merge_base");
    assert!(
        committed_patch.contains("Binary files a/refund.py and b/refund.py differ"),
        "{committed_patch}"
    );
    assert!(!committed_patch.contains("+head_line_000"));
    assert_eq!(git_diff_oid(root, &["rev-parse", "HEAD"]), binary_head);
}

#[test]
fn git_diff_commits_and_merge_base_bind_the_actual_refs_and_ignore_live_changes() {
    let directory = TestDirectory::new("git-diff-committed-branches");
    let root = directory.path();
    let path = "scope dir/story file.txt";
    git_diff_git(root, &["init", "-q"]);
    fs::create_dir(root.join("scope dir")).unwrap();
    fs::write(root.join(path), "ROOT\n").unwrap();
    git_diff_git(root, &["add", "--", path]);
    git_diff_git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "-qm",
            "root",
        ],
    );
    let ancestor = git_diff_oid(root, &["rev-parse", "HEAD"]);

    git_diff_git(root, &["checkout", "-qb", "base-ref"]);
    fs::write(root.join(path), "ROOT\nBASE_ONLY\n").unwrap();
    fs::write(root.join("outside.txt"), "OUTSIDE_SCOPE\n").unwrap();
    git_diff_git(root, &["add", "--", path, "outside.txt"]);
    git_diff_git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "-qm",
            "base",
        ],
    );
    let base = git_diff_oid(root, &["rev-parse", "HEAD"]);
    git_diff_git(root, &["checkout", "-qb", "head-ref", &ancestor]);
    fs::write(root.join(path), "ROOT\nHEAD_ONLY\n").unwrap();
    git_diff_git(root, &["add", "--", path]);
    git_diff_git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "-qm",
            "head",
        ],
    );
    let head = git_diff_oid(root, &["rev-parse", "HEAD"]);

    fs::write(root.join(path), "ROOT\nSTAGED_ONLY\n").unwrap();
    git_diff_git(root, &["add", "--", path]);
    fs::write(root.join(path), "ROOT\nUNSTAGED_ONLY\n").unwrap();
    fs::write(root.join("scope dir/untracked.txt"), "UNTRACKED_ONLY\n").unwrap();
    let status_before = git_diff_git(root, &["status", "--porcelain=v1"]);
    let workspace = managed_workspace(root, "committed-branches");
    let Some((outcome, exact)) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":path,"base":"base-ref","head":"head-ref"}),
    ) else {
        return;
    };
    assert_eq!(outcome, EffectOutcome::Applied);
    let (exact_header, exact_patch) = git_diff_streams(&exact);
    assert_eq!(git_diff_field(exact_header, "baseline"), base);
    assert_eq!(git_diff_field(exact_header, "head"), head);
    assert_eq!(git_diff_field(exact_header, "comparison"), "exact");
    assert!(!exact_header.contains("base_ref_commit:"));
    assert!(exact_patch.contains("-BASE_ONLY"), "{exact_patch}");
    assert!(exact_patch.contains("+HEAD_ONLY"), "{exact_patch}");
    for excluded in [
        "STAGED_ONLY",
        "UNSTAGED_ONLY",
        "UNTRACKED_ONLY",
        "OUTSIDE_SCOPE",
    ] {
        assert!(!exact_patch.contains(excluded), "{exact_patch}");
    }
    let exact_version = git_diff_field(exact_header, "diff_version").to_owned();
    let (outcome, exact_fixed) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":path,"base":base,"head":head,"diff_version":exact_version}),
    )
    .unwrap();
    assert_eq!(outcome, EffectOutcome::Applied);
    assert_eq!(
        git_diff_field(git_diff_streams(&exact_fixed).0, "diff_version"),
        exact_version
    );

    let (outcome, merge) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":path,"base":"base-ref","head":"head-ref","merge_base":true}),
    )
    .unwrap();
    assert_eq!(outcome, EffectOutcome::Applied);
    let (merge_header, merge_patch) = git_diff_streams(&merge);
    assert_eq!(git_diff_field(merge_header, "baseline"), ancestor);
    assert_eq!(git_diff_field(merge_header, "base_ref_commit"), base);
    assert_eq!(git_diff_field(merge_header, "head"), head);
    assert_eq!(git_diff_field(merge_header, "comparison"), "merge_base");
    assert!(merge_patch.contains("+HEAD_ONLY"), "{merge_patch}");
    for excluded in [
        "BASE_ONLY",
        "STAGED_ONLY",
        "UNSTAGED_ONLY",
        "UNTRACKED_ONLY",
        "OUTSIDE_SCOPE",
    ] {
        assert!(!merge_patch.contains(excluded), "{merge_patch}");
    }
    for merge_base in [false, true] {
        let (outcome, all_paths) = git_diff_execute(
            &workspace,
            json!({"staged":false,"base":"base-ref","head":"head-ref","merge_base":merge_base}),
        )
        .unwrap();
        assert_eq!(outcome, EffectOutcome::Applied);
        let (_, patch) = git_diff_streams(&all_paths);
        for excluded in ["STAGED_ONLY", "UNSTAGED_ONLY", "UNTRACKED_ONLY"] {
            assert!(!patch.contains(excluded), "{patch}");
        }
    }

    let (_, first_page) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":path,"base":"base-ref","head":"head-ref","merge_base":true,"byte_count":64}),
    ).unwrap();
    let (first_header, first_stdout) = git_diff_streams(&first_page);
    let version = git_diff_field(first_header, "diff_version").to_owned();
    let next: usize = git_diff_field(first_header, "next_byte").parse().unwrap();
    assert_eq!(first_stdout, &merge_patch[..next]);
    let (outcome, continuation) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":path,"base":base,"head":head,"merge_base":true,"byte_offset":next,"byte_count":64,"diff_version":version}),
    ).unwrap();
    assert_eq!(outcome, EffectOutcome::Applied);
    let (continuation_header, continuation_stdout) = git_diff_streams(&continuation);
    assert_eq!(git_diff_field(continuation_header, "diff_version"), version);
    assert!(merge_patch[next..].starts_with(continuation_stdout));
    let (outcome, wrong_base) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":path,"base":ancestor,"head":head,"merge_base":true,"byte_offset":next,"diff_version":version}),
    ).unwrap();
    assert_eq!(outcome, EffectOutcome::Failed);
    assert_eq!(
        serde_json::from_str::<Value>(&wrong_base).unwrap()["error"],
        "version_changed"
    );

    let (_, equal_exact) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":path,"base":ancestor,"head":head}),
    )
    .unwrap();
    let (equal_header, equal_patch) = git_diff_streams(&equal_exact);
    assert_eq!(equal_patch, merge_patch);
    let (outcome, changed_mode) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":path,"base":ancestor,"head":head,"merge_base":true,"diff_version":git_diff_field(equal_header,"diff_version")}),
    ).unwrap();
    assert_eq!(outcome, EffectOutcome::Failed);
    assert_eq!(
        serde_json::from_str::<Value>(&changed_mode).unwrap()["error"],
        "version_changed"
    );

    let base_tree = git_diff_oid(root, &["rev-parse", "base-ref^{tree}"]);
    let advanced_base = git_diff_commit_tree(
        root,
        &base_tree,
        &[&base],
        "advance base without changing its tree",
    );
    git_diff_git(root, &["update-ref", "refs/heads/base-ref", &advanced_base]);
    let (outcome, moved_base) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":path,"base":"base-ref","head":"head-ref","merge_base":true,"byte_offset":next,"diff_version":version}),
    ).unwrap();
    assert_eq!(outcome, EffectOutcome::Failed);
    assert_eq!(
        serde_json::from_str::<Value>(&moved_base).unwrap()["error"],
        "version_changed"
    );
    let (_, advanced_page) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":path,"base":"base-ref","head":"head-ref","merge_base":true}),
    )
    .unwrap();
    let (advanced_header, advanced_patch) = git_diff_streams(&advanced_page);
    assert_eq!(git_diff_field(advanced_header, "baseline"), ancestor);
    assert_eq!(advanced_patch, merge_patch);

    let head_tree = git_diff_oid(root, &["rev-parse", "head-ref^{tree}"]);
    let advanced_head = git_diff_commit_tree(
        root,
        &head_tree,
        &[&head],
        "advance head without changing its tree",
    );
    git_diff_git(root, &["update-ref", "refs/heads/head-ref", &advanced_head]);
    let (outcome, moved_head) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":path,"base":base,"head":"head-ref","merge_base":true,"byte_offset":next,"diff_version":version}),
    ).unwrap();
    assert_eq!(outcome, EffectOutcome::Failed);
    assert_eq!(
        serde_json::from_str::<Value>(&moved_head).unwrap()["error"],
        "version_changed"
    );
    let (outcome, pinned_again) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":path,"base":base,"head":head,"merge_base":true,"byte_offset":next,"diff_version":version}),
    ).unwrap();
    assert_eq!(outcome, EffectOutcome::Applied);
    assert_eq!(
        git_diff_field(git_diff_streams(&pinned_again).0, "diff_version"),
        version
    );
    assert_eq!(
        git_diff_git(root, &["status", "--porcelain=v1"]),
        status_before
    );
    assert_eq!(
        fs::read_to_string(root.join(path)).unwrap(),
        "ROOT\nUNSTAGED_ONLY\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("scope dir/untracked.txt")).unwrap(),
        "UNTRACKED_ONLY\n"
    );
}

#[test]
fn git_diff_rejects_unrelated_or_ambiguous_merge_bases_but_exact_needs_no_ancestor() {
    let directory = TestDirectory::new("git-diff-merge-ancestors");
    let root = directory.path();
    git_diff_git(root, &["init", "-q"]);
    fs::write(root.join("story.txt"), "common\n").unwrap();
    git_diff_git(root, &["add", "--", "story.txt"]);
    git_diff_git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "-qm",
            "root",
        ],
    );
    let ancestor = git_diff_oid(root, &["rev-parse", "HEAD"]);
    let tree = git_diff_oid(root, &["rev-parse", "HEAD^{tree}"]);
    let unrelated = git_diff_commit_tree(root, &tree, &[], "unrelated");
    let left = git_diff_commit_tree(root, &tree, &[&ancestor], "left");
    let right = git_diff_commit_tree(root, &tree, &[&ancestor], "right");
    let merge_left = git_diff_commit_tree(root, &tree, &[&left, &right], "merge left");
    let merge_right = git_diff_commit_tree(root, &tree, &[&right, &left], "merge right");
    let workspace = managed_workspace(root, "merge-ancestors");

    let Some((outcome, exact)) = git_diff_execute(
        &workspace,
        json!({"staged":false,"base":ancestor,"head":unrelated}),
    ) else {
        return;
    };
    assert_eq!(outcome, EffectOutcome::Applied);
    assert_eq!(
        git_diff_field(git_diff_streams(&exact).0, "comparison"),
        "exact"
    );
    let (outcome, no_base) = git_diff_execute(
        &workspace,
        json!({"staged":false,"base":ancestor,"head":unrelated,"merge_base":true}),
    )
    .unwrap();
    assert_eq!(outcome, EffectOutcome::Failed);
    assert!(
        no_base.contains("merge_base_resolution: no_common_ancestor"),
        "{no_base}"
    );
    assert!(no_base.contains("exit_code: Some(1)"), "{no_base}");
    assert!(!no_base.contains("diff_version:"));

    let (outcome, ambiguous) = git_diff_execute(
        &workspace,
        json!({"staged":false,"base":merge_left,"head":merge_right,"merge_base":true}),
    )
    .unwrap();
    assert_eq!(outcome, EffectOutcome::Failed);
    assert!(
        ambiguous.contains("merge_base_resolution: multiple_common_ancestors"),
        "{ambiguous}"
    );
    assert!(ambiguous.contains("merge_base_count: 2"), "{ambiguous}");
    assert!(
        ambiguous.contains(&left) && ambiguous.contains(&right),
        "{ambiguous}"
    );
    assert!(ambiguous.contains("exit_code: Some(0)"));
    assert!(!ambiguous.contains("diff_version:"));

    let (outcome, invalid_head) = git_diff_execute(
        &workspace,
        json!({"staged":false,"base":ancestor,"head":"no-such-revision"}),
    )
    .unwrap();
    assert_eq!(outcome, EffectOutcome::Failed);
    assert!(
        invalid_head.contains("head_resolution: failed"),
        "{invalid_head}"
    );
    assert!(!invalid_head.contains("diff_version:"));
}

#[test]
fn git_diff_paging_arguments_preserve_omitted_canonical_bytes_and_validate() {
    let directory = TestDirectory::new("git-diff-page-arguments");
    let workspace = managed_workspace(directory.path(), "git-diff-page-arguments");
    let planner = BuiltinToolPlanner::new(&workspace);
    let plan = |arguments: &str| {
        planner.plan_intent(
            &attempt("git-diff-page-arguments"),
            tool_call("git-diff-page-arguments"),
            GIT_DIFF_OPERATION,
            arguments,
        )
    };
    let omitted = plan(r#"{"staged":false}"#).unwrap();
    let null = plan(r#"{"staged":false,"byte_offset":null,"byte_count":null,"diff_version":null}"#)
        .unwrap();
    assert_eq!(
        omitted.normalized_arguments(),
        r#"{"schema_version":1,"staged":false,"path":null,"workspace_id":"workspace-git-diff-page-arguments"}"#
    );
    assert_eq!(omitted.normalized_arguments(), null.normalized_arguments());
    assert_eq!(omitted.resources(), null.resources());
    assert_eq!(omitted.effect().recovery(), &EffectRecovery::SafeRetry);
    let count_only = plan(r#"{"staged":false,"byte_count":4}"#).unwrap();
    assert_eq!(
        count_only.normalized_arguments(),
        r#"{"schema_version":1,"staged":false,"path":null,"workspace_id":"workspace-git-diff-page-arguments","byte_count":4}"#
    );
    assert_eq!(count_only.resources(), omitted.resources());
    for invalid in [
        json!({"staged":false,"byte_offset":1}),
        json!({"staged":false,"byte_offset":-1}),
        json!({"staged":false,"byte_count":3}),
        json!({"staged":false,"byte_count":49153}),
        json!({"staged":false,"diff_version":"sha256:BAD"}),
        json!({"staged":false,"diff_version":format!("sha256:{}", "A".repeat(64))}),
    ] {
        assert!(
            matches!(
                plan(&invalid.to_string()),
                Err(BuiltinToolError::InvalidArguments(_))
            ),
            "{invalid}"
        );
    }
}

#[test]
fn git_diff_pages_concatenate_more_than_600_kib_of_lossy_stdout() {
    let mut original = b"a".repeat(320_000);
    original.extend_from_slice("💩�".as_bytes());
    original.extend_from_slice(b"\xff");
    original.extend_from_slice(&b"b".repeat(350_000));
    original.push(b'\n');
    let directory = git_diff_fixture("git-diff-full-concat", &original, b"replacement\n");
    let direct = git_diff_direct(directory.path());
    let expected = String::from_utf8_lossy(&direct);
    assert!(expected.len() > 600 * 1024);
    let workspace = managed_workspace(directory.path(), "git-diff-full-concat");
    let mut joined = String::new();
    let mut version: Option<String> = None;
    for _ in 0..32 {
        let mut arguments = json!({"staged":false,"path":"long.txt"});
        if let Some(version) = &version {
            arguments["byte_offset"] = json!(joined.len());
            arguments["diff_version"] = json!(version);
        }
        let Some((outcome, text)) = git_diff_execute(&workspace, arguments) else {
            return;
        };
        assert_eq!(outcome, EffectOutcome::Applied);
        assert!(text.len() <= MAX_TOOL_RESULT_BYTES);
        let (header, stdout) = git_diff_streams(&text);
        let observed = git_diff_field(header, "diff_version");
        if let Some(version) = &version {
            assert_eq!(observed, version.as_str());
        } else {
            version = Some(observed.to_owned());
        }
        assert_eq!(
            git_diff_field(header, "byte_offset")
                .parse::<usize>()
                .unwrap(),
            joined.len()
        );
        assert_eq!(
            git_diff_field(header, "returned_bytes")
                .parse::<usize>()
                .unwrap(),
            stdout.len()
        );
        assert_eq!(
            git_diff_field(header, "size_bytes")
                .parse::<usize>()
                .unwrap(),
            expected.len()
        );
        assert_eq!(git_diff_field(header, "utf8_replacements"), "1");
        assert_eq!(
            git_diff_field(header, "stdout_omitted_bytes")
                .parse::<usize>()
                .unwrap(),
            expected.len() - stdout.len()
        );
        assert!(expected[joined.len()..].starts_with(stdout));
        joined.push_str(stdout);
        if header.lines().any(|line| line == "eof: true") {
            break;
        }
        assert!(!stdout.is_empty());
        assert_eq!(
            git_diff_field(header, "next_byte")
                .parse::<usize>()
                .unwrap(),
            joined.len()
        );
    }
    assert_eq!(joined.as_str(), expected.as_ref());
}

#[test]
fn git_diff_byte_windows_reject_bad_offsets_and_changed_versions() {
    let directory = git_diff_fixture(
        "git-diff-byte-boundaries",
        b"before \xe2\x82\xac\xff after\n",
        b"replacement\n",
    );
    let expected_bytes = git_diff_direct(directory.path());
    let expected = String::from_utf8_lossy(&expected_bytes);
    let euro_offset = expected.find('€').unwrap();
    let workspace = managed_workspace(directory.path(), "git-diff-byte-boundaries");
    let Some((outcome, first)) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":"long.txt","byte_count":4}),
    ) else {
        return;
    };
    assert_eq!(outcome, EffectOutcome::Applied);
    let (header, stdout) = git_diff_streams(&first);
    assert_eq!(stdout, &expected[..4]);
    assert_eq!(git_diff_field(header, "utf8_replacements"), "1");
    let version = git_diff_field(header, "diff_version").to_owned();

    let (outcome, page) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":"long.txt","byte_offset":euro_offset,"byte_count":4,"diff_version":version}),
    ).unwrap();
    assert_eq!(outcome, EffectOutcome::Applied);
    let (_, stdout) = git_diff_streams(&page);
    assert_eq!(stdout, &expected[euro_offset..euro_offset + 3]);
    for (offset, error) in [
        (euro_offset + 1, "invalid_byte_offset"),
        (expected.len() + 1, "offset_out_of_bounds"),
    ] {
        let (outcome, result) = git_diff_execute(
            &workspace,
            json!({"staged":false,"path":"long.txt","byte_offset":offset,"diff_version":version}),
        )
        .unwrap();
        assert_eq!(outcome, EffectOutcome::Failed);
        assert_eq!(
            serde_json::from_str::<Value>(&result).unwrap()["error"],
            error
        );
    }
    let (outcome, eof) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":"long.txt","byte_offset":expected.len(),"diff_version":version}),
    ).unwrap();
    assert_eq!(outcome, EffectOutcome::Applied);
    let (header, stdout) = git_diff_streams(&eof);
    assert!(stdout.is_empty());
    assert_eq!(git_diff_field(header, "eof"), "true");

    fs::write(directory.path().join("long.txt"), b"changed again\n").unwrap();
    let (outcome, result) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":"long.txt","byte_offset":u64::MAX,"diff_version":version}),
    )
    .unwrap();
    assert_eq!(outcome, EffectOutcome::Failed);
    assert_eq!(
        serde_json::from_str::<Value>(&result).unwrap()["error"],
        "version_changed"
    );
}

#[test]
fn git_diff_versions_bind_scope_root_staging_and_resolved_baseline() {
    let directory = git_diff_fixture("git-diff-scope-first", b"old\n", b"new\n");
    let other = git_diff_fixture("git-diff-scope-second", b"old\n", b"new\n");
    let workspace = managed_workspace(directory.path(), "git-diff-shared-id");
    let other_workspace = managed_workspace(other.path(), "git-diff-shared-id");

    let Some((outcome, root_page)) = git_diff_execute(&workspace, json!({"staged":false})) else {
        return;
    };
    assert_eq!(outcome, EffectOutcome::Applied);
    let (root_header, root_stdout) = git_diff_streams(&root_page);
    let root_version = git_diff_field(root_header, "diff_version");
    let (_, path_page) =
        git_diff_execute(&workspace, json!({"staged":false,"path":"long.txt"})).unwrap();
    let (path_header, path_stdout) = git_diff_streams(&path_page);
    assert_eq!(root_stdout, path_stdout);
    assert_ne!(root_version, git_diff_field(path_header, "diff_version"));
    let (outcome, changed) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":"long.txt","diff_version":root_version}),
    )
    .unwrap();
    assert_eq!(outcome, EffectOutcome::Failed);
    assert_eq!(
        serde_json::from_str::<Value>(&changed).unwrap()["error"],
        "version_changed"
    );
    let (_, other_page) = git_diff_execute(&other_workspace, json!({"staged":false})).unwrap();
    let (other_header, other_stdout) = git_diff_streams(&other_page);
    assert_eq!(root_stdout, other_stdout);
    assert_ne!(root_version, git_diff_field(other_header, "diff_version"));
    let (outcome, changed) = git_diff_execute(
        &other_workspace,
        json!({"staged":false,"diff_version":root_version}),
    )
    .unwrap();
    assert_eq!(outcome, EffectOutcome::Failed);
    assert_eq!(
        serde_json::from_str::<Value>(&changed).unwrap()["error"],
        "version_changed"
    );

    fs::write(directory.path().join("long.txt"), b"old\n").unwrap();
    git_diff_git(
        directory.path(),
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "-qm",
            "base",
        ],
    );
    let commit = String::from_utf8(git_diff_git(directory.path(), &["rev-parse", "HEAD"]))
        .unwrap()
        .trim()
        .to_owned();
    fs::write(directory.path().join("long.txt"), b"new\n").unwrap();
    let (_, working) =
        git_diff_execute(&workspace, json!({"staged":false,"path":"long.txt"})).unwrap();
    let (working_header, working_stdout) = git_diff_streams(&working);
    let working_version = git_diff_field(working_header, "diff_version").to_owned();
    let (_, symbolic) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":"long.txt","base":"HEAD"}),
    )
    .unwrap();
    let (symbolic_header, _) = git_diff_streams(&symbolic);
    let baseline_version = git_diff_field(symbolic_header, "diff_version").to_owned();
    assert_ne!(working_version, baseline_version);
    let (outcome, fixed) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":"long.txt","base":commit,"diff_version":baseline_version}),
    )
    .unwrap();
    assert_eq!(outcome, EffectOutcome::Applied);
    assert_eq!(
        git_diff_field(git_diff_streams(&fixed).0, "diff_version"),
        baseline_version
    );

    git_diff_git(directory.path(), &["add", "--", "long.txt"]);
    let (_, staged) =
        git_diff_execute(&workspace, json!({"staged":true,"path":"long.txt"})).unwrap();
    let (staged_header, staged_stdout) = git_diff_streams(&staged);
    assert_eq!(working_stdout, staged_stdout);
    assert_ne!(
        working_version,
        git_diff_field(staged_header, "diff_version")
    );
    let (outcome, changed) = git_diff_execute(
        &workspace,
        json!({"staged":true,"path":"long.txt","diff_version":working_version}),
    )
    .unwrap();
    assert_eq!(outcome, EffectOutcome::Failed);
    assert_eq!(
        serde_json::from_str::<Value>(&changed).unwrap()["error"],
        "version_changed"
    );

    git_diff_git(directory.path(), &["reset", "--quiet"]);
    git_diff_git(
        directory.path(),
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "--allow-empty",
            "-qm",
            "new base",
        ],
    );
    let (outcome, changed) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":"long.txt","base":"HEAD","diff_version":baseline_version}),
    )
    .unwrap();
    assert_eq!(outcome, EffectOutcome::Failed);
    assert_eq!(
        serde_json::from_str::<Value>(&changed).unwrap()["error"],
        "version_changed"
    );
    let (outcome, fixed_again) = git_diff_execute(
        &workspace,
        json!({"staged":false,"path":"long.txt","base":commit,"diff_version":baseline_version}),
    )
    .unwrap();
    assert_eq!(outcome, EffectOutcome::Applied);
    assert_eq!(
        git_diff_field(git_diff_streams(&fixed_again).0, "diff_version"),
        baseline_version
    );
}

#[test]
fn git_diff_binary_notice_and_failed_git_have_honest_results() {
    let directory = git_diff_fixture("git-diff-binary", b"old\0binary\n", b"new\0binary\n");
    let workspace = managed_workspace(directory.path(), "git-diff-binary");
    let Some((outcome, result)) = git_diff_execute(&workspace, json!({"staged":false})) else {
        return;
    };
    assert_eq!(outcome, EffectOutcome::Applied);
    let (header, stdout) = git_diff_streams(&result);
    assert!(stdout.contains("Binary files a/long.txt and b/long.txt differ"));
    assert_eq!(git_diff_field(header, "eof"), "true");

    let empty = TestDirectory::new("git-diff-failed");
    let empty_workspace = managed_workspace(empty.path(), "git-diff-failed");
    let (outcome, result) = git_diff_execute(&empty_workspace, json!({"staged":false})).unwrap();
    assert_eq!(outcome, EffectOutcome::Failed);
    assert!(result.contains("termination: exited"));
    assert!(!result.contains("diff_version:"));
}

const GIT_READ_FILE_PATH: &str = ":(glob) same :file.txt";

fn git_read_file_fixture(root: &Path, label: &str, historical: &str) -> String {
    fs::create_dir(root).unwrap();
    git_diff_git(root, &["init", "-q"]);
    fs::write(root.join(GIT_READ_FILE_PATH), historical).unwrap();
    fs::create_dir(root.join("folder space")).unwrap();
    fs::write(root.join("folder space/child.txt"), "child\n").unwrap();
    fs::write(root.join("binary.bin"), [b'a', 0, b'b']).unwrap();
    fs::write(root.join("non-utf8.bin"), [b'a', 0xff, b'b']).unwrap();
    std::os::unix::fs::symlink(GIT_READ_FILE_PATH, root.join("historical-link")).unwrap();
    git_diff_git(
        root,
        &[
            "--literal-pathspecs",
            "add",
            "--",
            GIT_READ_FILE_PATH,
            "folder space/child.txt",
            "binary.bin",
            "non-utf8.bin",
            "historical-link",
        ],
    );
    git_diff_git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "historical",
        ],
    );
    let historical_commit = git_diff_oid(root, &["rev-parse", "HEAD"]);

    let head = format!("{label} HEAD bait\n");
    fs::write(root.join(GIT_READ_FILE_PATH), &head).unwrap();
    git_diff_git(
        root,
        &["--literal-pathspecs", "add", "--", GIT_READ_FILE_PATH],
    );
    git_diff_git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "later HEAD",
        ],
    );
    assert_ne!(
        git_diff_oid(root, &["rev-parse", "HEAD"]),
        historical_commit
    );

    let replacement = format!("{label} replace-object bait\n");
    fs::write(root.join(GIT_READ_FILE_PATH), &replacement).unwrap();
    git_diff_git(
        root,
        &["--literal-pathspecs", "add", "--", GIT_READ_FILE_PATH],
    );
    let replacement_tree = git_diff_oid(root, &["write-tree"]);
    let replacement_commit = git_diff_commit_tree(root, &replacement_tree, &[], "replacement");
    git_diff_git(root, &["replace", &historical_commit, &replacement_commit]);

    let staged = format!("{label} index bait\n");
    let dirty = format!("{label} worktree bait\n");
    fs::write(root.join(GIT_READ_FILE_PATH), &staged).unwrap();
    git_diff_git(
        root,
        &["--literal-pathspecs", "add", "--", GIT_READ_FILE_PATH],
    );
    fs::write(root.join(GIT_READ_FILE_PATH), &dirty).unwrap();

    let historical_object = format!("{historical_commit}:{GIT_READ_FILE_PATH}");
    assert_eq!(
        git_diff_git(root, &["--no-replace-objects", "show", &historical_object]),
        historical.as_bytes()
    );
    assert_eq!(
        git_diff_git(root, &["show", &historical_object]),
        replacement.as_bytes()
    );
    assert_eq!(
        git_diff_git(root, &["show", &format!("HEAD:{GIT_READ_FILE_PATH}")]),
        head.as_bytes()
    );
    assert_eq!(
        git_diff_git(root, &["show", &format!(":{GIT_READ_FILE_PATH}")]),
        staged.as_bytes()
    );
    assert_eq!(
        fs::read(root.join(GIT_READ_FILE_PATH)).unwrap(),
        dirty.as_bytes()
    );
    historical_commit
}

fn git_read_file_execute(
    workspace: &ManagedWorkspace,
    arguments: Value,
) -> Option<(EffectOutcome, ToolResultContent)> {
    let intent = BuiltinToolPlanner::new(workspace)
        .plan_intent(
            &attempt("git-read-file"),
            tool_call("git-read-file"),
            GIT_READ_FILE_OPERATION,
            &arguments.to_string(),
        )
        .unwrap();
    let execution = match BuiltinToolExecutor::new(workspace).execute_intent(&intent) {
        Ok(execution) => execution,
        Err(BuiltinToolError::Process(ProcessExecutionError::StrongSandboxUnavailable))
            if std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() =>
        {
            eprintln!("SKIP: outer host does not permit Strong Git inspection enforcement");
            return None;
        }
        Err(error) => panic!("git.read_file failed unexpectedly: {error}"),
    };
    Some((execution.outcome(), execution.result().content().clone()))
}

fn git_read_file_page<'a>(
    text: &'a str,
    commit: &str,
    path: &str,
    expected: &str,
    offset: usize,
) -> (&'a str, Option<usize>) {
    assert!(text.len() <= MAX_TOOL_RESULT_BYTES);
    let (header, body) = text
        .split_once("\n\n")
        .expect("metadata and body are separated");
    assert_eq!(git_diff_field(header, "commit"), commit);
    assert_eq!(git_diff_field(header, "path"), path);
    assert_eq!(
        git_diff_field(header, "byte_offset")
            .parse::<usize>()
            .unwrap(),
        offset
    );
    assert_eq!(
        git_diff_field(header, "returned_bytes")
            .parse::<usize>()
            .unwrap(),
        body.len()
    );
    assert_eq!(
        git_diff_field(header, "size_bytes")
            .parse::<usize>()
            .unwrap(),
        expected.len()
    );
    let end = offset + body.len();
    assert!(expected.is_char_boundary(offset));
    assert!(expected.is_char_boundary(end));
    assert_eq!(body.as_bytes(), &expected.as_bytes()[offset..end]);
    if header.lines().any(|line| line == "eof: true") {
        assert_eq!(end, expected.len());
        (body, None)
    } else {
        let next = git_diff_field(header, "next_byte")
            .parse::<usize>()
            .unwrap();
        assert_eq!(next, end);
        assert!(next > offset);
        (body, Some(next))
    }
}

fn assert_git_read_file_failed(outcome: EffectOutcome, result: &str, expected_error: &str) {
    assert_eq!(outcome, EffectOutcome::Failed, "{result}");
    let failure: Value = serde_json::from_str(result).expect("read failure returns JSON");
    assert_eq!(failure["error"], expected_error, "{result}");
    if expected_error == "git_query_failed" {
        assert_eq!(failure["stage"], "commit", "{result}");
        assert!(
            failure["stderr"]
                .as_str()
                .is_some_and(|text| !text.trim().is_empty()),
            "{result}"
        );
    }
}

const HISTORICAL_STANDARD_RATE: &str = "billing/contracts/standard_rate.py";
const HISTORICAL_PRIORITY_RATE: &str = "billing/contracts/archive/priority rate.py";
const HISTORICAL_RATE_NOTES: &str = "billing/contracts/archive/notes.txt";
const HISTORICAL_RATE_PATTERN: &str = "*rate*.py";

fn git_glob_fixture(root: &Path) -> String {
    fs::create_dir_all(root.join("billing/contracts/archive")).unwrap();
    git_diff_git(root, &["init", "-q"]);
    fs::write(
        root.join(HISTORICAL_STANDARD_RATE),
        "PRIMARY standard rate = 200\n",
    )
    .unwrap();
    fs::write(
        root.join(HISTORICAL_PRIORITY_RATE),
        "PRIMARY priority rate = 300\n",
    )
    .unwrap();
    fs::set_permissions(
        root.join(HISTORICAL_PRIORITY_RATE),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    fs::write(root.join(HISTORICAL_RATE_NOTES), "notes 200 额度\n").unwrap();
    std::os::unix::fs::symlink(
        "standard_rate.py",
        root.join("billing/contracts/link_rate.py"),
    )
    .unwrap();
    let commit = |message| {
        git_diff_git(
            root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.test",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                message,
            ],
        );
    };
    git_diff_git(root, &["add", "--", "."]);
    commit("historical rates");
    let historical_commit = git_diff_oid(root, &["rev-parse", "HEAD"]);

    fs::remove_dir_all(root.join("billing")).unwrap();
    fs::create_dir(root.join("current")).unwrap();
    fs::write(root.join("current/checkout_rate.py"), "checkout bait\n").unwrap();
    git_diff_git(root, &["add", "-A"]);
    commit("different checkout");
    git_diff_git(root, &["checkout", "--detach", "-q", "HEAD"]);
    assert_ne!(
        git_diff_oid(root, &["rev-parse", "HEAD"]),
        historical_commit
    );
    fs::create_dir(root.join("scratch")).unwrap();
    fs::write(root.join("scratch/draft_rate.py"), "untracked bait\n").unwrap();
    fs::write(root.join("scratch/staged_rate.py"), "index bait\n").unwrap();
    git_diff_git(root, &["add", "--", "scratch/staged_rate.py"]);
    historical_commit
}

fn git_glob_execute_with(
    workspace: &ManagedWorkspace,
    executor: &BuiltinToolExecutor<'_>,
    arguments: Value,
) -> (EffectOutcome, Value) {
    let intent = BuiltinToolPlanner::new(workspace)
        .plan_intent(
            &attempt("git-glob"),
            tool_call("git-glob"),
            "git.glob",
            &arguments.to_string(),
        )
        .expect("git.glob must accept the historical discovery request");
    let execution = executor
        .execute_intent(&intent)
        .expect("git.glob must execute the historical discovery request");
    let ToolResultContent::Json(encoded) = execution.result().content() else {
        panic!("git.glob returns JSON");
    };
    (execution.outcome(), serde_json::from_str(encoded).unwrap())
}

fn git_glob_execute(workspace: &ManagedWorkspace, arguments: Value) -> Value {
    let executor = BuiltinToolExecutor::new(workspace);
    let (outcome, result) = git_glob_execute_with(workspace, &executor, arguments);
    assert_eq!(outcome, EffectOutcome::Applied, "{result}");
    result
}

#[test]
fn git_glob_finds_historical_paths_for_git_read_file() {
    let directory = TestDirectory::new("git-glob-history");
    let root = directory.path();
    let commit = git_glob_fixture(root);
    let workspace_id = "workspace-git-glob-history";
    let workspace = managed_workspace(root, "git-glob-history");
    let planner = BuiltinToolPlanner::new(&workspace);

    let live = planner
        .plan_intent(
            &attempt("git-glob-live-baseline"),
            tool_call("git-glob-live-baseline"),
            WORKSPACE_GLOB_OPERATION,
            &json!({"workspace_id":workspace_id,"pattern":HISTORICAL_RATE_PATTERN}).to_string(),
        )
        .unwrap();
    let live = BuiltinToolExecutor::new(&workspace)
        .execute_intent(&live)
        .unwrap();
    assert_eq!(live.outcome(), EffectOutcome::Applied);
    let live = live.result().content().as_str();
    assert!(live.contains("current/checkout_rate.py"), "{live}");
    assert!(live.contains("scratch/draft_rate.py"), "{live}");
    assert!(!live.contains(HISTORICAL_STANDARD_RATE), "{live}");
    assert!(!live.contains(HISTORICAL_PRIORITY_RATE), "{live}");
    assert!(matches!(
        planner.plan_intent(
            &attempt("git-glob-read-without-path"),
            tool_call("git-glob-read-without-path"),
            GIT_READ_FILE_OPERATION,
            &json!({"workspace_id":workspace_id,"commit":commit}).to_string(),
        ),
        Err(BuiltinToolError::InvalidArguments(_))
    ));
    let (outcome, wildcard_read) = git_read_file_execute(
        &workspace,
        json!({"workspace_id":workspace_id,"commit":commit,"path":HISTORICAL_RATE_PATTERN}),
    )
    .expect("the baseline requires Strong Git inspection");
    assert_git_read_file_failed(outcome, wildcard_read.as_str(), "not_found");
    let (outcome, known_read) = git_read_file_execute(
        &workspace,
        json!({"workspace_id":workspace_id,"commit":commit,"path":HISTORICAL_STANDARD_RATE}),
    )
    .expect("the baseline requires Strong Git inspection");
    assert_eq!(outcome, EffectOutcome::Applied);
    let ToolResultContent::Text(known_read) = known_read else {
        panic!("git.read_file returns text for a known historical path");
    };
    assert_eq!(
        git_read_file_page(
            &known_read,
            &commit,
            HISTORICAL_STANDARD_RATE,
            "PRIMARY standard rate = 200\n",
            0,
        ),
        ("PRIMARY standard rate = 200\n", None)
    );
    eprintln!("baseline: live glob sees checkout bait, while historical read needs a literal path");

    let result = git_glob_execute(
        &workspace,
        json!({"commit":commit,"pattern":HISTORICAL_RATE_PATTERN}),
    );
    assert_eq!(result["workspace_id"], workspace_id);
    assert_eq!(result["commit"], commit);
    assert_eq!(result["pattern"], HISTORICAL_RATE_PATTERN);
    assert_eq!(result["eof"], true);
    let tree_paths = git_diff_git(
        root,
        &[
            "ls-tree",
            "-r",
            "--name-only",
            "-z",
            &commit,
            "--",
            HISTORICAL_PRIORITY_RATE,
            HISTORICAL_STANDARD_RATE,
        ],
    );
    let expected_paths: Vec<_> = std::str::from_utf8(&tree_paths)
        .unwrap()
        .split_terminator('\0')
        .collect();
    assert_eq!(
        expected_paths,
        [HISTORICAL_PRIORITY_RATE, HISTORICAL_STANDARD_RATE]
    );
    assert_eq!(result["paths"], json!(expected_paths));
    for path in result["paths"].as_array().unwrap() {
        let path = path.as_str().expect("git.glob paths are strings");
        let expected = if path == HISTORICAL_PRIORITY_RATE {
            "PRIMARY priority rate = 300\n"
        } else {
            "PRIMARY standard rate = 200\n"
        };
        let (outcome, content) = git_read_file_execute(
            &workspace,
            json!({"workspace_id":workspace_id,"commit":commit,"path":path}),
        )
        .expect("git.read_file requires Strong Git inspection");
        assert_eq!(outcome, EffectOutcome::Applied);
        let ToolResultContent::Text(text) = content else {
            panic!("a discovered historical path must be readable");
        };
        assert_eq!(
            git_read_file_page(&text, &commit, path, expected, 0),
            (expected, None)
        );
    }

    let first = git_glob_execute(
        &workspace,
        json!({"workspace_id":workspace_id,"commit":commit,"pattern":HISTORICAL_RATE_PATTERN,"limit":1}),
    );
    assert_eq!(first["eof"], false);
    assert_eq!(first["paths"], json!([expected_paths[0]]));
    let next = first["next_offset"]
        .as_u64()
        .expect("incomplete page has next_offset");
    assert_eq!(next, 1);
    fs::write(root.join("scratch/draft_rate.py"), "changed live bait\n").unwrap();
    fs::write(root.join("scratch/new_rate.py"), "new live bait\n").unwrap();
    let second = git_glob_execute(
        &workspace,
        json!({"workspace_id":workspace_id,"commit":commit,"pattern":HISTORICAL_RATE_PATTERN,"offset":next,"limit":1}),
    );
    assert_eq!(second["eof"], true);
    assert_eq!(second["paths"], json!([expected_paths[1]]));

    let scoped = git_glob_execute(
        &workspace,
        json!({"workspace_id":workspace_id,"commit":commit,"pattern":"billing/contracts/*rate*.py"}),
    );
    assert_eq!(scoped["paths"], json!([HISTORICAL_STANDARD_RATE]));
    for arguments in [
        json!({"commit":"HEAD","pattern":HISTORICAL_RATE_PATTERN}),
        json!({"commit":commit,"pattern":HISTORICAL_RATE_PATTERN,"limit":0}),
        json!({"commit":commit,"pattern":HISTORICAL_RATE_PATTERN,"limit":101}),
    ] {
        assert!(matches!(
            planner.plan_intent(
                &attempt("git-glob-invalid"),
                tool_call("git-glob-invalid"),
                "git.glob",
                &arguments.to_string(),
            ),
            Err(BuiltinToolError::InvalidArguments(_))
        ));
    }
}

#[test]
fn git_glob_contains_filters_history_and_fails_on_partial_git_output() {
    let directory = TestDirectory::new("git-glob-contains");
    let root = directory.path();
    let original = git_glob_fixture(root);
    let current = git_diff_oid(root, &["rev-parse", "HEAD"]);
    git_diff_git(root, &["checkout", "--detach", "-q", &original]);
    fs::write(root.join(".gitattributes"), "*.py -diff\n").unwrap();
    fs::write(root.join("raw.bin"), b"\0BINARY_LITERAL\n").unwrap();
    fs::write(root.join("raw.dat"), b"\xffBINARY_LITERAL\n").unwrap();
    git_diff_git(root, &["add", "--", ".gitattributes", "raw.bin", "raw.dat"]);
    git_diff_git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "historical binary attributes",
            "--only",
            "--",
            ".gitattributes",
            "raw.bin",
            "raw.dat",
        ],
    );
    let commit = git_diff_oid(root, &["rev-parse", "HEAD"]);
    git_diff_git(root, &["checkout", "--detach", "-q", &current]);
    fs::write(root.join(".git/info/attributes"), "*.py diff\n").unwrap();
    fs::write(root.join("current/checkout_rate.py"), "worktree 200\n").unwrap();
    fs::write(root.join("scratch/staged_rate.py"), "staged 200\n").unwrap();
    git_diff_git(root, &["add", "--", "scratch/staged_rate.py"]);
    fs::write(root.join("scratch/draft_rate.py"), "untracked 200\n").unwrap();

    // The committed content matches both a Python file and a different suffix.
    let raw_matches = git_diff_git(
        root,
        &[
            "--no-replace-objects",
            "grep",
            "-F",
            "-l",
            "-z",
            "-e",
            "200",
            &commit,
            "--",
        ],
    );
    assert_eq!(
        raw_matches,
        format!("{commit}:{HISTORICAL_RATE_NOTES}\0{commit}:{HISTORICAL_STANDARD_RATE}\0")
            .as_bytes()
    );

    let workspace_id = "workspace-git-glob-contains";
    let workspace = managed_workspace(root, "git-glob-contains");
    let executor = BuiltinToolExecutor::new(&workspace);
    let (outcome, unfiltered) = git_glob_execute_with(
        &workspace,
        &executor,
        json!({"workspace_id":workspace_id,"commit":commit,"pattern":HISTORICAL_RATE_PATTERN}),
    );
    assert_eq!(outcome, EffectOutcome::Applied, "{unfiltered}");
    assert_eq!(
        unfiltered["paths"],
        json!([HISTORICAL_PRIORITY_RATE, HISTORICAL_STANDARD_RATE])
    );

    let query = |pattern: &str, contains: &str| {
        git_glob_execute_with(
            &workspace,
            &executor,
            json!({"workspace_id":workspace_id,"commit":commit,"pattern":pattern,"contains":contains}),
        )
    };
    let (outcome, filtered) = query(HISTORICAL_RATE_PATTERN, "200");
    assert_eq!(outcome, EffectOutcome::Applied, "{filtered}");
    assert_eq!(filtered["workspace_id"], workspace_id);
    assert_eq!(filtered["commit"], commit);
    assert_eq!(filtered["paths"], json!([HISTORICAL_STANDARD_RATE]));
    assert_eq!(filtered["eof"], true);
    let path = filtered["paths"][0].as_str().unwrap();
    let (outcome, content) = git_read_file_execute(
        &workspace,
        json!({"workspace_id":workspace_id,"commit":filtered["commit"],"path":path}),
    )
    .expect("git.read_file requires Strong Git inspection");
    assert_eq!(outcome, EffectOutcome::Applied);
    let ToolResultContent::Text(text) = content else {
        panic!("the discovered historical path must be readable");
    };
    let expected = "PRIMARY standard rate = 200\n";
    assert_eq!(
        git_read_file_page(&text, &commit, path, expected, 0),
        (expected, None)
    );

    for contains in ["primary", "2.0"] {
        let (outcome, empty) = query(HISTORICAL_RATE_PATTERN, contains);
        assert_eq!(outcome, EffectOutcome::Applied, "{empty}");
        assert_eq!(empty["paths"], json!([]));
        assert_eq!(empty["eof"], true);
    }
    let (outcome, unicode) = query("*.txt", "额度");
    assert_eq!(outcome, EffectOutcome::Applied, "{unicode}");
    assert_eq!(unicode["paths"], json!([HISTORICAL_RATE_NOTES]));

    let (outcome, raw) = query("raw.*", "BINARY_LITERAL");
    assert_eq!(outcome, EffectOutcome::Applied, "{raw}");
    assert_eq!(raw["paths"], json!(["raw.bin", "raw.dat"]));
    let first = git_glob_execute_with(
        &workspace,
        &executor,
        json!({"commit":commit,"pattern":HISTORICAL_RATE_PATTERN,"contains":"PRIMARY","limit":1}),
    );
    assert_eq!(first.0, EffectOutcome::Applied);
    assert_eq!(first.1["paths"], json!([HISTORICAL_PRIORITY_RATE]));
    fs::write(root.join(".git/info/attributes"), "*.py -diff\n").unwrap();
    let second = git_glob_execute_with(
        &workspace,
        &executor,
        json!({"commit":commit,"pattern":HISTORICAL_RATE_PATTERN,"contains":"PRIMARY",
            "limit":1,"offset":first.1["next_offset"]}),
    );
    assert_eq!(second.0, EffectOutcome::Applied);
    assert_eq!(second.1["paths"], json!([HISTORICAL_STANDARD_RATE]));
    assert_eq!(second.1["eof"], true);

    let (outcome, both) = query(HISTORICAL_RATE_PATTERN, "PRIMARY");
    assert_eq!(outcome, EffectOutcome::Applied, "{both}");
    assert_eq!(
        both["paths"],
        json!([HISTORICAL_PRIORITY_RATE, HISTORICAL_STANDARD_RATE])
    );
    let missing_blob = git_diff_oid(
        root,
        &["rev-parse", &format!("{commit}:{HISTORICAL_PRIORITY_RATE}")],
    );
    fs::remove_file(
        root.join(".git/objects")
            .join(&missing_blob[..2])
            .join(&missing_blob[2..]),
    )
    .unwrap();
    let raw_partial = Command::new("/usr/bin/git")
        .args([
            "--no-replace-objects",
            "grep",
            "-F",
            "-l",
            "-z",
            "-e",
            "PRIMARY",
            &commit,
            "--",
        ])
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", root)
        .current_dir(root)
        .output()
        .unwrap();
    assert_eq!(raw_partial.status.code(), Some(0));
    assert_eq!(
        raw_partial.stdout,
        format!("{commit}:{HISTORICAL_STANDARD_RATE}\0").as_bytes()
    );
    let stderr = String::from_utf8_lossy(&raw_partial.stderr);
    assert!(stderr.contains(&missing_blob), "{stderr}");
    assert!(stderr.contains(HISTORICAL_PRIORITY_RATE), "{stderr}");

    let (outcome, failure) = query(HISTORICAL_RATE_PATTERN, "PRIMARY");
    assert_eq!(outcome, EffectOutcome::Failed, "{failure}");
    assert_eq!(failure["operation"], "git.glob");
    assert_eq!(failure["stage"], "search");
    assert_eq!(failure["error"], "git_query_failed");
    assert_eq!(failure["exit_code"], 0);
    assert!(
        failure["stderr"]
            .as_str()
            .is_some_and(|stderr| stderr.contains(&missing_blob)),
        "{failure}"
    );
}

#[test]
fn git_glob_warm_fixed_tree_pages_observe_missing_objects() {
    let directory = TestDirectory::new("git-glob-warm-pages");
    let root = directory.path();
    git_diff_git(root, &["init", "-q"]);
    git_diff_git(root, &["config", "gc.auto", "0"]);

    for branch in 0..3 {
        let branch_name = format!("branch-{branch:02}");
        fs::create_dir(root.join(&branch_name)).unwrap();
        let path = format!("{branch_name}/file.txt");
        fs::write(root.join(&path), format!("contents of {path}\n")).unwrap();
        if branch < 2 {
            fs::write(root.join(&branch_name).join("target-hit.txt"), "hit\n").unwrap();
        }
    }
    fs::write(root.join("branch-00/marker.bad"), "before\n").unwrap();
    fs::write(
        root.join("branch-01")
            .join(OsString::from_vec(b"marker-\xff.bad".to_vec())),
        "non-utf8\n",
    )
    .unwrap();
    fs::write(root.join("branch-02/marker.bad"), "after\n").unwrap();
    git_diff_git(root, &["add", "--", "."]);
    git_diff_git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "historical tree",
        ],
    );
    let commit = git_diff_oid(root, &["rev-parse", "HEAD"]);
    let missing_blob = git_diff_oid(
        root,
        &["rev-parse", &format!("{commit}:branch-02/file.txt")],
    );
    let missing_tree = git_diff_oid(root, &["rev-parse", &format!("{commit}:branch-02")]);

    let workspace_id = "workspace-git-glob-warm-pages";
    let workspace = managed_workspace(root, "git-glob-warm-pages");
    let executor = BuiltinToolExecutor::new(&workspace);
    let query = |pattern: &str, offset: usize, limit: usize| {
        git_glob_execute_with(
            &workspace,
            &executor,
            json!({
                "workspace_id": workspace_id,
                "commit": commit,
                "pattern": pattern,
                "offset": offset,
                "limit": limit,
            }),
        )
    };
    // The invalid name is matched but only fails inside its candidate window.
    let (outcome, before) = query("*.bad", 0, 1);
    assert_eq!(outcome, EffectOutcome::Applied, "{before}");
    assert_eq!(before["paths"], json!(["branch-00/marker.bad"]));
    assert_eq!(before["eof"], false);
    assert_eq!(before["next_offset"], 1);
    let (outcome, invalid) = query("*.bad", 1, 1);
    assert_eq!(outcome, EffectOutcome::Failed, "{invalid}");
    assert_eq!(invalid["stage"], "tree");
    assert_eq!(invalid["error"], "non_utf8_path");
    assert_eq!(invalid["match_index"], 1);
    let (outcome, after) = query("*.bad", 2, 1);
    assert_eq!(outcome, EffectOutcome::Applied, "{after}");
    assert_eq!(after["paths"], json!(["branch-02/marker.bad"]));
    assert_eq!(after["eof"], true);
    assert!(after.get("next_offset").is_none());

    let remove_object = |oid: &str| {
        fs::remove_file(root.join(".git/objects").join(&oid[..2]).join(&oid[2..])).unwrap();
        let output = Command::new("/usr/bin/git")
            .args(["cat-file", "-e", oid])
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("HOME", root)
            .current_dir(root)
            .output()
            .unwrap();
        assert!(!output.status.success(), "object {oid} must be missing");
    };
    let (outcome, wide_first) = query("*.txt", 0, 3);
    assert_eq!(outcome, EffectOutcome::Applied, "{wide_first}");
    assert_eq!(
        wide_first["paths"],
        json!([
            "branch-00/file.txt",
            "branch-00/target-hit.txt",
            "branch-01/file.txt"
        ])
    );
    assert_eq!(wide_first["eof"], false);
    assert_eq!(wide_first["next_offset"], 3);
    let (outcome, wide) = query("*.txt", 3, 2);
    assert_eq!(outcome, EffectOutcome::Applied, "{wide}");
    assert_eq!(wide["workspace_id"], workspace_id);
    assert_eq!(wide["commit"], commit);
    assert_eq!(wide["pattern"], "*.txt");
    assert_eq!(
        wide["paths"],
        json!(["branch-01/target-hit.txt", "branch-02/file.txt"])
    );
    assert_eq!(wide["eof"], true);
    assert!(wide.get("next_offset").is_none());

    remove_object(&missing_blob);
    let (outcome, after_blob_removal) = query("*.txt", 3, 2);
    assert_eq!(outcome, EffectOutcome::Applied, "{after_blob_removal}");
    assert_eq!(after_blob_removal, wide);
    let restored_blob = git_diff_oid(root, &["hash-object", "-w", "--", "branch-02/file.txt"]);
    assert_eq!(restored_blob, missing_blob);
    git_diff_git(root, &["cat-file", "-e", &missing_blob]);

    let (outcome, sparse_last) = query("*target*.txt", 1, 1);
    assert_eq!(outcome, EffectOutcome::Applied, "{sparse_last}");
    assert_eq!(sparse_last["paths"], json!(["branch-01/target-hit.txt"]));
    assert_eq!(sparse_last["eof"], true);
    assert!(sparse_last.get("next_offset").is_none());
    let (outcome, sparse) = query("*target*.txt", 0, 1);
    assert_eq!(outcome, EffectOutcome::Applied, "{sparse}");
    assert_eq!(sparse["paths"], json!(["branch-00/target-hit.txt"]));
    assert_eq!(sparse["eof"], false);
    assert_eq!(sparse["next_offset"], 1);

    // This tree is after the first page and contains no sparse matches.
    remove_object(&missing_tree);
    let (outcome, failure) = query("*target*.txt", 0, 1);
    assert_eq!(outcome, EffectOutcome::Failed, "{failure}");
    assert_eq!(failure["operation"], "git.glob");
    assert_eq!(failure["workspace_id"], workspace_id);
    assert_eq!(failure["commit"], commit);
    assert_eq!(failure["stage"], "tree");
    assert_eq!(failure["error"], "git_query_failed");
}

#[test]
fn git_read_file_pins_history_across_utf8_pages_and_settles_failures() {
    let directory = TestDirectory::new("git-read-file-pages");
    let root = directory.path().join("repo");
    let historical = "AB🙂尾\r\n\nPRIMARY released historical content\n";
    let commit = git_read_file_fixture(&root, "PRIMARY", historical);
    let workspace = managed_workspace(&root, "git-read-file-pages");
    let planner = BuiltinToolPlanner::new(&workspace);
    let plan = |commit: &str| {
        planner.plan_intent(
            &attempt("git-read-file-planner"),
            tool_call("git-read-file-planner"),
            GIT_READ_FILE_OPERATION,
            &json!({"commit":commit,"path":GIT_READ_FILE_PATH}).to_string(),
        )
    };
    assert!(plan(&"b".repeat(64)).is_ok());
    for reference in ["HEAD", "main:other file"] {
        assert!(matches!(
            plan(reference),
            Err(BuiltinToolError::InvalidArguments(_))
        ));
    }
    let arguments = |offset: usize| {
        json!({
            "schema_version": 1,
            "workspace_id": "workspace-git-read-file-pages",
            "commit": commit,
            "path": GIT_READ_FILE_PATH,
            "byte_offset": offset,
            "byte_count": 4,
        })
    };
    let Some((outcome, first)) = git_read_file_execute(&workspace, arguments(0)) else {
        return;
    };
    assert_eq!(outcome, EffectOutcome::Applied);
    let ToolResultContent::Text(first) = first else {
        panic!("a historical byte page returns text");
    };
    let (first_body, first_next) =
        git_read_file_page(&first, &commit, GIT_READ_FILE_PATH, historical, 0);
    assert_eq!(first_body, "AB");
    fs::write(root.join(GIT_READ_FILE_PATH), "NEW INDEX BAIT\n").unwrap();
    git_diff_git(
        &root,
        &["--literal-pathspecs", "add", "--", GIT_READ_FILE_PATH],
    );
    fs::write(root.join(GIT_READ_FILE_PATH), "NEW WORKTREE BAIT\n").unwrap();
    let mut joined = first_body.to_owned();
    let mut next = first_next;
    while let Some(offset) = next {
        let (outcome, content) = git_read_file_execute(&workspace, arguments(offset)).unwrap();
        assert_eq!(outcome, EffectOutcome::Applied);
        let ToolResultContent::Text(text) = content else {
            panic!("a historical byte page returns text");
        };
        let (body, following) =
            git_read_file_page(&text, &commit, GIT_READ_FILE_PATH, historical, offset);
        assert!(body.len() <= 4);
        joined.push_str(body);
        next = following;
    }
    assert_eq!(joined, historical);

    let (outcome, eof) = git_read_file_execute(&workspace, arguments(historical.len())).unwrap();
    assert_eq!(outcome, EffectOutcome::Applied);
    let ToolResultContent::Text(eof) = eof else {
        panic!("the exact EOF offset returns a text page");
    };
    assert_eq!(
        git_read_file_page(
            &eof,
            &commit,
            GIT_READ_FILE_PATH,
            historical,
            historical.len()
        ),
        ("", None)
    );

    let (outcome, default_page) = git_read_file_execute(
        &workspace,
        json!({"schema_version":1,"commit":commit,"path":GIT_READ_FILE_PATH}),
    )
    .unwrap();
    assert_eq!(outcome, EffectOutcome::Applied);
    let ToolResultContent::Text(default_page) = default_page else {
        panic!("the default read returns text");
    };
    assert_eq!(
        git_read_file_page(&default_page, &commit, GIT_READ_FILE_PATH, historical, 0),
        (historical, None)
    );

    for (arguments, expected_error) in [
        (
            json!({"commit":"0".repeat(commit.len()),"path":GIT_READ_FILE_PATH}),
            "git_query_failed",
        ),
        (
            json!({"commit":commit,"path":"missing file:literal.txt"}),
            "not_found",
        ),
        (
            json!({"commit":commit,"path":"folder space"}),
            "not_regular_file",
        ),
        (
            json!({"commit":commit,"path":"historical-link"}),
            "not_regular_file",
        ),
        (json!({"commit":commit,"path":"binary.bin"}), "binary_file"),
        (json!({"commit":commit,"path":"non-utf8.bin"}), "non_utf8"),
        (
            json!({"commit":commit,"path":GIT_READ_FILE_PATH,"byte_offset":historical.find('🙂').unwrap()+1}),
            "invalid_byte_offset",
        ),
        (
            json!({"commit":commit,"path":GIT_READ_FILE_PATH,"byte_offset":historical.len()+1}),
            "offset_out_of_bounds",
        ),
    ] {
        let (outcome, result) = git_read_file_execute(&workspace, arguments).unwrap();
        assert_git_read_file_failed(outcome, result.as_str(), expected_error);
    }
}

#[test]
fn git_read_file_selects_the_primary_and_linked_repository_in_product() {
    let directory = TestDirectory::new("git-read-file-linked");
    let primary = directory.path().join("primary");
    let linked = directory.path().join("linked");
    let primary_text = "AB🙂尾\nPRIMARY released\n";
    let linked_text = "AB🙂尾\nLINKED released\n";
    let primary_commit = git_read_file_fixture(&primary, "PRIMARY", primary_text);
    let linked_commit = git_read_file_fixture(&linked, "LINKED", linked_text);
    assert_ne!(primary_commit, linked_commit);

    let workspace = managed_workspace(&primary, "git-read-file-product-primary");
    let Some((outcome, _)) = git_diff_execute(&workspace, json!({"staged":false})) else {
        return;
    };
    assert_eq!(outcome, EffectOutcome::Applied);

    let config = json!({
        "schema_version": 2,
        "database_path": directory.path().join("session.db"),
        "workspace_root": &primary,
        "workspace_id": "git-read-primary",
        "linked_workspace": {"workspace_id":"git-read-linked", "root": &linked},
        "session_id": "git-read-linked-session",
        "provider": {
            "kind": "custom", "api_surface": "chat_completions",
            "origin": "http://127.0.0.1:1", "base_path": "/v1",
            "destination_fingerprint": "git-read-fixture", "account_profile": null,
            "api_revision": "fixture", "model": "scripted-no-network",
            "transport_options_fingerprint": "git-read-fixture"
        },
        "builtin_policy": "read_only", "approval_policy": "auto",
        "instruction_policy": "disabled", "egress": {"expires_at_unix_ms": u64::MAX}
    })
    .to_string();
    let mut product = Product::open_or_create(
        ProductConfig::from_json(&config).unwrap(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let mut provider = scripted_tools::ScriptedProvider {
        calls: VecDeque::from([
            (
                GIT_READ_FILE_OPERATION,
                json!({"workspace_id":"git-read-primary","commit":primary_commit,"path":GIT_READ_FILE_PATH}),
            ),
            (
                GIT_READ_FILE_OPERATION,
                json!({"workspace_id":"git-read-linked","commit":linked_commit,"path":GIT_READ_FILE_PATH}),
            ),
            (
                GIT_READ_FILE_OPERATION,
                json!({"workspace_id":"git-read-primary","commit":linked_commit,"path":GIT_READ_FILE_PATH}),
            ),
            (
                GIT_READ_FILE_OPERATION,
                json!({"workspace_id":"git-read-linked","commit":primary_commit,"path":GIT_READ_FILE_PATH}),
            ),
            (
                "git.glob",
                json!({"commit":primary_commit,"pattern":"*.txt"}),
            ),
            (
                "git.glob",
                json!({"workspace_id":"git-read-linked","commit":linked_commit,"pattern":"*.txt"}),
            ),
            (
                "git.glob",
                json!({"workspace_id":"git-read-primary","commit":linked_commit,"pattern":"*.txt"}),
            ),
            (
                "git.glob",
                json!({"workspace_id":"git-read-linked","commit":primary_commit,"pattern":"*.txt"}),
            ),
        ]),
        ..Default::default()
    };
    let (runtime, _, _) = product.parts_mut();
    let (_, diagnostics) = scripted_tools::run(runtime, &mut provider);
    let outcomes = scripted_tools::outcome_texts(&provider);
    assert_eq!(outcomes.len(), 8, "{outcomes:?}\n{diagnostics}");
    for (index, commit, expected) in [
        (0, primary_commit.as_str(), primary_text),
        (1, linked_commit.as_str(), linked_text),
    ] {
        assert_eq!(
            outcomes[index].0,
            EffectOutcome::Applied,
            "{}",
            outcomes[index].1
        );
        assert_eq!(
            git_read_file_page(&outcomes[index].1, commit, GIT_READ_FILE_PATH, expected, 0),
            (expected, None)
        );
    }
    for (outcome, result) in &outcomes[2..4] {
        assert_git_read_file_failed(*outcome, result, "git_query_failed");
    }
    for (index, workspace_id, commit) in [
        (4, "git-read-primary", primary_commit.as_str()),
        (5, "git-read-linked", linked_commit.as_str()),
    ] {
        assert_eq!(
            outcomes[index].0,
            EffectOutcome::Applied,
            "{}",
            outcomes[index].1
        );
        let result: Value = serde_json::from_str(&outcomes[index].1).unwrap();
        assert_eq!(result["workspace_id"], workspace_id);
        assert_eq!(result["commit"], commit);
        assert_eq!(result["pattern"], "*.txt");
        assert_eq!(
            result["paths"],
            json!([GIT_READ_FILE_PATH, "folder space/child.txt"])
        );
        assert_eq!(result["eof"], true);
    }
    for (outcome, result) in &outcomes[6..] {
        assert_eq!(*outcome, EffectOutcome::Failed, "{result}");
    }
}

#[test]
fn git_read_file_warm_pages_keep_history_and_observe_missing_blob() {
    let directory = TestDirectory::new("git-read-file-warm-pages");
    let primary = directory.path().join("primary");
    let historical: String = (0..8192)
        .map(|line| format!("PRIMARY historical line {line:05}\n"))
        .collect();
    let primary_commit = git_read_file_fixture(&primary, "PRIMARY", &historical);
    let historical_object = format!("{primary_commit}:{GIT_READ_FILE_PATH}");
    let blob = git_diff_oid(
        &primary,
        &["--no-replace-objects", "rev-parse", &historical_object],
    );
    let deep_offset = historical.find("PRIMARY historical line 06000").unwrap();

    let workspace = managed_workspace(&primary, "git-read-file-warm-pages");
    let Some((outcome, _)) = git_diff_execute(&workspace, json!({"staged":false})) else {
        return;
    };
    assert_eq!(outcome, EffectOutcome::Applied);

    let config = json!({
        "schema_version": 2,
        "database_path": directory.path().join("session.db"),
        "workspace_root": &primary,
        "workspace_id": "git-read-warm-primary",
        "session_id": "git-read-warm-session",
        "provider": {
            "kind": "custom", "api_surface": "chat_completions",
            "origin": "http://127.0.0.1:1", "base_path": "/v1",
            "destination_fingerprint": "git-read-fixture", "account_profile": null,
            "api_revision": "fixture", "model": "scripted-no-network",
            "transport_options_fingerprint": "git-read-fixture"
        },
        "builtin_policy": "read_only", "approval_policy": "auto",
        "instruction_policy": "disabled", "egress": {"expires_at_unix_ms": u64::MAX}
    })
    .to_string();
    let mut product = Product::open_or_create(
        ProductConfig::from_json(&config).unwrap(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let mut provider = scripted_tools::ScriptedProvider::default();
    let mut read = |offset: usize| {
        provider.calls.push_back((
            GIT_READ_FILE_OPERATION,
            json!({
                "workspace_id": "git-read-warm-primary",
                "commit": primary_commit,
                "path": GIT_READ_FILE_PATH,
                "byte_offset": offset,
                "byte_count": 64,
            }),
        ));
        let (_, diagnostics) = scripted_tools::run(product.parts_mut().0, &mut provider);
        scripted_tools::outcome_texts(&provider)
            .last()
            .cloned()
            .unwrap_or_else(|| panic!("missing git.read_file outcome: {diagnostics}"))
    };
    let assert_page = |outcome: EffectOutcome, text: &str, offset: usize| {
        assert_eq!(outcome, EffectOutcome::Applied, "{text}");
        let header = text.split_once("\n\n").unwrap().0;
        assert_eq!(
            git_diff_field(header, "workspace_id"),
            "git-read-warm-primary"
        );
        assert_eq!(git_diff_field(header, "blob"), blob);
        let (body, next) = git_read_file_page(
            text,
            &primary_commit,
            GIT_READ_FILE_PATH,
            &historical,
            offset,
        );
        assert_eq!(body.len(), 64);
        assert_eq!(next, Some(offset + 64));
    };

    let (outcome, first) = read(0);
    assert_page(outcome, &first, 0);
    fs::write(primary.join(GIT_READ_FILE_PATH), "CHANGED INDEX BAIT\n").unwrap();
    git_diff_git(
        &primary,
        &["--literal-pathspecs", "add", "--", GIT_READ_FILE_PATH],
    );
    fs::write(primary.join(GIT_READ_FILE_PATH), "CHANGED WORKTREE BAIT\n").unwrap();

    let (outcome, deep) = read(deep_offset);
    assert_page(outcome, &deep, deep_offset);

    fs::remove_file(
        primary
            .join(".git/objects")
            .join(&blob[..2])
            .join(&blob[2..]),
    )
    .unwrap();

    let (outcome, missing) = read(deep_offset + 64);
    assert_git_read_file_failed(outcome, &missing, "blob_size_unavailable");
    let failure: Value = serde_json::from_str(&missing).unwrap();
    assert_eq!(failure["operation"], GIT_READ_FILE_OPERATION);
    assert_eq!(failure["workspace_id"], "git-read-warm-primary");
    assert_eq!(failure["commit"], primary_commit);
    assert_eq!(failure["path"], GIT_READ_FILE_PATH);
    assert_eq!(failure["stage"], "blob");
}

#[test]
fn git_diff_fixed_commits_ignore_git_replace_objects() {
    let directory = TestDirectory::new("git-diff-replace-objects");
    let root = directory.path();
    git_diff_git(root, &["init", "-q"]);
    fs::write(root.join("release.txt"), "base\n").unwrap();
    git_diff_git(root, &["add", "--", "release.txt"]);
    git_diff_git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "base",
        ],
    );
    let base = git_diff_oid(root, &["rev-parse", "HEAD"]);

    fs::write(root.join("release.txt"), "released\n").unwrap();
    git_diff_git(root, &["add", "--", "release.txt"]);
    git_diff_git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "release",
        ],
    );
    let release = git_diff_oid(root, &["rev-parse", "HEAD"]);

    fs::write(root.join("release.txt"), "substitute\n").unwrap();
    git_diff_git(root, &["add", "--", "release.txt"]);
    let substitute_tree = git_diff_oid(root, &["write-tree"]);
    let substitute = git_diff_commit_tree(root, &substitute_tree, &[&base], "substitute");
    git_diff_git(root, &["replace", &release, &substitute]);
    let replaced = git_diff_git(
        root,
        &["diff", "--no-color", &base, &release, "--", "release.txt"],
    );
    let original = git_diff_git(
        root,
        &[
            "--no-replace-objects",
            "diff",
            "--no-color",
            &base,
            &release,
            "--",
            "release.txt",
        ],
    );
    assert!(String::from_utf8_lossy(&replaced).contains("+substitute\n"));
    assert!(String::from_utf8_lossy(&original).contains("+released\n"));

    let workspace = managed_workspace(root, "git-diff-replace-objects");
    let Some((outcome, result)) = git_diff_execute(
        &workspace,
        json!({"schema_version":1,"staged":false,"path":"release.txt","base":base,"head":release}),
    ) else {
        return;
    };
    assert_eq!(outcome, EffectOutcome::Applied, "{result}");
    let (header, patch) = git_diff_streams(&result);
    assert_eq!(git_diff_field(header, "baseline"), base);
    assert_eq!(git_diff_field(header, "head"), release);
    assert!(patch.contains("+released\n"), "{patch}");
    assert!(!patch.contains("+substitute\n"), "{patch}");
}

#[test]
fn process_tools_default_timeout_is_canonicalized_to_the_explicit_deadline() {
    let directory = TestDirectory::new("process-timeout-default");
    let workspace = managed_workspace(directory.path(), "process-timeout-default");
    let planner = BuiltinToolPlanner::new(&workspace);

    for operation in [PROCESS_RUN_OPERATION, VERIFICATION_RUN_OPERATION] {
        let omitted = planner
            .plan_intent(
                &attempt(&format!("{operation}-omitted")),
                tool_call(&format!("{operation}-omitted")),
                operation,
                r#"{"schema_version":1,"argv":["/bin/true"]}"#,
            )
            .unwrap();
        let explicit = planner
            .plan_intent(
                &attempt(&format!("{operation}-explicit")),
                tool_call(&format!("{operation}-explicit")),
                operation,
                &json!({
                    "schema_version": 1,
                    "argv": ["/bin/true"],
                    "timeout_ms": 600_000
                })
                .to_string(),
            )
            .unwrap();

        assert_eq!(
            serde_json::from_str::<Value>(omitted.normalized_arguments()).unwrap()["timeout_ms"],
            120_000
        );
        assert_eq!(
            serde_json::from_str::<Value>(explicit.normalized_arguments()).unwrap()["timeout_ms"],
            600_000
        );
        assert_ne!(
            omitted.normalized_arguments(),
            explicit.normalized_arguments()
        );

        let too_long = planner.plan_intent(
            &attempt(&format!("{operation}-too-long")),
            tool_call(&format!("{operation}-too-long")),
            operation,
            &json!({
                "schema_version": 1,
                "argv": ["/bin/true"],
                "timeout_ms": 600_001
            })
            .to_string(),
        );
        assert!(
            too_long.is_err(),
            "timeouts above ten minutes must be rejected"
        );
    }
}

#[test]
fn process_run_rejects_absolute_cwd_with_workspace_relative_guidance() {
    let directory = TestDirectory::new("process-absolute-cwd");
    let workspace = managed_workspace(directory.path(), "process-absolute-cwd");
    let planner = BuiltinToolPlanner::new(&workspace);

    let error = planner
        .plan_intent(
            &attempt("process-absolute-cwd"),
            tool_call("process-absolute-cwd"),
            PROCESS_RUN_OPERATION,
            r#"{"schema_version":1,"argv":["python3","-m","textstats","--json","-"],"cwd":"/workspace"}"#,
        )
        .expect_err("process cwd must remain Workspace-relative");
    let BuiltinToolError::InvalidArguments(message) = error else {
        panic!("absolute process cwd must report invalid arguments")
    };
    assert_eq!(
        message,
        "process.run cwd must be a Workspace-relative directory; omit cwd or use \".\" for the Workspace root"
    );
}

#[test]
fn workspace_list_reports_a_missing_directory_as_a_failed_tool_result() {
    let directory = TestDirectory::new("workspace-list-missing");
    let workspace = managed_workspace(directory.path(), "workspace-list-missing");
    let planner = BuiltinToolPlanner::new(&workspace);

    let list = planner
        .plan_intent(
            &attempt("list-missing"),
            tool_call("list-missing"),
            WORKSPACE_LIST_OPERATION,
            r#"{"schema_version":1,"path":"null"}"#,
        )
        .unwrap();

    let list = BuiltinToolExecutor::new(&workspace)
        .execute_intent(&list)
        .unwrap();
    assert_eq!(list.outcome(), EffectOutcome::Failed);
    let ToolResultContent::Json(result) = list.result().content() else {
        panic!("workspace.list failure returns bounded JSON")
    };
    assert_eq!(
        serde_json::from_str::<Value>(result).unwrap(),
        json!({
            "schema_version": BUILTIN_TOOL_SCHEMA_VERSION,
            "path": "null",
            "workspace_id": "workspace-workspace-list-missing",
            "error": "not_found"
        })
    );
}

#[test]
fn workspace_read_reports_a_missing_file_as_a_failed_tool_result() {
    let directory = TestDirectory::new("workspace-read-missing");
    let workspace = managed_workspace(directory.path(), "workspace-read-missing");
    let planner = BuiltinToolPlanner::new(&workspace);

    let read = planner
        .plan_intent(
            &attempt("read-missing"),
            tool_call("read-missing"),
            WORKSPACE_READ_OPERATION,
            r#"{"schema_version":1,"path":"missing.txt"}"#,
        )
        .unwrap();

    let read = BuiltinToolExecutor::new(&workspace)
        .execute_intent(&read)
        .unwrap();
    assert_eq!(read.outcome(), EffectOutcome::Failed);
    let ToolResultContent::Json(result) = read.result().content() else {
        panic!("workspace.read failure returns bounded JSON")
    };
    let result: Value = serde_json::from_str(result).unwrap();
    assert_eq!(result["path"], "missing.txt");
    assert_eq!(result["error"], "not_found");
}

#[test]
fn workspace_read_reports_non_files_and_non_utf8_as_failed_tool_results() {
    let directory = TestDirectory::new("workspace-read-failures");
    fs::create_dir(directory.path().join("directory")).unwrap();
    fs::write(directory.path().join("binary.txt"), [0xff, 0xfe]).unwrap();
    let workspace = managed_workspace(directory.path(), "workspace-read-failures");
    let planner = BuiltinToolPlanner::new(&workspace);

    for (label, path, expected_error) in [
        ("read-directory", "directory", "not_regular_file"),
        ("read-binary", "binary.txt", "non_utf8"),
    ] {
        let read = planner
            .plan_intent(
                &attempt(label),
                tool_call(label),
                WORKSPACE_READ_OPERATION,
                &json!({"schema_version": 1, "path": path}).to_string(),
            )
            .unwrap();
        let read = BuiltinToolExecutor::new(&workspace)
            .execute_intent(&read)
            .unwrap();
        assert_eq!(read.outcome(), EffectOutcome::Failed);
        let ToolResultContent::Json(result) = read.result().content() else {
            panic!("workspace.read failure returns bounded JSON")
        };
        let result: Value = serde_json::from_str(result).unwrap();
        assert_eq!(result["path"], path);
        assert_eq!(result["error"], expected_error);
    }
}

#[test]
fn workspace_list_reports_a_file_and_non_utf8_entry_as_failed_tool_results() {
    let directory = TestDirectory::new("workspace-list-failures");
    fs::write(directory.path().join("file.txt"), "not a directory").unwrap();
    fs::write(
        directory.path().join(OsString::from_vec(vec![
            b'\xff', b'e', b'n', b't', b'r', b'y',
        ])),
        "binary name",
    )
    .unwrap();
    let workspace = managed_workspace(directory.path(), "workspace-list-failures");
    let planner = BuiltinToolPlanner::new(&workspace);

    let list = planner
        .plan_intent(
            &attempt("list-file"),
            tool_call("list-file"),
            WORKSPACE_LIST_OPERATION,
            r#"{"schema_version":1,"path":"file.txt"}"#,
        )
        .unwrap();
    let list = BuiltinToolExecutor::new(&workspace)
        .execute_intent(&list)
        .unwrap();
    assert_eq!(list.outcome(), EffectOutcome::Failed);
    let ToolResultContent::Json(result) = list.result().content() else {
        panic!("workspace.list failure returns bounded JSON")
    };
    let result: Value = serde_json::from_str(result).unwrap();
    assert_eq!(result["path"], "file.txt");
    assert_eq!(result["error"], "not_directory");

    let list = planner
        .plan_intent(
            &attempt("list-binary-name"),
            tool_call("list-binary-name"),
            WORKSPACE_LIST_OPERATION,
            r#"{"schema_version":1,"path":null}"#,
        )
        .unwrap();
    let list = BuiltinToolExecutor::new(&workspace)
        .execute_intent(&list)
        .unwrap();
    assert_eq!(list.outcome(), EffectOutcome::Failed);
    let ToolResultContent::Json(result) = list.result().content() else {
        panic!("workspace.list failure returns bounded JSON")
    };
    let result: Value = serde_json::from_str(result).unwrap();
    assert_eq!(result["path"], Value::Null);
    assert_eq!(result["error"], "non_utf8_entry");
}

#[test]
fn workspace_discovery_reports_non_directory_paths_without_turning_them_into_security_errors() {
    let directory = TestDirectory::new("workspace-discovery-failures");
    fs::write(directory.path().join("file.txt"), "not a directory").unwrap();
    let workspace = managed_workspace(directory.path(), "workspace-discovery-failures");
    let planner = BuiltinToolPlanner::new(&workspace);
    let executor = BuiltinToolExecutor::new(&workspace);

    for (label, operation, arguments, expected_path) in [
        (
            "glob-file-cwd",
            WORKSPACE_GLOB_OPERATION,
            r#"{"schema_version":1,"pattern":"*.rs","path":"file.txt"}"#,
            "file.txt",
        ),
        (
            "search-file-component",
            WORKSPACE_SEARCH_OPERATION,
            r#"{"schema_version":1,"pattern":"needle","path":"file.txt/child"}"#,
            "file.txt/child",
        ),
    ] {
        let intent = planner
            .plan_intent(&attempt(label), tool_call(label), operation, arguments)
            .unwrap();
        let execution = executor.execute_intent(&intent).unwrap();
        assert_eq!(execution.outcome(), EffectOutcome::Failed);
        let ToolResultContent::Json(result) = execution.result().content() else {
            panic!("workspace discovery failure returns bounded JSON")
        };
        let result: Value = serde_json::from_str(result).unwrap();
        assert_eq!(result["path"], expected_path);
        assert_eq!(result["error"], "not_directory");
    }
}

#[test]
fn process_and_verification_report_workspace_cwd_errors_before_start() {
    let directory = TestDirectory::new("workspace-process-failures");
    fs::write(directory.path().join("file.txt"), "not a directory").unwrap();
    let workspace = managed_workspace(directory.path(), "workspace-process-failures");
    let planner = BuiltinToolPlanner::new(&workspace);

    for operation in [PROCESS_RUN_OPERATION, VERIFICATION_RUN_OPERATION] {
        let intent = planner
            .plan_intent(
                &attempt(operation),
                tool_call(operation),
                operation,
                &json!({
                    "schema_version": 1,
                    "argv": ["/bin/true"],
                    "cwd": "file.txt",
                    "timeout_ms": 1000
                })
                .to_string(),
            )
            .unwrap();
        let execution = BuiltinToolExecutor::new(&workspace)
            .execute_intent(&intent)
            .unwrap();
        assert_eq!(execution.outcome(), EffectOutcome::Failed);
        let ToolResultContent::Json(result) = execution.result().content() else {
            panic!("process failure returns canonical JSON")
        };
        let result: Value = serde_json::from_str(result).unwrap();
        assert_eq!(result["termination"], "not_started");
        assert_eq!(result["exit_code"], Value::Null);
        assert!(result.get("stdout_capture_end").is_none());
        assert!(result.get("stderr_capture_end").is_none());
        assert!(result["stdout"].as_str().is_some_and(str::is_empty));
        assert!(
            result["stderr"]
                .as_str()
                .is_some_and(|stderr| { stderr.contains("Workspace process path") })
        );
        if operation == VERIFICATION_RUN_OPERATION {
            assert_eq!(result["operation"], VERIFICATION_RUN_OPERATION);
            assert_eq!(result["basis"], "preflight");
            assert_eq!(result["conclusion"], Value::Null);
        } else {
            assert!(result.get("operation").is_none());
            assert!(result.get("basis").is_none());
            assert!(result.get("conclusion").is_none());
        }
    }
}

#[test]
fn workspace_read_line_pages_report_source_byte_ranges() {
    let directory = TestDirectory::new("line-source-ranges");
    let content = "zero\r\né\n\nlast";
    fs::write(directory.path().join("lines.txt"), content).unwrap();
    fs::write(directory.path().join("empty.txt"), "").unwrap();
    fs::write(directory.path().join("trailing.txt"), "abc\n").unwrap();
    fs::write(
        directory.path().join("long-prefix.txt"),
        format!("{}\nend\n", "x".repeat(8197)),
    )
    .unwrap();
    let workspace = managed_workspace(directory.path(), "line-source-ranges");
    let planner = BuiltinToolPlanner::new(&workspace);
    let executor = BuiltinToolExecutor::new(&workspace);

    for (path, start, count, offset, returned, size, continuation, numbered) in [
        ("lines.txt", 1, 1, 0, 6, 14, "next_line: 2", "1: zero\r\n"),
        ("lines.txt", 2, 2, 6, 4, 14, "next_line: 4", "2: é\n3: \n"),
        ("lines.txt", 4, 1, 10, 4, 14, "eof: true", "4: last\n"),
        ("lines.txt", 5, 1, 14, 0, 14, "eof: true", ""),
        ("lines.txt", 20, 3, 14, 0, 14, "eof: true", ""),
        ("empty.txt", 1, 1, 0, 0, 0, "eof: true", ""),
        ("empty.txt", 9, 1, 0, 0, 0, "eof: true", ""),
        ("trailing.txt", 2, 1, 4, 0, 4, "eof: true", ""),
        (
            "long-prefix.txt",
            2,
            1,
            8198,
            4,
            8202,
            "eof: true",
            "2: end\n",
        ),
    ] {
        let arguments = json!({"path":path,"line_start":start,"line_count":count});
        let intent = planner
            .plan_intent(
                &attempt("line-range"),
                tool_call("line-range"),
                WORKSPACE_READ_OPERATION,
                &arguments.to_string(),
            )
            .unwrap();
        let page = executor.execute_intent(&intent).unwrap();
        assert_eq!(page.outcome(), EffectOutcome::Applied, "{arguments}");
        let ToolResultContent::Text(text) = page.result().content() else {
            panic!("line page returns text: {arguments}");
        };
        let (header, body) = text.split_once("\n\n").unwrap();
        assert_eq!(git_diff_field(header, "byte_offset"), offset.to_string());
        assert_eq!(
            git_diff_field(header, "returned_bytes"),
            returned.to_string()
        );
        assert_eq!(git_diff_field(header, "size_bytes"), size.to_string());
        assert!(
            header.lines().any(|line| line == continuation),
            "{arguments}"
        );
        assert_eq!(body, numbered, "{arguments}");

        let bytes = planner
            .plan_intent(
                &attempt("line-range-bytes"),
                tool_call("line-range-bytes"),
                WORKSPACE_READ_OPERATION,
                &json!({"path":path,"byte_offset":offset,"read_version":read_version(text)})
                    .to_string(),
            )
            .unwrap();
        let bytes = executor.execute_intent(&bytes).unwrap();
        assert_eq!(bytes.outcome(), EffectOutcome::Applied);
        let ToolResultContent::Text(bytes) = bytes.result().content() else {
            panic!("byte page returns text");
        };
        let (_, source) = bytes.split_once("\n\n").unwrap();
        let original = fs::read(directory.path().join(path)).unwrap();
        assert_eq!(
            &source.as_bytes()[..returned],
            &original[offset..offset + returned]
        );
    }

    let default = planner
        .plan_intent(
            &attempt("line-range-default"),
            tool_call("line-range-default"),
            WORKSPACE_READ_OPERATION,
            r#"{"path":"lines.txt"}"#,
        )
        .unwrap();
    let default = executor.execute_intent(&default).unwrap();
    let ToolResultContent::Text(text) = default.result().content() else {
        panic!("default line page returns text");
    };
    let (header, body) = text.split_once("\n\n").unwrap();
    assert_eq!(git_diff_field(header, "byte_offset"), "0");
    assert_eq!(
        git_diff_field(header, "returned_bytes"),
        content.len().to_string()
    );
    assert_eq!(
        git_diff_field(header, "size_bytes"),
        content.len().to_string()
    );
    assert_eq!(body, "1: zero\r\n2: é\n3: \n4: last\n");
}

#[test]
fn workspace_read_drops_only_an_incomplete_utf8_tail_from_a_truncated_line() {
    let directory = TestDirectory::new("utf8-boundary");
    let mut bytes = vec![b'a'];
    bytes.extend_from_slice("é".repeat(40_000).as_bytes());
    fs::write(directory.path().join("boundary.txt"), bytes).unwrap();
    let workspace = managed_workspace(directory.path(), "utf8-boundary");
    let planner = BuiltinToolPlanner::new(&workspace);
    let read = planner
        .plan_intent(
            &attempt("utf8-boundary"),
            tool_call("utf8-boundary"),
            WORKSPACE_READ_OPERATION,
            r#"{"schema_version":1,"path":"boundary.txt","line_count":1}"#,
        )
        .unwrap();

    let read = BuiltinToolExecutor::new(&workspace)
        .execute_intent(&read)
        .unwrap();
    let ToolResultContent::Text(text) = read.result().content() else {
        panic!("workspace.read returns bounded text")
    };
    assert!(text.contains("final_line_truncated: true"));
    assert!(!text.contains('�'));
    assert!(text.trim_end().ends_with('é'));
}

#[test]
fn workspace_read_long_line_reconstructs_every_byte_from_the_truncation_cursor() {
    let directory = TestDirectory::new("long-line-continuation");
    let content = format!(
        "BEGIN:{}:MIDDLE:{}:END",
        "x".repeat(65_000),
        "中文🙂".repeat(9_000)
    );
    fs::write(directory.path().join("long.txt"), &content).unwrap();
    let workspace = managed_workspace(directory.path(), "long-line-continuation");
    let planner = BuiltinToolPlanner::new(&workspace);
    let executor = BuiltinToolExecutor::new(&workspace);
    let first = planner
        .plan_intent(
            &attempt("long-line-first"),
            tool_call("long-line-first"),
            WORKSPACE_READ_OPERATION,
            r#"{"path":"long.txt","line_count":1}"#,
        )
        .unwrap();
    let first = executor.execute_intent(&first).unwrap();
    assert_eq!(first.outcome(), EffectOutcome::Applied);
    let ToolResultContent::Text(first_text) = first.result().content() else {
        panic!("the initial line window returns text");
    };
    assert!(first_text.contains("final_line_truncated: true\n"));
    assert!(!first_text.contains("\neof: true\n"));
    let version = read_version(first_text).to_owned();
    let next_byte: usize = first_text
        .lines()
        .find_map(|line| line.strip_prefix("next_byte: "))
        .expect("a truncated line identifies the next unread byte")
        .parse()
        .unwrap();
    let (_, numbered) = first_text.split_once("\n\n").unwrap();
    let initial = numbered
        .strip_prefix("1: ")
        .unwrap()
        .strip_suffix('\n')
        .unwrap();
    assert_eq!(next_byte, initial.len());
    assert_eq!(git_diff_field(first_text, "byte_offset"), "0");
    assert_eq!(
        git_diff_field(first_text, "returned_bytes"),
        next_byte.to_string()
    );
    assert_eq!(
        git_diff_field(first_text, "size_bytes"),
        content.len().to_string()
    );
    let mut reconstructed = initial.to_owned();
    let mut offset = next_byte;
    loop {
        let intent = planner
            .plan_intent(
                &attempt("long-line-page"),
                tool_call("long-line-page"),
                WORKSPACE_READ_OPERATION,
                &json!({
                    "path": "long.txt",
                    "byte_offset": offset,
                    "byte_count": 4093,
                    "read_version": version,
                })
                .to_string(),
            )
            .unwrap();
        assert_eq!(
            intent.resources(),
            ["workspace:workspace-long-line-continuation:long.txt:read"]
        );
        assert_eq!(intent.effect().recovery(), &EffectRecovery::SafeRetry);
        let page = executor.execute_intent(&intent).unwrap();
        assert_eq!(page.outcome(), EffectOutcome::Applied);
        let ToolResultContent::Text(text) = page.result().content() else {
            panic!("byte continuation returns text");
        };
        let (header, page_content) = text.split_once("\n\n").unwrap();
        assert!(header.contains(&format!("byte_offset: {offset}\n")));
        assert!(header.contains(&format!("returned_bytes: {}\n", page_content.len())));
        assert!(header.contains(&format!("size_bytes: {}\n", content.len())));
        assert_eq!(
            page_content.as_bytes(),
            &content.as_bytes()[offset..offset + page_content.len()]
        );
        reconstructed.push_str(page_content);
        offset += page_content.len();
        if header.lines().any(|line| line == "eof: true") {
            break;
        }
        assert!(
            header
                .lines()
                .any(|line| line == format!("next_byte: {offset}"))
        );
    }
    assert_eq!(offset, content.len());
    assert_eq!(reconstructed, content);
    assert!(reconstructed.contains("BEGIN:"));
    assert!(reconstructed.contains(":MIDDLE:"));
    assert!(reconstructed.ends_with(":END"));
}

#[test]
fn workspace_read_long_line_byte_window_ends_at_a_utf8_boundary() {
    let directory = TestDirectory::new("byte-window-utf8");
    fs::write(directory.path().join("utf8.txt"), "AB🙂尾").unwrap();
    let workspace = managed_workspace(directory.path(), "byte-window-utf8");
    let planner = BuiltinToolPlanner::new(&workspace);
    let intent = planner
        .plan_intent(
            &attempt("byte-window-first"),
            tool_call("byte-window-first"),
            WORKSPACE_READ_OPERATION,
            r#"{"path":"utf8.txt","byte_offset":0,"byte_count":4}"#,
        )
        .expect("the production planner accepts a byte window");
    assert_eq!(
        intent.normalized_arguments(),
        r#"{"schema_version":1,"path":"utf8.txt","workspace_id":"workspace-byte-window-utf8","byte_offset":0,"byte_count":4}"#
    );
    let page = BuiltinToolExecutor::new(&workspace)
        .execute_intent(&intent)
        .unwrap();
    assert_eq!(page.outcome(), EffectOutcome::Applied);
    let ToolResultContent::Text(text) = page.result().content() else {
        panic!("the byte window returns text");
    };
    let (header, contents) = text.split_once("\n\n").unwrap();
    assert_eq!(contents, "AB");
    assert!(header.contains("returned_bytes: 2\n"));
    assert!(header.lines().any(|line| line == "next_byte: 2"));
}

#[test]
fn workspace_read_long_line_cursor_counts_source_newlines_and_dropped_utf8_tail() {
    let directory = TestDirectory::new("long-line-source-offset");
    let workspace = managed_workspace(directory.path(), "long-line-source-offset");
    let planner = BuiltinToolPlanner::new(&workspace);
    let executor = BuiltinToolExecutor::new(&workspace);
    let prefix = "first\r\nsecond\n";
    for (start, count, earlier_selected_bytes) in [(1, 3, 12), (3, 1, 0)] {
        let retained_x = 59 * 1024 - count * 24 - earlier_selected_bytes - 1;
        let content = format!("{prefix}{}🙂-END\r\nafter", "x".repeat(retained_x));
        fs::write(directory.path().join("long.txt"), &content).unwrap();
        let first = planner
            .plan_intent(
                &attempt("long-source-first"),
                tool_call("long-source-first"),
                WORKSPACE_READ_OPERATION,
                &json!({"path":"long.txt","line_start":start,"line_count":count}).to_string(),
            )
            .unwrap();
        let first = executor.execute_intent(&first).unwrap();
        let ToolResultContent::Text(text) = first.result().content() else {
            panic!("line page returns text");
        };
        assert!(text.contains("final_line_truncated: true\n"));
        assert!(!text.contains("\nnext_line:"));
        assert!(!text.contains("\neof: true\n"));
        let expected_offset = prefix.len() + retained_x;
        let start_offset = if start == 1 { 0 } else { prefix.len() };
        assert_eq!(
            git_diff_field(text, "byte_offset"),
            start_offset.to_string()
        );
        assert_eq!(
            git_diff_field(text, "returned_bytes"),
            (expected_offset - start_offset).to_string()
        );
        assert_eq!(
            git_diff_field(text, "size_bytes"),
            content.len().to_string()
        );
        assert!(
            text.lines()
                .any(|line| line == format!("next_byte: {expected_offset}"))
        );
        let version = read_version(text);
        let next = planner
            .plan_intent(
                &attempt("long-source-next"),
                tool_call("long-source-next"),
                WORKSPACE_READ_OPERATION,
                &json!({"path":"long.txt","byte_offset":expected_offset,"read_version":version})
                    .to_string(),
            )
            .unwrap();
        let next = executor.execute_intent(&next).unwrap();
        let ToolResultContent::Text(text) = next.result().content() else {
            panic!("byte page returns text");
        };
        let (header, bytes) = text.split_once("\n\n").unwrap();
        assert_eq!(bytes.as_bytes(), &content.as_bytes()[expected_offset..]);
        assert_eq!(bytes, "🙂-END\r\nafter");
        assert!(header.lines().any(|line| line == "eof: true"));
    }
}

#[test]
fn workspace_read_byte_ranges_validate_arguments_versions_and_errors() {
    let directory = TestDirectory::new("byte-window-errors");
    fs::write(directory.path().join("valid.txt"), "A🙂尾").unwrap();
    fs::write(directory.path().join("binary.txt"), [b'a', 0xff]).unwrap();
    fs::write(directory.path().join("continuation.bin"), [0x80]).unwrap();
    fs::create_dir(directory.path().join("folder")).unwrap();
    std::os::unix::fs::symlink("valid.txt", directory.path().join("link.txt")).unwrap();
    let workspace = managed_workspace(directory.path(), "byte-window-errors");
    let planner = BuiltinToolPlanner::new(&workspace);
    let executor = BuiltinToolExecutor::new(&workspace);

    for arguments in [
        json!({"path":"valid.txt","byte_count":4}),
        json!({"path":"valid.txt","byte_offset":0,"byte_count":3}),
        json!({"path":"valid.txt","byte_offset":0,"byte_count":49153}),
        json!({"path":"valid.txt","byte_offset":0,"line_start":1}),
        json!({"path":"valid.txt","byte_offset":0,"line_count":1}),
        json!({"path":"valid.txt","byte_offset":0,"metadata_only":true}),
        json!({"path":"valid.txt","byte_offset":1}),
    ] {
        assert!(
            planner
                .plan_intent(
                    &attempt("invalid-byte-range"),
                    tool_call("invalid-byte-range"),
                    WORKSPACE_READ_OPERATION,
                    &arguments.to_string(),
                )
                .is_err(),
            "{arguments}"
        );
    }

    let run = |arguments: Value| {
        let intent = planner
            .plan_intent(
                &attempt("byte-range"),
                tool_call("byte-range"),
                WORKSPACE_READ_OPERATION,
                &arguments.to_string(),
            )
            .unwrap();
        executor.execute_intent(&intent).unwrap()
    };
    let first = run(json!({"path":"valid.txt","byte_offset":0}));
    let ToolResultContent::Text(text) = first.result().content() else {
        panic!("valid byte read returns text");
    };
    let version = read_version(text).to_owned();
    assert!(text.contains("returned_bytes: 8\n"));
    assert!(text.contains("\neof: true\n"));

    let eof = run(json!({"path":"valid.txt","byte_offset":8,"read_version":version}));
    let ToolResultContent::Text(text) = eof.result().content() else {
        panic!("exactly EOF returns an empty text page");
    };
    assert_eq!(text.split_once("\n\n").unwrap().1, "");
    assert!(text.contains("returned_bytes: 0\n"));
    assert!(text.contains("\neof: true\n"));

    for (arguments, expected) in [
        (
            json!({"path":"valid.txt","byte_offset":9,"read_version":version}),
            "offset_out_of_bounds",
        ),
        (
            json!({"path":"valid.txt","byte_offset":2,"read_version":version}),
            "invalid_byte_offset",
        ),
        (json!({"path":"binary.txt","byte_offset":0}), "non_utf8"),
        (
            json!({"path":"continuation.bin","byte_offset":0}),
            "non_utf8",
        ),
        (json!({"path":"missing.txt","byte_offset":0}), "not_found"),
        (json!({"path":"folder","byte_offset":0}), "not_regular_file"),
        (
            json!({"path":"link.txt","byte_offset":0}),
            "path_disallowed",
        ),
        (
            json!({"path":".git/config","byte_offset":0}),
            "path_disallowed",
        ),
    ] {
        let result = run(arguments);
        assert_eq!(result.outcome(), EffectOutcome::Failed);
        let ToolResultContent::Json(failure) = result.result().content() else {
            panic!("read errors return scoped JSON");
        };
        let failure: Value = serde_json::from_str(failure).unwrap();
        assert_eq!(failure["error"], expected);
    }

    fs::write(directory.path().join("valid.txt"), "new").unwrap();
    let changed = run(json!({"path":"valid.txt","byte_offset":8,"read_version":version}));
    assert_eq!(changed.outcome(), EffectOutcome::Failed);
    let ToolResultContent::Json(failure) = changed.result().content() else {
        panic!("a changed source returns scoped JSON");
    };
    let failure: Value = serde_json::from_str(failure).unwrap();
    assert_eq!(failure["error"], "version_changed");
}

#[test]
fn workspace_read_version_rejects_stale_and_missing_full_replacements() {
    let directory = TestDirectory::new("observed-read-write");
    fs::write(directory.path().join("existing.txt"), "original\n").unwrap();
    let workspace = managed_workspace(directory.path(), "observed-read-write");
    let planner = BuiltinToolPlanner::new(&workspace);
    let executor = BuiltinToolExecutor::new(&workspace);

    let read = planner
        .plan_intent(
            &attempt("observed-read-first"),
            tool_call("observed-read-first"),
            WORKSPACE_READ_OPERATION,
            r#"{"schema_version":1,"path":"existing.txt"}"#,
        )
        .unwrap();
    let read = executor.execute_intent(&read).unwrap();
    let ToolResultContent::Text(text) = read.result().content() else {
        panic!("workspace.read returns bounded text")
    };
    let observed = read_version(text).to_owned();

    fs::write(directory.path().join("existing.txt"), "user edit B\n").unwrap();
    let stale = planner
        .plan_intent(
            &attempt("observed-read-stale-write"),
            tool_call("observed-read-stale-write"),
            WORKSPACE_WRITE_OPERATION,
            &json!({
                "schema_version": 1,
                "path": "existing.txt",
                "content": "model edit C\n",
                "read_version": observed,
            })
            .to_string(),
        )
        .expect_err("a replacement based on the older read must be rejected");
    assert!(stale.to_string().contains("reread"));
    assert_eq!(
        fs::read_to_string(directory.path().join("existing.txt")).unwrap(),
        "user edit B\n"
    );

    let missing_version = planner
        .plan_intent(
            &attempt("observed-read-missing-version"),
            tool_call("observed-read-missing-version"),
            WORKSPACE_WRITE_OPERATION,
            r#"{"schema_version":1,"path":"existing.txt","content":"model edit C\n"}"#,
        )
        .expect_err("replacing an existing file requires a read version");
    assert!(missing_version.to_string().contains("read_version"));

    let create = planner
        .plan_intent(
            &attempt("observed-read-create"),
            tool_call("observed-read-create"),
            WORKSPACE_WRITE_OPERATION,
            r#"{"schema_version":1,"path":"created.txt","content":"new file\n"}"#,
        )
        .expect("new-file creation remains available without a read version");
    assert_eq!(
        create.normalized_operation(),
        MANAGED_MUTATION_OPERATION_NAME_V1
    );

    fs::write(
        directory.path().join("removed.txt"),
        "observed before removal\n",
    )
    .unwrap();
    let removed_read = planner
        .plan_intent(
            &attempt("observed-read-removed"),
            tool_call("observed-read-removed"),
            WORKSPACE_READ_OPERATION,
            r#"{"schema_version":1,"path":"removed.txt"}"#,
        )
        .unwrap();
    let removed_read = executor.execute_intent(&removed_read).unwrap();
    let ToolResultContent::Text(removed_text) = removed_read.result().content() else {
        panic!("workspace.read returns bounded text")
    };
    let removed_version = read_version(removed_text).to_owned();
    fs::remove_file(directory.path().join("removed.txt")).unwrap();
    let absent_with_version = planner
        .plan_intent(
            &attempt("observed-read-absent-with-version"),
            tool_call("observed-read-absent-with-version"),
            WORKSPACE_WRITE_OPERATION,
            &json!({
                "schema_version": 1,
                "path": "removed.txt",
                "content": "must not recreate from stale context\n",
                "read_version": removed_version,
            })
            .to_string(),
        )
        .expect_err("a deleted target must not be recreated with its old version");
    assert!(
        absent_with_version
            .to_string()
            .contains("omit read_version")
    );
}

#[test]
fn workspace_read_version_keeps_pages_on_one_observation() {
    let directory = TestDirectory::new("observed-read-pages");
    fs::write(directory.path().join("pages.txt"), "one\ntwo\nthree\n").unwrap();
    let workspace = managed_workspace(directory.path(), "observed-read-pages");
    let planner = BuiltinToolPlanner::new(&workspace);
    let executor = BuiltinToolExecutor::new(&workspace);

    let first = planner
        .plan_intent(
            &attempt("observed-page-first"),
            tool_call("observed-page-first"),
            WORKSPACE_READ_OPERATION,
            r#"{"schema_version":1,"path":"pages.txt","line_count":1}"#,
        )
        .unwrap();
    let first = executor.execute_intent(&first).unwrap();
    let ToolResultContent::Text(first_text) = first.result().content() else {
        panic!("workspace.read returns bounded text")
    };
    let first_version = read_version(first_text).to_owned();
    assert!(first_text.contains("next_line: 2"));

    let second = planner
        .plan_intent(
            &attempt("observed-page-second"),
            tool_call("observed-page-second"),
            WORKSPACE_READ_OPERATION,
            &json!({
                "schema_version": 1,
                "path": "pages.txt",
                "line_start": 2,
                "line_count": 1,
                "read_version": first_version,
            })
            .to_string(),
        )
        .unwrap();
    let second = executor.execute_intent(&second).unwrap();
    assert_eq!(second.outcome(), EffectOutcome::Applied);
    let ToolResultContent::Text(second_text) = second.result().content() else {
        panic!("workspace.read returns bounded text")
    };
    assert!(second_text.contains("2: two"));
    assert_eq!(read_version(second_text), first_version);

    fs::write(
        directory.path().join("pages.txt"),
        "one\nuser edit\nthree\n",
    )
    .unwrap();
    let stale_page = planner
        .plan_intent(
            &attempt("observed-page-stale"),
            tool_call("observed-page-stale"),
            WORKSPACE_READ_OPERATION,
            &json!({
                "schema_version": 1,
                "path": "pages.txt",
                "line_start": 2,
                "line_count": 1,
                "read_version": first_version,
            })
            .to_string(),
        )
        .unwrap();
    let stale_page = executor.execute_intent(&stale_page).unwrap();
    assert_eq!(stale_page.outcome(), EffectOutcome::Failed);
    let ToolResultContent::Json(failure) = stale_page.result().content() else {
        panic!("a stale continuation returns a bounded failure")
    };
    let failure: Value = serde_json::from_str(failure).unwrap();
    assert_eq!(failure["error"], "version_changed");

    let direct_range = planner
        .plan_intent(
            &attempt("observed-page-direct-range"),
            tool_call("observed-page-direct-range"),
            WORKSPACE_READ_OPERATION,
            r#"{"schema_version":1,"path":"pages.txt","line_start":2,"line_count":1}"#,
        )
        .unwrap();
    let direct_range = executor.execute_intent(&direct_range).unwrap();
    assert_eq!(direct_range.outcome(), EffectOutcome::Applied);
    let ToolResultContent::Text(direct_text) = direct_range.result().content() else {
        panic!("a direct range read starts a fresh observation")
    };
    assert!(direct_text.contains("2: user edit"));
    assert_ne!(read_version(direct_text), first_version);
}

#[test]
fn binary_metadata_observation_plans_delete_and_rejects_missing_or_stale_versions() {
    let directory = TestDirectory::new("binary-delete-observation");
    let file = directory.path().join("image.bin");
    fs::write(&file, [0, 0xff, 0x80, b'x']).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o751)).unwrap();
    let workspace = managed_workspace(directory.path(), "binary-delete-observation");
    let planner = BuiltinToolPlanner::new(&workspace);
    let executor = BuiltinToolExecutor::new(&workspace);

    let observed = planner
        .plan_intent(
            &attempt("binary-delete-metadata"),
            tool_call("binary-delete-metadata"),
            WORKSPACE_READ_OPERATION,
            r#"{"schema_version":1,"path":"image.bin","metadata_only":true}"#,
        )
        .unwrap();
    assert_eq!(
        observed.normalized_arguments(),
        r#"{"schema_version":1,"path":"image.bin","workspace_id":"workspace-binary-delete-observation","metadata_only":true}"#
    );
    let observed = executor.execute_intent(&observed).unwrap();
    let ToolResultContent::Text(text) = observed.result().content() else {
        panic!("metadata_only workspace.read returns bounded text metadata")
    };
    assert!(text.contains("metadata_only: true"));
    assert!(text.contains("size_bytes: 4"));
    assert!(text.contains("permissions: 0751"));
    assert!(text.contains(
        "content: not returned or UTF-8 decoded; complete bytes hashed for read_version"
    ));
    let version = read_version(text).to_owned();

    let missing_version = planner
        .plan_intent(
            &attempt("binary-delete-no-version"),
            tool_call("binary-delete-no-version"),
            WORKSPACE_DELETE_OPERATION,
            r#"{"schema_version":1,"path":"image.bin"}"#,
        )
        .expect_err("deleting an existing file requires an observed version");
    assert!(missing_version.to_string().contains("read_version"));
    assert_eq!(fs::read(&file).unwrap(), [0, 0xff, 0x80, b'x']);

    fs::write(&file, [0, 0xff, 0x80, b'y']).unwrap();
    let stale_version = planner
        .plan_intent(
            &attempt("binary-delete-stale-version"),
            tool_call("binary-delete-stale-version"),
            WORKSPACE_DELETE_OPERATION,
            &json!({
                "schema_version": 1,
                "path": "image.bin",
                "read_version": version,
            })
            .to_string(),
        )
        .expect_err("a changed source must reject the old observed version");
    assert!(stale_version.to_string().contains("reread"));
    assert_eq!(fs::read(&file).unwrap(), [0, 0xff, 0x80, b'y']);

    let stale_observation = planner
        .plan_intent(
            &attempt("binary-delete-stale-metadata"),
            tool_call("binary-delete-stale-metadata"),
            WORKSPACE_READ_OPERATION,
            &json!({
                "schema_version": 1,
                "path": "image.bin",
                "metadata_only": true,
                "read_version": read_version(text),
            })
            .to_string(),
        )
        .unwrap();
    let stale_observation = executor.execute_intent(&stale_observation).unwrap();
    assert_eq!(stale_observation.outcome(), EffectOutcome::Failed);
    let ToolResultContent::Json(failure) = stale_observation.result().content() else {
        panic!("a stale metadata observation returns a bounded failure")
    };
    assert_eq!(
        serde_json::from_str::<Value>(failure).unwrap()["error"],
        "version_changed"
    );

    let current = planner
        .plan_intent(
            &attempt("binary-delete-current-metadata"),
            tool_call("binary-delete-current-metadata"),
            WORKSPACE_READ_OPERATION,
            r#"{"schema_version":1,"path":"image.bin","metadata_only":true}"#,
        )
        .unwrap();
    let current = executor.execute_intent(&current).unwrap();
    let ToolResultContent::Text(text) = current.result().content() else {
        panic!("metadata_only workspace.read returns bounded text metadata")
    };
    let current_version = read_version(text).to_owned();
    let delete = planner
        .plan_intent(
            &attempt("binary-delete-current"),
            tool_call("binary-delete-current"),
            WORKSPACE_DELETE_OPERATION,
            &json!({
                "schema_version": 1,
                "path": "image.bin",
                "read_version": current_version,
            })
            .to_string(),
        )
        .expect("binary metadata observation authorizes one current file delete plan");
    assert_eq!(
        delete.normalized_operation(),
        MANAGED_MUTATION_OPERATION_NAME_V1
    );
    assert_eq!(
        delete.resources(),
        ["workspace:workspace-binary-delete-observation:image.bin:managed-delete"]
    );
    assert_eq!(fs::read(&file).unwrap(), [0, 0xff, 0x80, b'y']);

    fs::remove_file(&file).unwrap();
    let absent = planner
        .plan_intent(
            &attempt("binary-delete-absent"),
            tool_call("binary-delete-absent"),
            WORKSPACE_DELETE_OPERATION,
            &json!({
                "schema_version": 1,
                "path": "image.bin",
                "read_version": current_version,
            })
            .to_string(),
        )
        .expect_err("a vanished delete source is rejected during planning");
    assert!(absent.to_string().contains("absent"));
    assert!(!file.exists());
}

#[test]
fn binary_metadata_observation_plans_atomic_move_and_rejects_stale_or_occupied_paths() {
    let directory = TestDirectory::new("binary-move-observation");
    let source = directory.path().join("image.bin");
    let destination = directory.path().join("renamed.bin");
    fs::write(&source, [0, 0xff, 0x80, b'x']).unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o751)).unwrap();
    let workspace = managed_workspace(directory.path(), "binary-move-observation");
    let planner = BuiltinToolPlanner::new(&workspace);
    let executor = BuiltinToolExecutor::new(&workspace);

    let observed = planner
        .plan_intent(
            &attempt("binary-move-metadata"),
            tool_call("binary-move-metadata"),
            WORKSPACE_READ_OPERATION,
            r#"{"schema_version":1,"path":"image.bin","metadata_only":true}"#,
        )
        .unwrap();
    let observed = executor.execute_intent(&observed).unwrap();
    let ToolResultContent::Text(text) = observed.result().content() else {
        panic!("metadata_only workspace.read returns bounded text metadata")
    };
    assert!(text.contains("permissions: 0751"));
    let version = read_version(text).to_owned();

    let missing_version = planner
        .plan_intent(
            &attempt("binary-move-no-version"),
            tool_call("binary-move-no-version"),
            WORKSPACE_MOVE_OPERATION,
            r#"{"schema_version":1,"source":"image.bin","destination":"renamed.bin"}"#,
        )
        .expect_err("moving an existing file requires a source read_version");
    assert!(missing_version.to_string().contains("read_version"));

    fs::write(&destination, b"occupied").unwrap();
    let occupied = planner
        .plan_intent(
            &attempt("binary-move-occupied"),
            tool_call("binary-move-occupied"),
            WORKSPACE_MOVE_OPERATION,
            &json!({
                "schema_version": 1,
                "source": "image.bin",
                "destination": "renamed.bin",
                "read_version": version,
            })
            .to_string(),
        )
        .expect_err("Move must reject an existing destination during planning");
    assert!(occupied.to_string().contains("already exists"));
    fs::remove_file(&destination).unwrap();

    fs::write(&source, [0, 0xff, 0x80, b'y']).unwrap();
    let stale = planner
        .plan_intent(
            &attempt("binary-move-stale-version"),
            tool_call("binary-move-stale-version"),
            WORKSPACE_MOVE_OPERATION,
            &json!({
                "schema_version": 1,
                "source": "image.bin",
                "destination": "renamed.bin",
                "read_version": version,
            })
            .to_string(),
        )
        .expect_err("Move must reject a stale full-file source token");
    assert!(stale.to_string().contains("reread the source"));

    let current = planner
        .plan_intent(
            &attempt("binary-move-current-metadata"),
            tool_call("binary-move-current-metadata"),
            WORKSPACE_READ_OPERATION,
            r#"{"schema_version":1,"path":"image.bin","metadata_only":true}"#,
        )
        .unwrap();
    let current = executor.execute_intent(&current).unwrap();
    let ToolResultContent::Text(text) = current.result().content() else {
        panic!("metadata_only workspace.read returns bounded text metadata")
    };
    let current_version = read_version(text).to_owned();
    let move_intent = planner
        .plan_intent(
            &attempt("binary-move-current"),
            tool_call("binary-move-current"),
            WORKSPACE_MOVE_OPERATION,
            &json!({
                "schema_version": 1,
                "source": "image.bin",
                "destination": "renamed.bin",
                "read_version": current_version,
            })
            .to_string(),
        )
        .expect("fresh metadata read authorizes planning an atomic move");
    assert_eq!(
        move_intent.normalized_operation(),
        MANAGED_MUTATION_OPERATION_NAME_V1
    );
    assert_eq!(
        move_intent.resources(),
        [
            "workspace:workspace-binary-move-observation:image.bin:managed-move-source",
            "workspace:workspace-binary-move-observation:renamed.bin:managed-move-destination",
        ]
    );
    assert_eq!(
        move_intent.effect().recovery(),
        &EffectRecovery::ManualRecovery
    );
    assert!(matches!(
        executor.execute_intent(&move_intent),
        Err(BuiltinToolError::ManagedEffectRequiresRuntime)
    ));
    assert_eq!(fs::read(&source).unwrap(), [0, 0xff, 0x80, b'y']);
    assert!(!destination.exists());
}

#[test]
fn metadata_read_reports_the_managed_file_size_limit() {
    let directory = TestDirectory::new("metadata-too-large");
    let file = fs::File::create(directory.path().join("large.bin")).unwrap();
    file.set_len(MAX_MANAGED_BLOB_BYTES + 1).unwrap();
    let workspace = managed_workspace(directory.path(), "metadata-too-large");
    let planner = BuiltinToolPlanner::new(&workspace);
    let executor = BuiltinToolExecutor::new(&workspace);
    let intent = planner
        .plan_intent(
            &attempt("metadata-too-large"),
            tool_call("metadata-too-large"),
            WORKSPACE_READ_OPERATION,
            r#"{"schema_version":1,"path":"large.bin","metadata_only":true}"#,
        )
        .unwrap();

    let result = executor.execute_intent(&intent).unwrap();
    assert_eq!(result.outcome(), EffectOutcome::Failed);
    let ToolResultContent::Json(payload) = result.result().content() else {
        panic!("oversize metadata read returns a structured failure")
    };
    let payload: Value = serde_json::from_str(payload).unwrap();
    assert_eq!(payload["error"], "file_too_large");
}

#[test]
fn workspace_write_and_exact_patch_plan_managed_mutations() {
    let directory = TestDirectory::new("managed-edits");
    fs::write(directory.path().join("existing.txt"), "alpha\nbeta\n").unwrap();
    let workspace = managed_workspace(directory.path(), "managed-edits");
    let planner = BuiltinToolPlanner::new(&workspace);

    let write = planner
        .plan_intent(
            &attempt("write"),
            tool_call("write"),
            WORKSPACE_WRITE_OPERATION,
            r#"{"path":"created.txt","content":"created\n"}"#,
        )
        .unwrap();
    assert_eq!(
        write.normalized_operation(),
        MANAGED_MUTATION_OPERATION_NAME_V1
    );
    assert_eq!(
        write.resources(),
        ["workspace:workspace-managed-edits:created.txt:managed-write"]
    );
    assert_eq!(write.effect().recovery(), &EffectRecovery::ManualRecovery);
    assert!(
        write
            .normalized_arguments()
            .starts_with("skein-managed-mutation-intent-v1")
    );
    assert!(matches!(
        BuiltinToolExecutor::new(&workspace).execute_intent(&write),
        Err(BuiltinToolError::ManagedEffectRequiresRuntime)
    ));
    let later_write = planner
        .plan_intent(
            &attempt("later-write"),
            tool_call("write"),
            WORKSPACE_WRITE_OPERATION,
            r#"{"schema_version":1,"path":"created.txt","content":"created\n"}"#,
        )
        .unwrap();
    assert_ne!(
        write.normalized_arguments(),
        later_write.normalized_arguments()
    );

    let patch = planner
        .plan_intent(
            &attempt("patch"),
            tool_call("patch"),
            WORKSPACE_PATCH_OPERATION,
            r#"{"path":"existing.txt","edits":[{"old_text":"alpha","new_text":"gamma"},{"old_text":"beta","new_text":"delta"}]}"#,
        )
        .unwrap();
    assert_eq!(
        patch.normalized_operation(),
        MANAGED_MUTATION_OPERATION_NAME_V1
    );
    assert_eq!(
        patch.resources(),
        ["workspace:workspace-managed-edits:existing.txt:managed-write"]
    );

    fs::write(directory.path().join("ambiguous.txt"), "same same").unwrap();
    let error = planner
        .plan_intent(
            &attempt("ambiguous"),
            tool_call("ambiguous"),
            WORKSPACE_PATCH_OPERATION,
            r#"{"schema_version":1,"path":"ambiguous.txt","edits":[{"old_text":"same","new_text":"new"}]}"#,
        )
        .expect_err("ambiguous patch text must be rejected");
    let BuiltinToolError::InvalidArguments(message) = error else {
        panic!("ambiguous patch text must report invalid arguments")
    };
    assert!(message.contains("target ambiguous.txt"));
    assert!(message.contains("found multiple matches"));
    assert!(message.contains("read the current file first"));

    fs::write(
        directory.path().join("invalid-second.txt"),
        "first\nsecond\n",
    )
    .unwrap();
    let before = fs::read(directory.path().join("invalid-second.txt")).unwrap();
    let error = planner
        .plan_intent(
            &attempt("invalid-second"),
            tool_call("invalid-second"),
            WORKSPACE_PATCH_OPERATION,
            r#"{"schema_version":1,"path":"invalid-second.txt","edits":[{"old_text":"first","new_text":"FIRST"},{"old_text":"missing","new_text":"MISSING"}]}"#,
        )
        .expect_err("a later unmatched edit must reject the complete patch");
    let BuiltinToolError::InvalidArguments(message) = error else {
        panic!("an unmatched batch edit must report invalid arguments")
    };
    assert!(message.contains("edits[1]"));
    assert!(message.contains("found 0 matches"));
    assert_eq!(
        fs::read(directory.path().join("invalid-second.txt")).unwrap(),
        before
    );

    fs::write(directory.path().join("overlapping.txt"), "abcdef\n").unwrap();
    let error = planner
        .plan_intent(
            &attempt("overlapping"),
            tool_call("overlapping"),
            WORKSPACE_PATCH_OPERATION,
            r#"{"schema_version":1,"path":"overlapping.txt","edits":[{"old_text":"abc","new_text":"A"},{"old_text":"cde","new_text":"B"}]}"#,
        )
        .expect_err("overlapping original matches must be rejected");
    let BuiltinToolError::InvalidArguments(message) = error else {
        panic!("an overlapping batch edit must report invalid arguments")
    };
    assert!(message.contains("edits overlap"));
    assert_eq!(
        fs::read(directory.path().join("overlapping.txt")).unwrap(),
        b"abcdef\n"
    );

    fs::write(directory.path().join("self-overlap.txt"), "aaaa").unwrap();
    let before = fs::read(directory.path().join("self-overlap.txt")).unwrap();
    let error = planner
        .plan_intent(
            &attempt("self-overlap"),
            tool_call("self-overlap"),
            WORKSPACE_PATCH_OPERATION,
            r#"{"schema_version":1,"path":"self-overlap.txt","edits":[{"old_text":"aaa","new_text":"x"}]}"#,
        )
        .expect_err("overlapping occurrences of one old_text must not be treated as unique");
    let BuiltinToolError::InvalidArguments(message) = error else {
        panic!("self-overlapping old_text must report invalid arguments")
    };
    assert!(message.contains("multiple matches"));
    assert_eq!(
        fs::read(directory.path().join("self-overlap.txt")).unwrap(),
        before
    );
}

#[test]
fn workspace_search_is_anchored_and_git_inspection_uses_the_strong_sandbox() {
    let directory = TestDirectory::new("search-git");
    fs::create_dir(directory.path().join("src")).unwrap();
    fs::write(
        directory.path().join("src/lib.rs"),
        "pub fn answer() -> u8 { 42 }\n",
    )
    .unwrap();
    assert!(
        Command::new("/usr/bin/git")
            .args(["init", "-q"])
            .current_dir(directory.path())
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("/usr/bin/git")
            .args(["-c", "core.autocrlf=false", "add", "src/lib.rs"])
            .current_dir(directory.path())
            .status()
            .unwrap()
            .success()
    );
    let workspace = managed_workspace(directory.path(), "search-git");
    let planner = BuiltinToolPlanner::new(&workspace);
    let executor = BuiltinToolExecutor::new(&workspace);

    let search = planner
        .plan_intent(
            &attempt("search"),
            tool_call("search"),
            WORKSPACE_SEARCH_OPERATION,
            r#"{"schema_version":1,"pattern":"answer\\(\\)","path":"src"}"#,
        )
        .unwrap();
    assert_eq!(search.effect().recovery(), &EffectRecovery::SafeRetry);
    assert_eq!(
        search.resources(),
        ["workspace:workspace-search-git:src:search"]
    );
    let search = executor.execute_intent(&search).unwrap();
    assert_eq!(search.outcome(), EffectOutcome::Applied);
    assert!(search.result().content().as_str().contains("src/lib.rs"));
    assert!(search.result().content().as_str().contains("answer()"));
    let no_match = planner
        .plan_intent(
            &attempt("search-none"),
            tool_call("search-none"),
            WORKSPACE_SEARCH_OPERATION,
            r#"{"schema_version":1,"pattern":"not_present","path":"src"}"#,
        )
        .unwrap();
    let no_match = executor.execute_intent(&no_match).unwrap();
    assert_eq!(no_match.outcome(), EffectOutcome::Applied);
    let no_match = no_match.result().content().as_str();
    assert!(no_match.contains("scan_complete: true"));
    assert!(no_match.split_once("\n\nresults:\n").unwrap().1.is_empty());
    assert!(matches!(
        planner.plan_intent(
            &attempt("search-nul"),
            tool_call("search-nul"),
            WORKSPACE_SEARCH_OPERATION,
            r#"{"schema_version":1,"pattern":"\u0000","path":null}"#,
        ),
        Err(BuiltinToolError::InvalidArguments(_))
    ));

    let status = planner
        .plan_intent(
            &attempt("git-status"),
            tool_call("git-status"),
            GIT_STATUS_OPERATION,
            r#"{"schema_version":1}"#,
        )
        .unwrap();
    assert_eq!(status.effect().recovery(), &EffectRecovery::SafeRetry);
    let status = match executor.execute_intent(&status) {
        Ok(status) => status,
        Err(BuiltinToolError::Process(ProcessExecutionError::StrongSandboxUnavailable))
            if std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() =>
        {
            eprintln!("SKIP: outer host does not permit Strong Git inspection enforcement");
            return;
        }
        Err(error) => panic!("git.status failed unexpectedly: {error}"),
    };
    assert_eq!(status.outcome(), EffectOutcome::Applied);
    assert!(status.result().content().as_str().contains("A  src/lib.rs"));

    let diff = planner
        .plan_intent(
            &attempt("git-diff"),
            tool_call("git-diff"),
            GIT_DIFF_OPERATION,
            r#"{"schema_version":1,"staged":true,"path":"src/lib.rs"}"#,
        )
        .unwrap();
    assert_eq!(diff.effect().recovery(), &EffectRecovery::SafeRetry);
    let diff = executor.execute_intent(&diff).unwrap();
    assert_eq!(diff.outcome(), EffectOutcome::Applied);
    assert!(
        diff.result()
            .content()
            .as_str()
            .contains("+pub fn answer()")
    );
}

#[test]
fn workspace_search_accepts_an_explicit_regular_file_path() {
    let directory = TestDirectory::new("search-file");
    fs::write(directory.path().join(".gitignore"), b"\xff\xfe").unwrap();
    fs::write(
        directory.path().join("README.md"),
        "needle first\nneedle second\n",
    )
    .unwrap();
    let workspace = managed_workspace(directory.path(), "search-file");
    let planner = BuiltinToolPlanner::new(&workspace);
    let search = planner
        .plan_intent(
            &attempt("search-file"),
            tool_call("search-file"),
            WORKSPACE_SEARCH_OPERATION,
            r#"{"schema_version":1,"pattern":"needle","path":"README.md","include":"*.md"}"#,
        )
        .unwrap();
    let execution = BuiltinToolExecutor::new(&workspace)
        .execute_intent(&search)
        .unwrap();
    assert_eq!(execution.outcome(), EffectOutcome::Applied);
    let output = execution.result().content().as_str();
    assert!(output.contains("README.md:1:needle first"));
    assert!(output.contains("README.md:2:needle second"));
    assert!(output.contains("scan_complete: true"));
    assert!(output.contains("output_truncated: false"));
}

#[test]
fn workspace_search_cancellation_remains_cancelled_and_distinct_from_omissions() {
    let directory = TestDirectory::new("search-cancelled");
    fs::write(directory.path().join("source.rs"), "needle\n").unwrap();
    let workspace = managed_workspace(directory.path(), "search-cancelled");
    let planner = BuiltinToolPlanner::new(&workspace);
    let executor = BuiltinToolExecutor::new(&workspace);
    executor.cancellation().cancel();
    let search = planner
        .plan_intent(
            &attempt("search-cancelled"),
            tool_call("search-cancelled"),
            WORKSPACE_SEARCH_OPERATION,
            r#"{"schema_version":1,"pattern":"needle"}"#,
        )
        .unwrap();

    let result = executor.execute_intent(&search).unwrap();
    assert_eq!(result.outcome(), EffectOutcome::Cancelled);
    let output = result.result().content().as_str();
    assert!(output.contains("scan_complete: false"));
    assert!(!output.lines().any(|line| line.starts_with("omitted_line:")));
}

#[test]
fn workspace_glob_and_search_are_ignore_aware_relative_stable_and_truthfully_bounded() {
    let directory = TestDirectory::new("glob-search-bounds");
    fs::create_dir(directory.path().join("src")).unwrap();
    fs::create_dir(directory.path().join("build")).unwrap();
    fs::write(directory.path().join(".gitignore"), "build/\n").unwrap();
    fs::write(directory.path().join("src/a.rs"), "").unwrap();
    fs::write(directory.path().join("src/match.rs"), "visible-needle\n").unwrap();
    fs::write(directory.path().join("src/match.txt"), "visible-needle\n").unwrap();
    fs::write(directory.path().join("src/z.rs"), "").unwrap();
    fs::write(
        directory.path().join("build/generated.rs"),
        "visible-needle\noverflow-needle-ignored\n",
    )
    .unwrap();
    for index in 0..240 {
        fs::write(
            directory.path().join(format!(
                "src/bulk-{index:03}-abcdefghijklmnopqrstuvwxyz0123456789.rs"
            )),
            "",
        )
        .unwrap();
    }
    let large_search_output = (0..900)
        .map(|index| format!("overflow-needle-{index:04}\n"))
        .collect::<String>();
    fs::write(directory.path().join("src/large.rs"), large_search_output).unwrap();

    assert!(
        Command::new("/usr/bin/git")
            .args(["init", "-q"])
            .current_dir(directory.path())
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("/usr/bin/git")
            .args([
                "-c",
                "core.autocrlf=false",
                "add",
                ".gitignore",
                "src/match.rs",
            ])
            .current_dir(directory.path())
            .status()
            .unwrap()
            .success()
    );

    let workspace = managed_workspace(directory.path(), "glob-search-bounds");
    let planner = BuiltinToolPlanner::new(&workspace);
    let executor = BuiltinToolExecutor::new(&workspace);
    let glob = planner
        .plan_intent(
            &attempt("glob-bounded"),
            tool_call("glob-bounded"),
            WORKSPACE_GLOB_OPERATION,
            r#"{"schema_version":1,"pattern":"*.rs"}"#,
        )
        .unwrap();
    assert_eq!(
        glob.resources(),
        ["workspace:workspace-glob-search-bounds:.:glob"]
    );
    assert_eq!(glob.effect().recovery(), &EffectRecovery::SafeRetry);
    let glob_execution = executor.execute_intent(&glob).unwrap();
    assert_eq!(glob_execution.outcome(), EffectOutcome::Applied);
    let glob_output = glob_execution.result().content().as_str();
    assert!(glob_output.contains("output_truncated: true"));
    assert!(glob_output.contains("scan_complete: true"));
    assert!(!glob_output.contains("exit_code:"));
    assert!(glob_output.contains("narrowing_hint: set path or use a narrower glob pattern"));
    assert!(!glob_output.contains("build/generated.rs"));
    let glob_stdout = glob_output.split_once("\n\nresults:\n").unwrap().1;
    assert!(
        glob_stdout
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with("... "))
            .all(|line| line.starts_with("src/") && line.ends_with(".rs")),
        "truncation must not expose partial or non-Workspace-relative path lines"
    );
    assert!(
        glob_output.find("src/a.rs").unwrap()
            < glob_output
                .find("src/bulk-000-abcdefghijklmnopqrstuvwxyz0123456789.rs")
                .unwrap()
    );
    let repeated_glob = executor.execute_intent(&glob).unwrap();
    assert_eq!(
        glob_output,
        repeated_glob.result().content().as_str(),
        "the bounded head/tail selection and ordering remain deterministic"
    );

    let included_search = planner
        .plan_intent(
            &attempt("search-include"),
            tool_call("search-include"),
            WORKSPACE_SEARCH_OPERATION,
            r#"{"schema_version":1,"pattern":"visible-needle","include":"*.rs"}"#,
        )
        .unwrap();
    assert_eq!(
        included_search.normalized_arguments(),
        r#"{"schema_version":1,"pattern":"visible-needle","path":null,"include":"*.rs","workspace_id":"workspace-glob-search-bounds"}"#
    );
    let included_search = executor.execute_intent(&included_search).unwrap();
    assert_eq!(included_search.outcome(), EffectOutcome::Applied);
    let included_output = included_search.result().content().as_str();
    assert!(included_output.contains("src/match.rs:1:visible-needle"));
    assert!(!included_output.contains("src/match.txt"));
    assert!(!included_output.contains("build/generated.rs"));
    assert!(included_output.contains("output_truncated: false"));
    assert!(!included_output.contains("narrowing_hint:"));

    let truncated_search = planner
        .plan_intent(
            &attempt("search-bounded"),
            tool_call("search-bounded"),
            WORKSPACE_SEARCH_OPERATION,
            r#"{"schema_version":1,"pattern":"overflow-needle","include":"*.rs"}"#,
        )
        .unwrap();
    let truncated_search_execution = executor.execute_intent(&truncated_search).unwrap();
    assert_eq!(truncated_search_execution.outcome(), EffectOutcome::Applied);
    let truncated_search_output = truncated_search_execution.result().content().as_str();
    assert!(truncated_search_output.contains("output_truncated: true"));
    assert!(
        truncated_search_output
            .contains("narrowing_hint: set path or use a narrower include glob or search pattern")
    );
    assert!(truncated_search_output.contains("locations_only=true"));
    assert!(truncated_search_output.contains("src/large.rs:1:overflow-needle-0000"));
    assert!(!truncated_search_output.contains("build/generated.rs"));
    let search_stdout = truncated_search_output
        .split_once("\n\nresults:\n")
        .unwrap()
        .1;
    assert!(
        search_stdout
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with("... "))
            .all(|line| {
                let mut fields = line.splitn(3, ':');
                fields.next() == Some("src/large.rs")
                    && fields
                        .next()
                        .is_some_and(|number| number.parse::<usize>().is_ok())
                    && fields.next().is_some_and(|text| {
                        text.len() == "overflow-needle-0000".len()
                            && text.starts_with("overflow-needle-")
                    })
            }),
        "truncation must retain only complete Workspace-relative search result lines"
    );
    let repeated_search = executor.execute_intent(&truncated_search).unwrap();
    assert_eq!(
        truncated_search_output,
        repeated_search.result().content().as_str(),
        "search ordering and bounded head/tail selection remain deterministic"
    );
}

#[test]
fn workspace_glob_and_search_work_without_a_git_repository() {
    let directory = TestDirectory::new("glob-search-plain");
    let outside = TestDirectory::new("glob-search-plain-outside");
    fs::create_dir_all(directory.path().join("src/nested")).unwrap();
    fs::create_dir(directory.path().join("build")).unwrap();
    fs::write(
        directory.path().join(".gitignore"),
        "build/\n*.tmp\n!src/keep.tmp\n",
    )
    .unwrap();
    fs::write(directory.path().join("src/.gitignore"), "nested/\n").unwrap();
    fs::write(directory.path().join(".hidden.rs"), "needle hidden\n").unwrap();
    fs::write(directory.path().join("src/keep.rs"), "needle kept\n").unwrap();
    fs::write(directory.path().join("odd\nname.rs"), "needle escaped\n").unwrap();
    fs::write(
        directory.path().join("binary.rs"),
        b"needle before\n\0binary\n",
    )
    .unwrap();
    fs::write(directory.path().join("src/keep.tmp"), "needle allowed\n").unwrap();
    fs::write(directory.path().join("src/ignored.tmp"), "needle ignored\n").unwrap();
    fs::write(
        directory.path().join("src/nested/ignored.rs"),
        "needle ignored\n",
    )
    .unwrap();
    fs::write(
        directory.path().join("build/generated.rs"),
        "needle ignored\n",
    )
    .unwrap();
    fs::write(
        directory.path().join(".git"),
        b"gitdir: /missing/external/repository\n",
    )
    .unwrap();
    fs::write(outside.path().join("secret.rs"), "needle outside\n").unwrap();
    std::os::unix::fs::symlink(outside.path(), directory.path().join("escape")).unwrap();

    let workspace = managed_workspace(directory.path(), "glob-search-plain");
    let planner = BuiltinToolPlanner::new(&workspace);
    let executor = BuiltinToolExecutor::new(&workspace);
    let glob = planner
        .plan_intent(
            &attempt("glob-plain"),
            tool_call("glob-plain"),
            WORKSPACE_GLOB_OPERATION,
            r#"{"schema_version":1,"pattern":"*.rs"}"#,
        )
        .unwrap();
    let glob = executor.execute_intent(&glob).unwrap();
    assert_eq!(glob.outcome(), EffectOutcome::Applied);
    let glob_output = glob.result().content().as_str();
    assert!(glob_output.contains(".hidden.rs\n"));
    assert!(glob_output.contains("src/keep.rs\n"));
    assert!(glob_output.contains("\"odd\\nname.rs\"\n"));
    assert!(!glob_output.contains("build/generated.rs"));
    assert!(!glob_output.contains("src/nested/ignored.rs"));
    assert!(!glob_output.contains("secret.rs"));

    let search = planner
        .plan_intent(
            &attempt("search-plain"),
            tool_call("search-plain"),
            WORKSPACE_SEARCH_OPERATION,
            r#"{"schema_version":1,"pattern":"needle","include":"*.rs"}"#,
        )
        .unwrap();
    let search = executor.execute_intent(&search).unwrap();
    assert_eq!(search.outcome(), EffectOutcome::Applied);
    let search_output = search.result().content().as_str();
    assert!(search_output.contains(".hidden.rs:1:needle hidden"));
    assert!(search_output.contains("src/keep.rs:1:needle kept"));
    assert!(search_output.contains("\"odd\\nname.rs\":1:needle escaped"));
    assert!(!search_output.contains("binary.rs"));
    assert!(!search_output.contains("build/generated.rs"));
    assert!(!search_output.contains("secret.rs"));
    let repeated_search = executor
        .execute_intent(
            &planner
                .plan_intent(
                    &attempt("search-plain-repeat"),
                    tool_call("search-plain-repeat"),
                    WORKSPACE_SEARCH_OPERATION,
                    r#"{"schema_version":1,"pattern":"needle","include":"*.rs"}"#,
                )
                .unwrap(),
        )
        .unwrap();
    assert_eq!(
        search_output,
        repeated_search.result().content().as_str(),
        "plain-directory discovery remains stable across runs"
    );
}

#[test]
fn workspace_search_locations_only_returns_long_line_location() {
    const FILE: &str = "archive/unindexed/invoice.txt";
    const NEEDLE: &str = "refund_total_cents=19317";
    const MIDDLE: &str = "invoice_id=ORD-A03-491;refund_total_cents=19317;status=settled";
    let directory = TestDirectory::new("search-long-line-locations");
    fs::create_dir_all(directory.path().join("archive/unindexed")).unwrap();
    let prefix = "x".repeat(8192);
    let suffix = "y".repeat(8192 - MIDDLE.len());
    let contents = format!("other row\n{prefix}{MIDDLE}{suffix}\nend row\n");
    fs::write(directory.path().join(FILE), contents).unwrap();
    let workspace = managed_workspace(directory.path(), "search-long-line-locations");
    let planner = BuiltinToolPlanner::new(&workspace);
    let executor = BuiltinToolExecutor::new(&workspace);
    let plan = |label: &str, arguments: &Value| {
        planner
            .plan_intent(
                &attempt(label),
                tool_call(label),
                WORKSPACE_SEARCH_OPERATION,
                &arguments.to_string(),
            )
            .unwrap()
    };
    let mut arguments = json!({"path":"archive", "pattern":NEEDLE});
    let default = plan("long-search-default", &arguments);
    arguments["locations_only"] = json!(false);
    assert_eq!(
        default.normalized_arguments(),
        plan("long-search-false", &arguments).normalized_arguments()
    );
    let original = executor.execute_intent(&default).unwrap();
    assert_eq!(original.outcome(), EffectOutcome::Applied);
    let original = original.result().content().as_str();
    assert!(original.contains("scan_complete: true\n"));
    assert!(original.contains("output_truncated: true\n"));
    assert!(original.contains("locations_only=true"));

    arguments["locations_only"] = json!(true);
    let locations = executor
        .execute_intent(&plan("long-search-locations", &arguments))
        .unwrap();
    assert_eq!(locations.outcome(), EffectOutcome::Applied);
    let output = locations.result().content().as_str();
    assert!(output.contains("scan_complete: true\n"));
    assert!(output.contains("output_truncated: false\n"));
    assert_eq!(
        output.split_once("\n\nresults:\n").unwrap().1,
        format!("{FILE}:2\n")
    );
    assert!(!output.contains(MIDDLE));
}

#[test]
fn workspace_search_continues_after_an_overlong_line() {
    let directory = TestDirectory::new("search-after-overlong-line");
    let contents = format!(
        "needle before\n{}middle needle{}\nneedle after\n",
        "x".repeat(32 * 1024),
        "x".repeat(32 * 1024)
    );
    fs::write(directory.path().join("source.rs"), contents).unwrap();
    let workspace = managed_workspace(directory.path(), "search-after-overlong-line");
    let planner = BuiltinToolPlanner::new(&workspace);
    let search = planner
        .plan_intent(
            &attempt("search-after-overlong-line"),
            tool_call("search-after-overlong-line"),
            WORKSPACE_SEARCH_OPERATION,
            r#"{"schema_version":1,"pattern":"needl[eE]"}"#,
        )
        .unwrap();
    let result = BuiltinToolExecutor::new(&workspace)
        .execute_intent(&search)
        .unwrap();
    assert_eq!(result.outcome(), EffectOutcome::Applied);
    let text = result.result().content().as_str();
    assert!(text.contains("scan_complete: false"));
    assert!(text.contains("source.rs:1:needle before"));
    assert!(text.contains("source.rs:3:needle after"));
    assert!(!text.contains("source.rs:2:"));
    assert!(!text.contains("middle needle"));
}

#[test]
fn workspace_search_skips_overlong_lines_and_preserves_results_and_bounded_omissions() {
    let directory = TestDirectory::new("search-line-bound");
    fs::write(directory.path().join("a-before.rs"), "needle before\n").unwrap();
    let overlong_files = 10;
    for index in 0..overlong_files {
        let mut contents = b"needle before long line\n".to_vec();
        contents.extend_from_slice(&vec![b'x'; 64 * 1024]);
        contents.extend_from_slice(b"needle in first long line\nneedle between long lines\n");
        contents.extend_from_slice(&vec![b'y'; 64 * 1024]);
        contents.extend_from_slice(b"needle in second long line\nneedle after long line\n");
        fs::write(
            directory.path().join(format!("m-minified-{index:02}.js")),
            contents,
        )
        .unwrap();
    }
    fs::write(directory.path().join("z-after.rs"), "needle after files\n").unwrap();
    let workspace = managed_workspace(directory.path(), "search-line-bound");
    let planner = BuiltinToolPlanner::new(&workspace);
    let search = planner
        .plan_intent(
            &attempt("search-line-bound"),
            tool_call("search-line-bound"),
            WORKSPACE_SEARCH_OPERATION,
            r#"{"schema_version":1,"pattern":"needl[eE]"}"#,
        )
        .unwrap();
    let result = BuiltinToolExecutor::new(&workspace)
        .execute_intent(&search)
        .unwrap();
    assert_eq!(result.outcome(), EffectOutcome::Applied);
    let text = result.result().content().as_str();
    let (header, results) = text.split_once("\n\nresults:\n").unwrap();
    assert!(header.lines().any(|line| line == "scan_complete: false"));
    assert!(
        header
            .lines()
            .any(|line| line == "overlong_lines_skipped: 20")
    );
    assert!(
        header
            .lines()
            .any(|line| line == "overlong_line_files_affected: 10")
    );
    assert!(
        header
            .lines()
            .any(|line| line == "maximum_line_bytes: 65536")
    );
    assert!(
        header
            .lines()
            .any(|line| line == "omitted_lines_unlisted: 12")
    );
    let omitted_lines: Vec<_> = header
        .lines()
        .filter(|line| line.starts_with("omitted_line: "))
        .collect();
    assert_eq!(omitted_lines.len(), 8);
    assert!(omitted_lines.contains(&"omitted_line: m-minified-00.js:2"));
    assert!(omitted_lines.contains(&"omitted_line: m-minified-00.js:4"));
    assert!(omitted_lines.contains(&"omitted_line: m-minified-03.js:4"));
    assert!(!omitted_lines.contains(&"omitted_line: m-minified-04.js:2"));
    assert!(header.lines().any(|line| line == "output_truncated: false"));
    assert!(results.contains("a-before.rs:1:needle before"));
    for index in 0..overlong_files {
        assert!(results.contains(&format!(
            "m-minified-{index:02}.js:1:needle before long line"
        )));
        assert!(results.contains(&format!(
            "m-minified-{index:02}.js:3:needle between long lines"
        )));
        assert!(results.contains(&format!(
            "m-minified-{index:02}.js:5:needle after long line"
        )));
    }
    assert!(results.contains("z-after.rs:1:needle after files"));
    assert!(!results.contains("needle in first long line"));
    assert!(!results.contains("needle in second long line"));
    assert_eq!(results.lines().count(), 32);
    assert!(
        text.len() < 10 * 1024,
        "the result and omission summary must remain bounded"
    );
}

#[test]
fn workspace_search_bounds_omission_samples_by_bytes() {
    let directory = TestDirectory::new("search-omission-bytes");
    let long_directory = format!("{}/{}", "a".repeat(200), "b".repeat(200));
    let nested = directory.path().join(&long_directory);
    fs::create_dir_all(&nested).unwrap();
    let mut contents = b"needle before\n".to_vec();
    contents.extend_from_slice(&vec![b'x'; 64 * 1024 + 1]);
    contents.extend_from_slice(b"\nneedle between\n");
    contents.extend_from_slice(&vec![b'y'; 64 * 1024 + 1]);
    contents.extend_from_slice(b"\nneedle after\n");
    for index in 0..3 {
        fs::write(nested.join(format!("file-{index:02}.rs")), &contents).unwrap();
    }

    let workspace = managed_workspace(directory.path(), "search-omission-bytes");
    let planner = BuiltinToolPlanner::new(&workspace);
    let search = planner
        .plan_intent(
            &attempt("search-omission-bytes"),
            tool_call("search-omission-bytes"),
            WORKSPACE_SEARCH_OPERATION,
            r#"{"schema_version":1,"pattern":"needl[eE]"}"#,
        )
        .unwrap();
    let result = BuiltinToolExecutor::new(&workspace)
        .execute_intent(&search)
        .unwrap();
    assert_eq!(result.outcome(), EffectOutcome::Applied);
    let text = result.result().content().as_str();
    let (header, results) = text.split_once("\n\nresults:\n").unwrap();
    assert!(header.lines().any(|line| line == "scan_complete: false"));
    assert!(
        header
            .lines()
            .any(|line| line == "overlong_lines_skipped: 6")
    );
    assert!(
        header
            .lines()
            .any(|line| line == "overlong_line_files_affected: 3")
    );
    assert!(
        header
            .lines()
            .any(|line| line == "omitted_lines_unlisted: 2")
    );
    let omitted_lines: Vec<_> = header
        .lines()
        .filter(|line| line.starts_with("omitted_line: "))
        .collect();
    assert_eq!(omitted_lines.len(), 4);
    assert_eq!(
        omitted_lines[0],
        format!("omitted_line: {long_directory}/file-00.rs:2")
    );
    assert_eq!(
        omitted_lines[3],
        format!("omitted_line: {long_directory}/file-01.rs:4")
    );
    let sample_bytes: usize = omitted_lines.iter().map(|line| line.len() + 1).sum();
    let next_sample = format!("omitted_line: {long_directory}/file-02.rs:2\n");
    assert!(sample_bytes <= 2 * 1024);
    assert!(sample_bytes + next_sample.len() > 2 * 1024);
    assert!(header.lines().any(|line| line == "output_truncated: false"));
    assert!(results.contains(&format!("{long_directory}/file-02.rs:5:needle after")));
}

#[test]
fn workspace_search_counts_line_bytes_without_lf_and_handles_eof() {
    const LINE_LIMIT: usize = 64 * 1024;
    let directory = TestDirectory::new("search-line-edges");

    let mut exact = b"needle exact".to_vec();
    exact.resize(LINE_LIMIT, b'x');
    exact.extend_from_slice(b"\nneedle after exact");
    fs::write(directory.path().join("exact.txt"), exact).unwrap();

    let mut over = b"needle before\nneedle ".to_vec();
    over.extend_from_slice(&vec![b'x'; LINE_LIMIT + 1 - b"needle ".len()]);
    over.extend_from_slice(b"\nneedle after");
    fs::write(directory.path().join("over.txt"), over).unwrap();

    let mut over_eof = b"needle before EOF\nneedle ".to_vec();
    over_eof.extend_from_slice(&vec![b'x'; LINE_LIMIT + 1 - b"needle ".len()]);
    fs::write(directory.path().join("over-eof.txt"), over_eof).unwrap();

    let workspace = managed_workspace(directory.path(), "search-line-edges");
    let planner = BuiltinToolPlanner::new(&workspace);
    let executor = BuiltinToolExecutor::new(&workspace);
    let search = |label: &str, path: &str| {
        let intent = planner
            .plan_intent(
                &attempt(label),
                tool_call(label),
                WORKSPACE_SEARCH_OPERATION,
                &json!({"schema_version": 1, "pattern": "needl[eE]", "path": path}).to_string(),
            )
            .unwrap();
        executor.execute_intent(&intent).unwrap()
    };

    let exact = search("search-exact-line", "exact.txt");
    assert_eq!(exact.outcome(), EffectOutcome::Applied);
    let exact = exact.result().content().as_str();
    assert!(exact.contains("scan_complete: true"));
    assert!(exact.contains("output_truncated: true"));
    assert!(exact.contains("exact.txt:2:needle after exact"));
    assert!(!exact.contains("omitted_line:"));

    let over = search("search-over-line", "over.txt");
    assert_eq!(over.outcome(), EffectOutcome::Applied);
    let over = over.result().content().as_str();
    assert!(over.contains("scan_complete: false"));
    assert!(over.contains("overlong_lines_skipped: 1"));
    assert!(over.contains("overlong_line_files_affected: 1"));
    assert!(over.contains("omitted_line: over.txt:2"));
    assert!(over.contains("output_truncated: false"));
    assert!(over.contains("over.txt:1:needle before"));
    assert!(over.contains("over.txt:3:needle after"));
    assert!(!over.contains("over.txt:2:"));

    let over_eof = search("search-over-eof", "over-eof.txt");
    assert_eq!(over_eof.outcome(), EffectOutcome::Applied);
    let over_eof = over_eof.result().content().as_str();
    assert!(over_eof.contains("scan_complete: false"));
    assert!(over_eof.contains("overlong_lines_skipped: 1"));
    assert!(over_eof.contains("omitted_line: over-eof.txt:2"));
    assert!(over_eof.contains("output_truncated: false"));
    assert!(over_eof.contains("over-eof.txt:1:needle before EOF"));
    assert!(!over_eof.contains("over-eof.txt:2:"));
}

#[test]
fn workspace_search_stops_a_binary_file_when_nul_is_in_an_overlong_line() {
    let directory = TestDirectory::new("search-overlong-binary");
    let mut contents = b"needle before binary\n".to_vec();
    contents.extend_from_slice(&vec![b'x'; 64 * 1024 + 8 * 1024]);
    contents.push(0);
    contents.extend_from_slice(b"end of binary line\nneedle after binary\n");
    fs::write(directory.path().join("a-binary.rs"), contents).unwrap();
    fs::write(directory.path().join("z-text.rs"), "needle other file\n").unwrap();

    let workspace = managed_workspace(directory.path(), "search-overlong-binary");
    let planner = BuiltinToolPlanner::new(&workspace);
    let search = planner
        .plan_intent(
            &attempt("search-overlong-binary"),
            tool_call("search-overlong-binary"),
            WORKSPACE_SEARCH_OPERATION,
            r#"{"schema_version":1,"pattern":"needle"}"#,
        )
        .unwrap();
    let result = BuiltinToolExecutor::new(&workspace)
        .execute_intent(&search)
        .unwrap();
    assert_eq!(result.outcome(), EffectOutcome::Applied);
    let text = result.result().content().as_str();
    let (header, results) = text.split_once("\n\nresults:\n").unwrap();
    assert!(
        header
            .lines()
            .any(|line| line == "binary_files_detected: 1")
    );
    assert!(header.lines().any(|line| line == "output_truncated: false"));
    assert!(results.contains("a-binary.rs:1:needle before binary"));
    assert!(!results.contains("needle after binary"));
    assert!(results.contains("z-text.rs:1:needle other file"));
}

#[test]
fn executor_rejects_an_intent_with_resources_changed_after_planning() {
    let directory = TestDirectory::new("bait-switch");
    fs::write(directory.path().join("allowed.txt"), "allowed").unwrap();
    let workspace = managed_workspace(directory.path(), "bait-switch");
    let planner = BuiltinToolPlanner::new(&workspace);
    let planned = planner
        .plan_intent(
            &attempt("bait"),
            tool_call("bait"),
            WORKSPACE_READ_OPERATION,
            r#"{"schema_version":1,"path":"allowed.txt"}"#,
        )
        .unwrap();
    let bait = ToolIntent::new(
        planned.tool_call_id().clone(),
        planned.principal().clone(),
        planned.normalized_operation(),
        planned.normalized_arguments(),
        vec!["workspace:other.txt:read".to_owned()],
        Vec::new(),
        planned.effects().to_vec(),
    )
    .unwrap();

    assert!(matches!(
        BuiltinToolExecutor::new(&workspace).execute_intent(&bait),
        Err(BuiltinToolError::IntentMismatch)
    ));
}

#[test]
fn process_run_exposes_system_path_to_python_and_child_processes() {
    let directory = TestDirectory::new("process-path");
    let workspace = managed_workspace(directory.path(), "process-path");
    let intent = BuiltinToolPlanner::new(&workspace)
        .plan_intent(
            &attempt("process-path"),
            tool_call("process-path"),
            PROCESS_RUN_OPERATION,
            &json!({
                "schema_version": 1,
                "argv": ["python3", "-c", "import os, subprocess, sys; assert os.environ['PATH'] == '/usr/local/bin:/usr/bin:/bin'; assert sys.executable; subprocess.run([sys.executable, '-c', 'print(42)'], check=True)"],
                "timeout_ms": 2000
            }).to_string(),
        )
        .unwrap();
    let execution = match BuiltinToolExecutor::new(&workspace).execute_intent(&intent) {
        Ok(execution) => execution,
        Err(BuiltinToolError::Process(ProcessExecutionError::StrongSandboxUnavailable))
            if std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() =>
        {
            eprintln!("SKIP: outer host does not permit Strong process.run enforcement");
            return;
        }
        Err(error) => panic!("Strong process.run failed unexpectedly: {error}"),
    };
    let ToolResultContent::Json(result) = execution.result().content() else {
        panic!("process.run returns JSON")
    };
    let result: Value = serde_json::from_str(result).unwrap();
    assert_eq!(execution.outcome(), EffectOutcome::Applied, "{result}");
    assert_eq!(result["stdout"], "42\n");
}

#[test]
fn process_run_uses_the_selected_toolchain_and_binds_its_intent_resources() {
    let directory = TestDirectory::new("process-toolchain-selection");
    let workspace_root = directory.path().join("workspace");
    fs::create_dir(&workspace_root).unwrap();
    fs::set_permissions(&workspace_root, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(workspace_root.join("README.md"), "workspace read\n").unwrap();

    let first_node_root = directory.path().join("node-first");
    fs::create_dir(&first_node_root).unwrap();
    fs::set_permissions(&first_node_root, fs::Permissions::from_mode(0o700)).unwrap();
    let first_node_bin = first_node_root.join("bin");
    fs::create_dir(&first_node_bin).unwrap();
    let first_node = first_node_bin.join("node");
    fs::write(&first_node, b"#!/bin/sh\nprintf '%s\\n' \"$PATH\"\n").unwrap();
    fs::set_permissions(&first_node, fs::Permissions::from_mode(0o755)).unwrap();

    let second_node_root = directory.path().join("node-second");
    fs::create_dir(&second_node_root).unwrap();
    fs::set_permissions(&second_node_root, fs::Permissions::from_mode(0o700)).unwrap();

    let mut first_workspace = managed_workspace(&workspace_root, "process-toolchain-first");
    first_workspace
        .set_process_toolchains(
            ProcessToolchains::open(None, Some(&first_node_root), None).unwrap(),
        )
        .unwrap();
    let first_planner = BuiltinToolPlanner::new(&first_workspace);
    let first_intent = first_planner
        .plan_intent(
            &attempt("process-toolchain-first"),
            tool_call("process-toolchain-first"),
            PROCESS_RUN_OPERATION,
            &json!({
                "schema_version": 1,
                "argv": ["node", "--version"],
                "cwd": null,
                "timeout_ms": 2_000
            })
            .to_string(),
        )
        .unwrap();
    assert_eq!(
        first_intent.resources(),
        [
            "process:node",
            "workspace:workspace-process-toolchain-first:.:read-write",
            "process_cwd:workspace-process-toolchain-first:.",
            &format!(
                "toolchain:node:{}:read-only:/toolchains/node",
                first_node_root.display()
            )
        ]
    );

    let read = first_planner
        .plan_intent(
            &attempt("process-toolchain-read"),
            tool_call("process-toolchain-read"),
            WORKSPACE_READ_OPERATION,
            r#"{"schema_version":1,"path":"README.md"}"#,
        )
        .unwrap();
    assert_eq!(
        read.resources(),
        ["workspace:workspace-process-toolchain-first:README.md:read"]
    );

    let mut second_workspace = managed_workspace(&workspace_root, "process-toolchain-second");
    second_workspace
        .set_process_toolchains(
            ProcessToolchains::open(None, Some(&second_node_root), None).unwrap(),
        )
        .unwrap();
    assert!(matches!(
        BuiltinToolExecutor::new(&second_workspace).execute_intent(&first_intent),
        Err(BuiltinToolError::InvalidArguments(_))
    ));

    let execution = match BuiltinToolExecutor::new(&first_workspace).execute_intent(&first_intent) {
        Ok(execution) => execution,
        Err(BuiltinToolError::Process(ProcessExecutionError::StrongSandboxUnavailable))
            if std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() =>
        {
            eprintln!("SKIP: outer host does not permit Strong process.run enforcement");
            return;
        }
        Err(error) => panic!("Strong process.run with configured Node failed: {error}"),
    };
    assert_eq!(execution.outcome(), EffectOutcome::Applied);
    let ToolResultContent::Json(result) = execution.result().content() else {
        panic!("process.run returns JSON")
    };
    let result: Value = serde_json::from_str(result).unwrap();
    assert_eq!(
        result["stdout"],
        "/toolchains/node/bin:/usr/local/bin:/usr/bin:/bin\n"
    );
}

#[test]
fn process_run_is_strong_cancellable_and_discloses_unmanaged_mutation_coverage() {
    let directory = TestDirectory::new("process");
    let workspace = managed_workspace(directory.path(), "process");
    let planner = BuiltinToolPlanner::new(&workspace);
    let write = planner
        .plan_intent(
            &attempt("process-write"),
            tool_call("process-write"),
            PROCESS_RUN_OPERATION,
            &json!({
                "schema_version": 1,
                "argv": [
                    "/bin/sh",
                    "-c",
                    "/usr/bin/printf written > /workspace/generated.txt"
                ],
                "cwd": null,
                "timeout_ms": 2000
            })
            .to_string(),
        )
        .unwrap();
    assert_eq!(write.principal().kind(), ToolPrincipalKind::Builtin);
    assert_eq!(
        write.resources(),
        [
            "process:/bin/sh",
            "workspace:workspace-process:.:read-write",
            "process_cwd:workspace-process:."
        ]
    );
    assert!(write.egress_destinations().is_empty());
    assert_eq!(write.effect().recovery(), &EffectRecovery::ManualRecovery);

    let write = match BuiltinToolExecutor::new(&workspace).execute_intent(&write) {
        Ok(execution) => execution,
        Err(BuiltinToolError::Process(ProcessExecutionError::StrongSandboxUnavailable))
            if std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() =>
        {
            eprintln!("SKIP: outer host does not permit Strong process.run enforcement");
            return;
        }
        Err(error) => panic!("Strong process.run failed unexpectedly: {error}"),
    };
    assert_eq!(write.outcome(), EffectOutcome::Applied);
    assert_eq!(
        fs::read(directory.path().join("generated.txt")).unwrap(),
        b"written"
    );
    let ToolResultContent::Json(result) = write.result().content() else {
        panic!("process.run returns bounded JSON")
    };
    let result: Value = serde_json::from_str(result).unwrap();
    assert_eq!(result["sandbox"], "strong");
    assert!(result.get("operation").is_none());
    assert!(result.get("basis").is_none());
    assert!(result.get("conclusion").is_none());
    assert_eq!(
        result["mutation_coverage"],
        UNMANAGED_PROCESS_MUTATION_COVERAGE
    );

    let cancellable = planner
        .plan_intent(
            &attempt("process-cancel"),
            tool_call("process-cancel"),
            PROCESS_RUN_OPERATION,
            &json!({
                "schema_version": 1,
                "argv": [
                    "/bin/sh",
                    "-c",
                    "/usr/bin/printf started > /workspace/started; (/bin/sleep 0.5; /usr/bin/printf leaked > /workspace/cancel-marker) & wait"
                ],
                "cwd": null,
                "timeout_ms": 2000
            })
            .to_string(),
        )
        .unwrap();
    let executor = BuiltinToolExecutor::new(&workspace);
    let cancellation = executor.cancellation();
    let execution = thread::scope(|scope| {
        let worker = scope.spawn(|| executor.execute_intent(&cancellable));
        let deadline = Instant::now() + Duration::from_secs(1);
        while !directory.path().join("started").exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(directory.path().join("started").exists());
        cancellation.cancel();
        worker.join().unwrap().unwrap()
    });
    assert_eq!(execution.outcome(), EffectOutcome::Cancelled);
    thread::sleep(Duration::from_millis(550));
    assert!(!directory.path().join("cancel-marker").exists());

    let resumed = planner
        .plan_intent(
            &attempt("process-after-cancel"),
            tool_call("process-after-cancel"),
            PROCESS_RUN_OPERATION,
            &json!({
                "schema_version": 1,
                "argv": ["/bin/true"],
                "cwd": null,
                "timeout_ms": 2000
            })
            .to_string(),
        )
        .unwrap();
    let resumed_executor = BuiltinToolExecutor::new(&workspace);
    assert_eq!(
        resumed_executor.execute_intent(&resumed).unwrap().outcome(),
        EffectOutcome::Applied
    );
}

#[test]
fn verification_run_derives_a_self_describing_conclusion_from_process_termination() {
    let directory = TestDirectory::new("verification");
    let workspace = managed_workspace(directory.path(), "verification");
    let planner = BuiltinToolPlanner::new(&workspace);
    let verification = |label: &str, argv: Value, timeout_ms: u64| {
        planner
            .plan_intent(
                &attempt(label),
                tool_call(label),
                VERIFICATION_RUN_OPERATION,
                &json!({
                    "schema_version": 1,
                    "argv": argv,
                    "cwd": null,
                    "timeout_ms": timeout_ms
                })
                .to_string(),
            )
            .unwrap()
    };

    let passed = verification("verification-pass", json!(["/bin/true"]), 2_000);
    assert_eq!(
        passed.resources(),
        [
            "process:/bin/true",
            "workspace:workspace-verification:.:read-write",
            "process_cwd:workspace-verification:."
        ]
    );
    assert!(passed.egress_destinations().is_empty());
    assert_eq!(passed.effect().recovery(), &EffectRecovery::ManualRecovery);
    let passed = match BuiltinToolExecutor::new(&workspace).execute_intent(&passed) {
        Ok(execution) => execution,
        Err(BuiltinToolError::Process(ProcessExecutionError::StrongSandboxUnavailable))
            if std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() =>
        {
            eprintln!("SKIP: outer host does not permit Strong verification.run enforcement");
            return;
        }
        Err(error) => panic!("Strong verification.run failed unexpectedly: {error}"),
    };
    assert_eq!(passed.outcome(), EffectOutcome::Applied);
    let passed: Value = serde_json::from_str(passed.result().content().as_str()).unwrap();
    assert_eq!(passed["operation"], VERIFICATION_RUN_OPERATION);
    assert_eq!(passed["basis"], "exit_status");
    assert_eq!(passed["conclusion"], "passed");
    assert_eq!(passed["termination"], "exited");
    assert_eq!(passed["exit_code"], 0);

    let failed = verification("verification-fail", json!(["/bin/false"]), 2_000);
    let failed = BuiltinToolExecutor::new(&workspace)
        .execute_intent(&failed)
        .unwrap();
    assert_eq!(failed.outcome(), EffectOutcome::Failed);
    let failed: Value = serde_json::from_str(failed.result().content().as_str()).unwrap();
    assert_eq!(failed["conclusion"], "failed");
    assert_eq!(failed["termination"], "exited");
    assert_ne!(failed["exit_code"], 0);

    // Exercise command timeout, not a race against the sandbox's startup proof.
    let timed_out = verification("verification-timeout", json!(["/bin/sleep", "5"]), 500);
    let timed_out = BuiltinToolExecutor::new(&workspace)
        .execute_intent(&timed_out)
        .unwrap();
    assert_eq!(timed_out.outcome(), EffectOutcome::TimedOut);
    let timed_out: Value = serde_json::from_str(timed_out.result().content().as_str()).unwrap();
    assert!(timed_out["conclusion"].is_null());
    assert_eq!(timed_out["termination"], "timed_out");
    assert!(timed_out["exit_code"].is_null());
}
