use super::*;
use codepursuit_platform::{
    GitMaterializationPolicy, ProcessCancellation, ReferenceDirectory, prepare_git_workspace,
};
use std::time::Duration;

fn git(path: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("/usr/bin/git")
        .current_dir(path)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

pub(crate) fn prepare_checkout(staging: &ManagedWorkspace, files: &[(&str, &str)]) -> String {
    let source = tempfile::tempdir().unwrap();
    let path = source.path();
    git(path, &["init", "-q", "--template="]);
    for (name, contents) in files {
        fs::write(path.join(name), contents).unwrap();
    }
    git(path, &["add", "."]);
    git(path, &["commit", "-q", "-m", "base"]);
    let commit = git(path, &["rev-parse", "HEAD"]);
    let reference = ReferenceDirectory::open("coding-source", path).unwrap();
    prepare_git_workspace(
        staging,
        &reference,
        &commit,
        &GitMaterializationPolicy {
            autocrlf: "false".into(),
            eol: "lf".into(),
            safecrlf: "false".into(),
            check_roundtrip_encoding: "SHIFT-JIS".into(),
        },
        Duration::from_secs(30),
        &ProcessCancellation::default(),
    )
    .unwrap()
    .commit
}

fn assert_preserved(name: &str, contents: &str, stage_edit: bool) {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("parent.db");
    let (allocation, mut root) = super::super::tests::allocated(&database);
    root.spec.base_commit = prepare_checkout(
        &allocation.workspace,
        &[(".gitignore", "ignored.txt\n"), ("tracked.txt", "initial")],
    );
    root.setup_phase = BackgroundCodingSetupPhase::Prepared;
    let staging = allocation.workspace.root_path();
    let file = staging.join(name);
    fs::write(&file, contents).unwrap();
    if stage_edit {
        git(staging, &["add", "--", name]);
    }
    assert_publication_blocked(&database, root, staging, name, contents);
}

fn assert_publication_blocked(
    database: &Path,
    mut root: BackgroundCodingRoot,
    staging: &Path,
    name: &str,
    contents: &str,
) {
    let error = publish_coding_workspace(database, &root.spec).unwrap_err();
    assert!(
        !error.published && error.to_string().contains(name),
        "{error}"
    );
    let preview = release_preview(database, &root).unwrap().unwrap();
    assert!(preview.summary.contains(".preparing"), "{preview:?}");
    root.lifetime = BackgroundCodingRootLifetime::ReleasePending;
    assert!(remove_checked(database, &root, None).is_err());
    assert!(remove_coding_workspace(database, &root).is_err());
    assert_eq!(fs::read(staging.join(name)).unwrap(), contents.as_bytes());
}

#[test]
fn release_keeps_untracked_file_added_before_publication() {
    assert_preserved("result.txt", "keep", false);
}

#[test]
fn release_keeps_ignored_file_added_before_publication() {
    assert_preserved("ignored.txt", "keep", false);
}

#[test]
fn release_keeps_same_size_rewrite_before_publication() {
    assert_preserved("tracked.txt", "changed", false);
}

#[test]
fn release_keeps_staged_rewrite_before_publication() {
    assert_preserved("tracked.txt", "changed", true);
}

#[test]
fn release_keeps_file_added_inside_git_after_checkout() {
    assert_preserved(".git/result.txt", "keep", false);
}

#[test]
fn release_keeps_file_added_inside_git_before_checkout() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("parent.db");
    let (allocation, mut root) = super::super::tests::allocated(&database);
    let staging = allocation.workspace.root_path();
    let name = ".git/result.txt";
    root.spec.base_commit = std::thread::scope(|scope| {
        let prepare =
            scope.spawn(|| prepare_checkout(&allocation.workspace, &[("tracked", "base")]));
        let head = staging.join(".git/HEAD");
        // Git initializes HEAD before the separate object import and config steps.
        while !head.exists() {
            if prepare.is_finished() {
                prepare.join().unwrap();
                panic!("Git preparation finished without creating HEAD");
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        fs::write(staging.join(name), "keep").unwrap();
        assert!(fs::read(head).unwrap().starts_with(b"ref: "));
        prepare.join().unwrap()
    });
    root.setup_phase = BackgroundCodingSetupPhase::Prepared;
    assert_publication_blocked(&database, root, staging, name, "keep");
}

#[test]
fn unchanged_checkout_with_converted_line_endings_releases_without_confirmation() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("parent.db");
    let (allocation, mut root) = super::super::tests::allocated(&database);
    root.spec.base_commit = prepare_checkout(
        &allocation.workspace,
        &[
            (".gitattributes", "line.txt text eol=crlf\n"),
            ("line.txt", "base\n"),
        ],
    );
    let workspace = publish_coding_workspace(&database, &root.spec).unwrap();
    root.setup_phase = BackgroundCodingSetupPhase::Published;
    assert_eq!(
        fs::read(workspace.root_path().join("line.txt")).unwrap(),
        b"base\r\n"
    );
    assert!(release_preview(&database, &root).unwrap().is_none());
    root.lifetime = BackgroundCodingRootLifetime::ReleasePending;
    assert!(remove_checked(&database, &root, None).unwrap());
}
