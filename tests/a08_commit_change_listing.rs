use codepursuit::{ChangeFile, ChangeScope, list_workspace_changes, read_workspace_change};
use codepursuit_platform::{ManagedWorkspace, ProcessCancellation};
use codepursuit_protocol::{ReviewComparisonMode, WorkspaceId};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

struct Repository(PathBuf);

impl Repository {
    fn empty() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "codepursuit-a08-commit-changes-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn new(format: &str) -> Self {
        let repo = Self::empty();
        repo.git(&["init", "--quiet", &format!("--object-format={format}")]);
        repo
    }

    fn output(&self, arguments: &[&str]) -> Output {
        Command::new("/usr/bin/git")
            .current_dir(&self.0)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "--literal-pathspecs",
                "-c",
                "user.name=CodePursuit Tests",
                "-c",
                "user.email=tests@localhost",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.autocrlf=false",
            ])
            .args(arguments)
            .output()
            .unwrap()
    }

    fn git(&self, arguments: &[&str]) -> String {
        let output = self.output(arguments);
        assert!(
            output.status.success(),
            "git {arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn commit(&self, message: &str) -> String {
        self.git(&["add", "."]);
        self.git(&["commit", "--quiet", "-m", message]);
        self.git(&["rev-parse", "HEAD"]).trim().to_owned()
    }

    fn commit_tree(&self, tree: &str, parents: &[&str], message: &str) -> String {
        let mut arguments = vec!["commit-tree", tree];
        for parent in parents {
            arguments.extend(["-p", parent]);
        }
        arguments.extend(["-m", message]);
        self.git(&arguments).trim().to_owned()
    }

    fn write(&self, path: &str, contents: impl AsRef<[u8]>) {
        fs::write(self.0.join(path), contents).unwrap();
    }

    fn workspace(&self, id: &str) -> ManagedWorkspace {
        ManagedWorkspace::open(&self.0, WorkspaceId::new(id).unwrap()).unwrap()
    }
}

impl Drop for Repository {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn pinned_commit_listing_and_public_patches_ignore_live_state() {
    let repo = Repository::new("sha1");
    let special = ":(glob)*.txt";
    repo.write(".gitattributes", "*.txt diff=custom\n");
    repo.write(special, "old special\n");
    repo.write("other.txt", "old other\n");
    repo.write("before.txt", "renamed content\n");
    let parent = repo.commit("parent");

    repo.write(special, "committed special\n");
    repo.write("other.txt", "committed other\n");
    repo.git(&["mv", "--", "before.txt", "after.txt"]);
    let head = repo.commit("target");
    repo.git(&["tag", "-a", "review-target", "-m", "target"]);
    repo.git(&["config", "diff.renames", "true"]);
    repo.git(&["config", "diff.custom.command", "touch DRIVER_RAN"]);
    repo.git(&["config", "diff.custom.textconv", "touch CONVERTER_RAN"]);

    repo.write(".gitattributes", "*.txt -diff\n");
    repo.write(special, "staged special\n");
    repo.git(&["add", "--", ".gitattributes", special]);
    repo.write(special, "working special\n");
    repo.write("before.txt", "recreated untracked\n");
    repo.write("untracked.txt", "untracked content\n");
    let index = fs::read(repo.0.join(".git/index")).unwrap();

    let workspace = repo.workspace("commit-selected-root");
    let cancel = ProcessCancellation::default();
    let listing = list_workspace_changes(
        &workspace,
        &ChangeScope::Commit("review-target".into()),
        &cancel,
    )
    .unwrap();
    assert_eq!(listing.base_commit.as_deref(), Some(parent.as_str()));
    assert_eq!(listing.head_commit.as_deref(), Some(head.as_str()));
    assert_eq!(
        listing
            .files
            .iter()
            .map(|file| (file.path.as_str(), file.status.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (special, "M"),
            ("after.txt", "A"),
            ("before.txt", "D"),
            ("other.txt", "M"),
        ]
    );
    let json = serde_json::to_value(&listing).unwrap();
    assert_eq!(json["head_commit"], head);
    assert!(json.get("base_ref_commit").is_none());

    // Move both the selected revision and HEAD after the listing has pinned it.
    repo.git(&["update-ref", "refs/tags/review-target", &parent]);
    repo.git(&["update-ref", "HEAD", &parent]);
    let file = listing
        .files
        .iter()
        .find(|file| file.path == special)
        .unwrap();
    let patch = read_workspace_change(&workspace, &listing, file, &cancel).unwrap();
    assert!(
        patch.text.contains("-old special\n+committed special"),
        "{}",
        patch.text
    );
    assert!(!patch.text.contains("staged special"));
    assert!(!patch.text.contains("working special"));
    assert!(!patch.text.contains("committed other"));

    // ChangeFile is public: even an untracked status cannot select live data
    // when the listing represents a committed comparison.
    let forged = ChangeFile {
        path: "before.txt".into(),
        status: "??".into(),
    };
    let patch = read_workspace_change(&workspace, &listing, &forged, &cancel).unwrap();
    assert!(patch.text.contains("-renamed content"), "{}", patch.text);
    assert!(!patch.text.contains("recreated untracked"));

    let mut invalid = listing.clone();
    invalid.head_commit = Some("--".into());
    assert_eq!(
        read_workspace_change(&workspace, &invalid, &forged, &cancel)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidInput
    );

    let worktree = list_workspace_changes(&workspace, &ChangeScope::Worktree, &cancel).unwrap();
    assert!(
        serde_json::to_value(worktree)
            .unwrap()
            .get("head_commit")
            .is_none()
    );
    assert_eq!(fs::read(repo.0.join(".git/index")).unwrap(), index);
    assert!(!repo.0.join("DRIVER_RAN").exists());
    assert!(!repo.0.join("CONVERTER_RAN").exists());
}

#[test]
fn real_root_uses_empty_tree_and_committed_attributes_with_grafts_and_both_hashes() {
    for format in ["sha1", "sha256"] {
        let repo = Repository::new(format);
        repo.write(".gitattributes", "root.txt diff\nbinary.dat -diff\n");
        repo.write("root.txt", "root content\n");
        repo.write("binary.dat", "root binary attribute\n");
        repo.git(&["add", "."]);
        // The raw commit is larger than the capture limit; its parent header
        // remains available in the bounded output prefix.
        repo.write(".git/message", format!("root\n\n{}", "x".repeat(300_000)));
        repo.git(&["commit", "--quiet", "-F", ".git/message"]);
        let root = repo.git(&["rev-parse", "HEAD"]).trim().to_owned();
        assert_eq!(root.len(), if format == "sha1" { 40 } else { 64 });

        repo.write("root.txt", "later content\n");
        let later = repo.commit("later");
        repo.write(".git/info/grafts", format!("{root} {later}\n"));
        repo.write(".gitattributes", "root.txt -diff\nbinary.dat diff\n");
        repo.git(&["add", "--", ".gitattributes"]);
        repo.write("root.txt", "live content\n");
        repo.write("untracked.txt", "untracked\n");

        let workspace = repo.workspace("root-commit");
        let cancel = ProcessCancellation::default();
        let listing =
            list_workspace_changes(&workspace, &ChangeScope::Commit(root.clone()), &cancel)
                .unwrap();
        assert_eq!(listing.base_commit, None);
        assert_eq!(listing.head_commit.as_deref(), Some(root.as_str()));
        assert_eq!(
            listing
                .files
                .iter()
                .map(|f| (f.path.as_str(), f.status.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (".gitattributes", "A"),
                ("binary.dat", "A"),
                ("root.txt", "A")
            ]
        );
        let root_file = listing.files.iter().find(|f| f.path == "root.txt").unwrap();
        let patch = read_workspace_change(&workspace, &listing, root_file, &cancel).unwrap();
        assert!(patch.text.contains("+root content"), "{}", patch.text);
        assert!(!patch.text.contains("later content"));
        assert!(!patch.text.contains("live content"));
        let binary = listing
            .files
            .iter()
            .find(|f| f.path == "binary.dat")
            .unwrap();
        let patch = read_workspace_change(&workspace, &listing, binary, &cancel).unwrap();
        assert!(patch.text.contains("Binary files"), "{}", patch.text);
        assert!(!patch.text.contains("root binary attribute"));
    }
}

#[test]
fn shallow_clone_missing_parent_fails_and_present_parent_survives_shallow_and_graft() {
    let source = Repository::new("sha1");
    source.write("file.txt", "parent content\n");
    let parent = source.commit("parent");
    source.write("file.txt", "head content\n");
    let head = source.commit("head");
    let url = format!("file://{}", source.0.display());
    let clone = Repository::empty();
    clone.git(&["clone", "--quiet", "--depth=1", &url, "."]);
    assert_eq!(
        clone.git(&["rev-parse", "--is-shallow-repository"]).trim(),
        "true"
    );
    assert!(
        !clone
            .output(&["cat-file", "-e", &format!("{parent}^{{commit}}")])
            .status
            .success()
    );
    let workspace = clone.workspace("shallow-clone");
    let cancel = ProcessCancellation::default();
    let error = list_workspace_changes(&workspace, &ChangeScope::Commit("HEAD".into()), &cancel)
        .unwrap_err();
    assert!(
        error.to_string().contains("Git inspection failed"),
        "{error}"
    );

    // Fetch the missing object while keeping the target as a shallow boundary.
    clone.git(&["fetch", "--quiet", &url, &parent]);
    clone.write(".git/shallow", format!("{head}\n"));
    assert!(
        clone
            .git(&["show", "-s", "--format=%P", &head])
            .trim()
            .is_empty()
    );
    let listing =
        list_workspace_changes(&workspace, &ChangeScope::Commit(head.clone()), &cancel).unwrap();
    assert_eq!(listing.base_commit.as_deref(), Some(parent.as_str()));
    let patch = read_workspace_change(&workspace, &listing, &listing.files[0], &cancel).unwrap();
    assert!(
        patch.text.contains("-parent content\n+head content"),
        "{}",
        patch.text
    );

    fs::remove_file(clone.0.join(".git/shallow")).unwrap();
    clone.write(".git/info/grafts", format!("{head}\n"));
    assert!(
        clone
            .git(&["show", "-s", "--format=%P", &head])
            .trim()
            .is_empty()
    );
    let listing = list_workspace_changes(&workspace, &ChangeScope::Commit(head), &cancel).unwrap();
    assert_eq!(listing.base_commit.as_deref(), Some(parent.as_str()));
    assert_eq!(listing.files[0].path, "file.txt");
}

#[test]
fn merge_uses_first_parent_and_original_objects_with_replace_refs() {
    let repo = Repository::new("sha1");
    repo.write("root.txt", "root\n");
    let root = repo.commit("root");
    let branch = repo
        .git(&["symbolic-ref", "--short", "HEAD"])
        .trim()
        .to_owned();
    repo.write("first.txt", "first branch\n");
    let first = repo.commit("first parent");
    repo.git(&["checkout", "--quiet", "-b", "side", &root]);
    repo.write("side.txt", "side branch\n");
    let second = repo.commit("second parent");
    repo.git(&["checkout", "--quiet", &branch]);
    repo.git(&["merge", "--quiet", "--no-ff", "side", "-m", "merge"]);
    let head = repo.git(&["rev-parse", "HEAD"]).trim().to_owned();
    assert_eq!(
        repo.git(&["show", "-s", "--format=%P", &head]).trim(),
        format!("{first} {second}")
    );
    // Replacing the merge with the root must not affect either endpoint.
    repo.git(&["replace", &head, &root]);
    let workspace = repo.workspace("merge-root");
    let cancel = ProcessCancellation::default();
    let listing =
        list_workspace_changes(&workspace, &ChangeScope::Commit("HEAD".into()), &cancel).unwrap();
    assert_eq!(listing.head_commit.as_deref(), Some(head.as_str()));
    assert_eq!(listing.base_commit.as_deref(), Some(first.as_str()));
    assert_eq!(
        listing
            .files
            .iter()
            .map(|f| f.path.as_str())
            .collect::<Vec<_>>(),
        vec!["side.txt"]
    );
    let patch = read_workspace_change(&workspace, &listing, &listing.files[0], &cancel).unwrap();
    assert!(patch.text.contains("+side branch"), "{}", patch.text);
    assert!(!patch.text.contains("first branch"));
}

#[test]
fn linked_branch_comparisons_pin_refs_and_ignore_live_changes() {
    let primary = Repository::new("sha1");
    primary.write("primary.txt", "primary workspace\n");
    let primary_head = primary.commit("primary");
    primary.git(&["branch", "base-ref"]);
    primary.git(&["branch", "head-ref"]);

    let linked = Repository::new("sha1");
    fs::create_dir(linked.0.join("scope dir")).unwrap();
    let special = "scope dir/:(glob)*.txt";
    linked.write(".gitattributes", "*.txt diff\n");
    linked.write(special, "root\n");
    linked.write("scope dir/match.txt", "other root\n");
    let ancestor = linked.commit("root");

    linked.git(&["checkout", "--quiet", "-b", "base-ref"]);
    linked.write(special, "root\nbase only\n");
    linked.write("base-only.txt", "base file\n");
    let base = linked.commit("base");
    linked.git(&["checkout", "--quiet", "-b", "head-ref", &ancestor]);
    linked.write(special, "root\nhead only\n");
    linked.write("scope dir/match.txt", "other head\n");
    let head = linked.commit("head");

    // A replacement object would make the head look identical to the base.
    linked.git(&["replace", &head, &base]);
    linked.write(".gitattributes", "*.txt -diff\n");
    linked.write(special, "staged change\n");
    linked.git(&["add", "--", ".gitattributes", special]);
    linked.write(special, "worktree change\n");
    linked.write("untracked.txt", "untracked change\n");
    let index = fs::read(linked.0.join(".git/index")).unwrap();

    let workspace = linked.workspace("review-linked");
    let primary_workspace = primary.workspace("review-primary");
    let cancel = ProcessCancellation::default();
    let scope = |comparison| ChangeScope::Branch {
        head: "head-ref".into(),
        base: "base-ref".into(),
        comparison,
    };
    let exact =
        list_workspace_changes(&workspace, &scope(ReviewComparisonMode::Exact), &cancel).unwrap();
    let merge =
        list_workspace_changes(&workspace, &scope(ReviewComparisonMode::MergeBase), &cancel)
            .unwrap();
    assert_ne!(base, primary_head);
    assert_eq!(exact.workspace_id.as_str(), "review-linked");
    for (listing, baseline, names) in [
        (
            &exact,
            &base,
            vec!["base-only.txt", special, "scope dir/match.txt"],
        ),
        (&merge, &ancestor, vec![special, "scope dir/match.txt"]),
    ] {
        assert_eq!(listing.base_commit.as_ref(), Some(baseline));
        assert_eq!(listing.base_ref_commit.as_deref(), Some(base.as_str()));
        assert_eq!(listing.head_commit.as_deref(), Some(head.as_str()));
        assert_eq!(
            listing
                .files
                .iter()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>(),
            names
        );
    }
    assert_eq!(exact.files[0].status, "D");
    let json = serde_json::to_value(&merge).unwrap();
    assert_eq!(json["base_ref_commit"], base);
    assert_eq!(json["scope"]["branch"]["comparison"], "merge_base");

    // Moving either name after preflight cannot alter the pinned patches.
    linked.git(&["update-ref", "refs/heads/base-ref", &ancestor]);
    linked.git(&["update-ref", "refs/heads/head-ref", &ancestor]);
    // Even a public ChangeFile with an untracked status must read historical data.
    let file = ChangeFile {
        path: special.into(),
        status: "??".into(),
    };
    for (listing, is_exact) in [(&exact, true), (&merge, false)] {
        let patch = read_workspace_change(&workspace, listing, &file, &cancel).unwrap();
        assert_eq!(
            patch.text.contains("-base only"),
            is_exact,
            "{}",
            patch.text
        );
        assert!(patch.text.contains("+head only"), "{}", patch.text);
        for excluded in [
            "staged change",
            "worktree change",
            "other head",
            "untracked change",
        ] {
            assert!(!patch.text.contains(excluded), "{}", patch.text);
        }
    }
    assert_eq!(
        read_workspace_change(&primary_workspace, &exact, &file, &cancel)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidInput
    );
    assert_eq!(fs::read(linked.0.join(".git/index")).unwrap(), index);
}

#[test]
fn branch_merge_base_reports_unrelated_ambiguous_and_git_failures() {
    let repo = Repository::new("sha1");
    repo.write("story.txt", "root\n");
    let ancestor = repo.commit("root");
    let tree = repo.git(&["rev-parse", "HEAD^{tree}"]).trim().to_owned();
    let unrelated = repo.commit_tree(&tree, &[], "unrelated");
    let left = repo.commit_tree(&tree, &[&ancestor], "left");
    let right = repo.commit_tree(&tree, &[&ancestor], "right");
    let merge_left = repo.commit_tree(&tree, &[&left, &right], "merge left");
    let merge_right = repo.commit_tree(&tree, &[&right, &left], "merge right");
    let workspace = repo.workspace("branch-errors");
    let cancel = ProcessCancellation::default();
    let scope = |base: &str, head: &str, comparison| ChangeScope::Branch {
        head: head.into(),
        base: base.into(),
        comparison,
    };

    let exact = list_workspace_changes(
        &workspace,
        &scope(&ancestor, &unrelated, ReviewComparisonMode::Exact),
        &cancel,
    )
    .unwrap();
    assert!(exact.files.is_empty());

    for (base, head, expected) in [
        (ancestor.as_str(), unrelated.as_str(), "no common ancestor"),
        (
            &merge_left,
            &merge_right,
            "multiple best common ancestors (2)",
        ),
        ("missing-ref", &ancestor, "Git inspection failed"),
        (&ancestor, "missing-ref", "Git inspection failed"),
        ("--help", &ancestor, "Git inspection failed"),
    ] {
        let error = list_workspace_changes(
            &workspace,
            &scope(base, head, ReviewComparisonMode::MergeBase),
            &cancel,
        )
        .unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }

    // Both tips still resolve, but their missing parent makes Git's walk fail.
    fs::remove_file(
        repo.0
            .join(".git/objects")
            .join(&ancestor[..2])
            .join(&ancestor[2..]),
    )
    .unwrap();
    let error = list_workspace_changes(
        &workspace,
        &scope(&left, &right, ReviewComparisonMode::MergeBase),
        &cancel,
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("Git inspection failed"),
        "{error}"
    );
}
