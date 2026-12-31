use codepursuit::{ChangeScope, list_workspace_changes, read_workspace_change};
use codepursuit_platform::{ManagedWorkspace, ProcessCancellation};
use codepursuit_protocol::WorkspaceId;
use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

struct Repository(PathBuf);

impl Repository {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "codepursuit-changes-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&root).unwrap();
        let repo = Self(root);
        repo.git(&["init", "--quiet"]);
        repo
    }

    fn git(&self, arguments: &[&str]) -> String {
        let output = Command::new("/usr/bin/git")
            .current_dir(&self.0)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "--literal-pathspecs",
                "-c",
                "user.name=CodePursuit Tests",
                "-c",
                "user.email=tests@localhost",
            ])
            .args(arguments)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn workspace(&self) -> ManagedWorkspace {
        ManagedWorkspace::open(&self.0, WorkspaceId::new("changes-workspace").unwrap()).unwrap()
    }
}

impl Drop for Repository {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn real_scopes_keep_staged_worktree_and_new_files_distinct_without_writes() {
    let repo = Repository::new();
    fs::write(repo.0.join("main.rs"), "base\n").unwrap();
    fs::write(repo.0.join(".gitignore"), "ignored.txt\n").unwrap();
    repo.git(&["add", "."]);
    repo.git(&["commit", "--quiet", "-m", "fixture base"]);
    let commit = repo.git(&["rev-parse", "HEAD"]).trim().to_owned();
    fs::write(repo.0.join("main.rs"), "staged\n").unwrap();
    repo.git(&["add", "main.rs"]);
    fs::write(repo.0.join("main.rs"), "working\n").unwrap();
    fs::write(repo.0.join("new 文档.txt"), "new contents\n").unwrap();
    fs::write(repo.0.join("ignored.txt"), "not shown\n").unwrap();
    let index = fs::read(repo.0.join(".git/index")).unwrap();
    let workspace = repo.workspace();
    let cancel = ProcessCancellation::default();
    let unstaged = list_workspace_changes(&workspace, &ChangeScope::Worktree, &cancel).unwrap();
    assert_eq!(
        unstaged
            .files
            .iter()
            .map(|file| (file.path.as_str(), file.status.as_str()))
            .collect::<Vec<_>>(),
        vec![("main.rs", "M"), ("new 文档.txt", "??")]
    );
    let patch = read_workspace_change(&workspace, &unstaged, &unstaged.files[0], &cancel).unwrap();
    assert!(patch.text.contains("-staged\n+working"), "{}", patch.text);
    let new = read_workspace_change(&workspace, &unstaged, &unstaged.files[1], &cancel).unwrap();
    assert!(new.text.contains("--- /dev/null"));
    assert!(new.text.contains("+new contents"));
    let staged = list_workspace_changes(&workspace, &ChangeScope::Staged, &cancel).unwrap();
    assert_eq!(staged.files.len(), 1);
    let patch = read_workspace_change(&workspace, &staged, &staged.files[0], &cancel).unwrap();
    assert!(patch.text.contains("-base\n+staged"), "{}", patch.text);
    let base =
        list_workspace_changes(&workspace, &ChangeScope::Base("HEAD".into()), &cancel).unwrap();
    assert_eq!(base.base_commit.as_deref(), Some(commit.as_str()));
    let patch = read_workspace_change(&workspace, &base, &base.files[0], &cancel).unwrap();
    assert!(patch.text.contains("-base\n+working"), "{}", patch.text);
    assert_eq!(fs::read(repo.0.join(".git/index")).unwrap(), index);
    assert_eq!(repo.git(&["rev-parse", "HEAD"]).trim(), commit);
    assert_eq!(
        fs::read_to_string(repo.0.join("main.rs")).unwrap(),
        "working\n"
    );
}

#[test]
fn unusual_paths_are_literal_and_git_diff_drivers_are_not_executed() {
    let repo = Repository::new();
    let name = ":(glob)*.txt";
    fs::write(repo.0.join(name), "old special\n").unwrap();
    fs::write(repo.0.join("other.txt"), "other\n").unwrap();
    fs::write(repo.0.join(".gitattributes"), "*.txt diff=custom\n").unwrap();
    repo.git(&["add", "."]);
    repo.git(&["commit", "--quiet", "-m", "fixture paths"]);
    repo.git(&["config", "diff.custom.command", "touch DRIVER_RAN"]);
    repo.git(&["config", "diff.custom.textconv", "touch CONVERTER_RAN"]);
    fs::write(repo.0.join(name), "new special\n").unwrap();
    fs::write(repo.0.join("other.txt"), "other changed\n").unwrap();
    let workspace = repo.workspace();
    let cancel = ProcessCancellation::default();
    let listing = list_workspace_changes(&workspace, &ChangeScope::Worktree, &cancel).unwrap();
    let file = listing.files.iter().find(|file| file.path == name).unwrap();
    let patch = read_workspace_change(&workspace, &listing, file, &cancel).unwrap();
    assert!(patch.text.contains("+new special"));
    assert!(!patch.text.contains("other changed"));
    assert!(!repo.0.join("DRIVER_RAN").exists());
    assert!(!repo.0.join("CONVERTER_RAN").exists());
}

#[test]
fn model_git_diff_uses_the_same_literal_file_selection() {
    let repo = Repository::new();
    let name = ":(glob)*.txt";
    fs::write(repo.0.join(name), "old special\n").unwrap();
    fs::write(repo.0.join("other.txt"), "old other\n").unwrap();
    repo.git(&["add", "."]);
    repo.git(&["commit", "--quiet", "-m", "fixture paths"]);
    fs::write(repo.0.join(name), "new special\n").unwrap();
    fs::write(repo.0.join("other.txt"), "new other\n").unwrap();
    let workspace = repo.workspace();
    let intent = codepursuit::BuiltinToolPlanner::new(&workspace)
        .plan_intent(
            &codepursuit_protocol::ModelAttemptId::new("literal-attempt").unwrap(),
            codepursuit_protocol::ToolCallId::new("literal-call").unwrap(),
            codepursuit::GIT_DIFF_OPERATION,
            &serde_json::json!({"schema_version":1,"path":name,"staged":false}).to_string(),
        )
        .unwrap();
    let result = codepursuit::BuiltinToolExecutor::new(&workspace)
        .execute_intent(&intent)
        .unwrap();
    let text = result.result().content().as_str();
    assert!(text.contains("+new special"), "{text}");
    assert!(
        !text.contains("+new other"),
        "a single requested path must not act as a glob: {text}"
    );
}

#[test]
fn model_git_diff_baseline_resolves_a_commit_and_includes_staged_and_working_edits() {
    let repo = Repository::new();
    let name = ":(glob)*.txt";
    fs::write(repo.0.join(name), "old special\n").unwrap();
    fs::write(repo.0.join("other.txt"), "old other\n").unwrap();
    fs::write(repo.0.join(".gitignore"), "ignored.txt\n").unwrap();
    repo.git(&["add", "."]);
    repo.git(&["commit", "--quiet", "-m", "fixture old"]);
    let earlier = repo.git(&["rev-parse", "HEAD"]).trim().to_owned();

    fs::write(repo.0.join(name), "later special\n").unwrap();
    repo.git(&["add", "."]);
    repo.git(&["commit", "--quiet", "-m", "fixture later"]);
    let later = repo.git(&["rev-parse", "HEAD"]).trim().to_owned();

    fs::write(repo.0.join(name), "staged special\n").unwrap();
    repo.git(&["add", name]);
    fs::write(repo.0.join(name), "working special\n").unwrap();
    fs::write(repo.0.join("other.txt"), "working other\n").unwrap();
    fs::write(repo.0.join("untracked.txt"), "untracked\n").unwrap();
    let index = fs::read(repo.0.join(".git/index")).unwrap();
    let working = fs::read(repo.0.join(name)).unwrap();
    let workspace = repo.workspace();
    let intent = codepursuit::BuiltinToolPlanner::new(&workspace)
        .plan_intent(
            &codepursuit_protocol::ModelAttemptId::new("baseline-attempt").unwrap(),
            codepursuit_protocol::ToolCallId::new("baseline-call").unwrap(),
            codepursuit::GIT_DIFF_OPERATION,
            &serde_json::json!({
                "schema_version": 1,
                "staged": false,
                "path": name,
                "base": earlier,
            })
            .to_string(),
        )
        .unwrap();
    let result = codepursuit::BuiltinToolExecutor::new(&workspace)
        .execute_intent(&intent)
        .unwrap();
    assert_eq!(
        result.outcome(),
        codepursuit_protocol::EffectOutcome::Applied
    );
    let text = result.result().content().as_str();
    assert!(text.contains(&format!("baseline: {earlier}")), "{text}");
    assert!(
        text.contains("baseline_scope: resolved commit against current tracked worktree"),
        "{text}"
    );
    assert!(text.contains("-old special"), "{text}");
    assert!(text.contains("+working special"), "{text}");
    assert!(!text.contains("working other"), "{text}");
    assert!(!text.contains("untracked"), "{text}");
    assert_eq!(fs::read(repo.0.join(".git/index")).unwrap(), index);
    assert_eq!(repo.git(&["rev-parse", "HEAD"]).trim(), later);
    assert_eq!(fs::read(repo.0.join(name)).unwrap(), working);
}

#[test]
fn model_git_diff_missing_baseline_does_not_fall_back_to_worktree() {
    let repo = Repository::new();
    fs::write(repo.0.join("main.rs"), "base\n").unwrap();
    repo.git(&["add", "."]);
    repo.git(&["commit", "--quiet", "-m", "fixture base"]);
    fs::write(repo.0.join("main.rs"), "working\n").unwrap();
    let index = fs::read(repo.0.join(".git/index")).unwrap();
    let workspace = repo.workspace();
    let intent = codepursuit::BuiltinToolPlanner::new(&workspace)
        .plan_intent(
            &codepursuit_protocol::ModelAttemptId::new("missing-baseline-attempt").unwrap(),
            codepursuit_protocol::ToolCallId::new("missing-baseline-call").unwrap(),
            codepursuit::GIT_DIFF_OPERATION,
            r#"{"schema_version":1,"staged":false,"path":"main.rs","base":"missing-ref"}"#,
        )
        .unwrap();
    let result = codepursuit::BuiltinToolExecutor::new(&workspace)
        .execute_intent(&intent)
        .unwrap();
    assert_eq!(
        result.outcome(),
        codepursuit_protocol::EffectOutcome::Failed
    );
    let text = result.result().content().as_str();
    assert!(text.contains("baseline: unresolved"), "{text}");
    assert!(text.contains("baseline_resolution: failed"), "{text}");
    assert!(!text.contains("+working"), "{text}");
    assert_eq!(fs::read(repo.0.join(".git/index")).unwrap(), index);
    assert_eq!(
        fs::read_to_string(repo.0.join("main.rs")).unwrap(),
        "working\n"
    );
}

#[test]
fn empty_repository_binary_input_and_cancel_are_explicit() {
    let repo = Repository::new();
    fs::write(repo.0.join("image.bin"), b"\0binary").unwrap();
    let workspace = repo.workspace();
    let cancel = ProcessCancellation::default();
    let listing = list_workspace_changes(&workspace, &ChangeScope::Worktree, &cancel).unwrap();
    assert_eq!(listing.files[0].status, "??");
    let patch = read_workspace_change(&workspace, &listing, &listing.files[0], &cancel).unwrap();
    assert_eq!(patch.text, "Binary file; contents are not displayed");
    assert!(
        list_workspace_changes(
            &workspace,
            &ChangeScope::Base("missing-ref".into()),
            &cancel
        )
        .is_err()
    );
    cancel.cancel();
    assert!(read_workspace_change(&workspace, &listing, &listing.files[0], &cancel).is_err());
}

#[test]
fn base_review_keeps_a_removed_then_untracked_path_selectable_as_one_file() {
    let repo = Repository::new();
    fs::write(repo.0.join("recreated.txt"), "base content\n").unwrap();
    repo.git(&["add", "."]);
    repo.git(&["commit", "--quiet", "-m", "fixture base"]);
    let base = repo.git(&["rev-parse", "HEAD"]).trim().to_owned();
    repo.git(&["rm", "--quiet", "recreated.txt"]);
    repo.git(&["commit", "--quiet", "-m", "remove file"]);
    fs::write(repo.0.join("recreated.txt"), "new untracked content\n").unwrap();
    let workspace = repo.workspace();
    let cancel = ProcessCancellation::default();
    let listing = list_workspace_changes(&workspace, &ChangeScope::Base(base), &cancel).unwrap();
    assert_eq!(
        listing.files.len(),
        1,
        "--path must identify one entry for the current file"
    );
    let patch = read_workspace_change(&workspace, &listing, &listing.files[0], &cancel).unwrap();
    assert!(patch.text.contains("-base content"), "{}", patch.text);
    assert!(
        patch.text.contains("+new untracked content"),
        "{}",
        patch.text
    );
}
