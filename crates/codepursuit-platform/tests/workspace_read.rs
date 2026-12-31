use codepursuit_core::{
    ExpectedWorkspaceBaseV1, PlatformFileIdentityV1, Sha256Digest, WorkspaceRelativePathV1,
    WorkspaceRootBindingV1,
};
use codepursuit_platform::{
    ManagedWorkspace, WorkspaceEntryKind, WorkspaceFsError, WorkspaceLineWindow,
};
use codepursuit_protocol::WorkspaceId;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::num::NonZeroUsize;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-workspace-read-{label}-{}-{}",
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

fn path(value: &str) -> WorkspaceRelativePathV1 {
    WorkspaceRelativePathV1::new(value).unwrap()
}

fn workspace(root: &Path) -> ManagedWorkspace {
    ManagedWorkspace::open(
        root,
        WorkspaceId::new("workspace-read-test".to_owned()).unwrap(),
    )
    .unwrap()
}

fn positive(value: usize) -> NonZeroUsize {
    NonZeroUsize::new(value).unwrap()
}

#[test]
fn reads_and_lists_are_sorted_and_bounded() {
    let directory = TestDirectory::new("bounded");
    fs::write(directory.path().join("c.txt"), b"0123456789").unwrap();
    fs::write(directory.path().join("a.txt"), b"a").unwrap();
    fs::create_dir(directory.path().join("b-dir")).unwrap();
    let workspace = workspace(directory.path());

    let read = workspace.read_bounded(&path("c.txt"), 4).unwrap();
    assert_eq!(read.bytes(), b"0123");
    assert!(read.was_truncated());

    let listed = workspace.list_bounded(None, 10).unwrap();
    assert!(!listed.was_truncated());
    assert_eq!(listed.entries().len(), 3);
    assert_eq!(listed.entries()[0].name(), OsStr::new("a.txt"));
    assert_eq!(listed.entries()[0].kind(), WorkspaceEntryKind::File);
    assert_eq!(listed.entries()[1].name(), OsStr::new("b-dir"));
    assert_eq!(listed.entries()[1].kind(), WorkspaceEntryKind::Directory);
    assert_eq!(listed.entries()[2].name(), OsStr::new("c.txt"));

    let bounded = workspace.list_bounded(None, 2).unwrap();
    assert!(bounded.was_truncated());
    assert_eq!(bounded.entries().len(), 2);
    assert_eq!(bounded.entries()[0].name(), OsStr::new("a.txt"));
    assert_eq!(bounded.entries()[1].name(), OsStr::new("b-dir"));
    assert_eq!(bounded, workspace.list_page(None, 2, None).unwrap());
}

#[test]
fn directory_pages_cover_129_entries_with_a_stable_version() {
    let directory = TestDirectory::new("directory-pages");
    for index in (0..129).rev() {
        fs::write(directory.path().join(format!("item-{index:03}")), b"").unwrap();
    }
    let workspace = workspace(directory.path());

    let first = workspace.list_page(None, 128, None).unwrap();
    assert_eq!(first.entries().len(), 128);
    assert!(first.was_truncated());
    assert!(first.listing_version().starts_with("list-sha256:"));
    assert_eq!(first.listing_version().len(), "list-sha256:".len() + 64);

    let second = workspace
        .list_page(None, 128, Some(first.entries().last().unwrap().name()))
        .unwrap();
    assert!(!second.was_truncated());
    assert_eq!(second.entries().len(), 1);
    assert_eq!(first.listing_version(), second.listing_version());
    let observed: Vec<_> = first
        .entries()
        .iter()
        .chain(second.entries())
        .map(|entry| entry.name().to_owned())
        .collect();
    let expected: Vec<_> = (0..129)
        .map(|index| OsString::from(format!("item-{index:03}")))
        .collect();
    assert_eq!(observed, expected);

    let empty = workspace
        .list_page(None, 128, Some(second.entries()[0].name()))
        .unwrap();
    assert!(empty.entries().is_empty());
    assert!(!empty.was_truncated());
    assert_eq!(first.listing_version(), empty.listing_version());

    let zero = workspace.list_bounded(None, 0).unwrap();
    assert!(zero.entries().is_empty());
    assert!(zero.was_truncated());
    assert_eq!(zero, workspace.list_page(None, 0, None).unwrap());
    let zero_after_last = workspace
        .list_page(None, 0, Some(second.entries()[0].name()))
        .unwrap();
    assert!(zero_after_last.entries().is_empty());
    assert!(!zero_after_last.was_truncated());
}

#[test]
fn directory_pages_compare_after_by_raw_filename_bytes() {
    let directory = TestDirectory::new("directory-page-bytes");
    let names: &[&[u8]] = &[
        b".git", b".hidden", b"a", b"a\x7f", b"a\x80", b"a\xff", b"b", b"\x80",
    ];
    for name in names.iter().rev() {
        fs::write(directory.path().join(OsStr::from_bytes(name)), b"").unwrap();
    }
    let workspace = workspace(directory.path());

    let all = workspace.list_page(None, 20, None).unwrap();
    let observed: Vec<_> = all
        .entries()
        .iter()
        .map(|entry| entry.name().as_bytes())
        .collect();
    assert_eq!(observed, names.to_vec());
    assert!(!all.was_truncated());

    let page = workspace.list_page(None, 3, Some(OsStr::new("a"))).unwrap();
    let observed: Vec<_> = page
        .entries()
        .iter()
        .map(|entry| entry.name().as_bytes())
        .collect();
    assert_eq!(observed, vec![&b"a\x7f"[..], &b"a\x80"[..], &b"a\xff"[..]]);
    assert!(page.was_truncated());
    assert_eq!(page.listing_version(), all.listing_version());

    let after_missing = workspace
        .list_page(None, 3, Some(OsStr::from_bytes(b"a\x81")))
        .unwrap();
    let observed: Vec<_> = after_missing
        .entries()
        .iter()
        .map(|entry| entry.name().as_bytes())
        .collect();
    assert_eq!(observed, vec![&b"a\xff"[..], &b"b"[..], &b"\x80"[..]]);
    assert!(!after_missing.was_truncated());

    let zero = workspace
        .list_page(None, 0, Some(OsStr::from_bytes(b"a\x80")))
        .unwrap();
    assert!(zero.entries().is_empty());
    assert!(zero.was_truncated());
}

#[test]
fn directory_versions_change_with_entries_and_replacement_but_not_file_contents() {
    let directory = TestDirectory::new("directory-version");
    let scope = directory.path().join("scope");
    fs::create_dir(&scope).unwrap();
    fs::write(scope.join("entry.txt"), b"initial").unwrap();
    let workspace = workspace(directory.path());
    let target = path("scope");

    let initial = workspace.list_page(Some(&target), 10, None).unwrap();
    assert_eq!(
        initial.listing_version(),
        workspace
            .list_page(Some(&target), 1, None)
            .unwrap()
            .listing_version()
    );
    fs::write(scope.join("entry.txt"), b"changed file contents").unwrap();
    let content_changed = workspace.list_page(Some(&target), 10, None).unwrap();
    assert_eq!(initial.listing_version(), content_changed.listing_version());

    fs::create_dir(scope.join("added")).unwrap();
    let added = workspace.list_page(Some(&target), 10, None).unwrap();
    assert_ne!(content_changed.listing_version(), added.listing_version());

    fs::rename(scope.join("added"), scope.join("renamed")).unwrap();
    let renamed = workspace.list_page(Some(&target), 10, None).unwrap();
    assert_ne!(added.listing_version(), renamed.listing_version());

    fs::remove_dir(scope.join("renamed")).unwrap();
    let removed = workspace.list_page(Some(&target), 10, None).unwrap();
    assert_ne!(renamed.listing_version(), removed.listing_version());

    fs::rename(&scope, directory.path().join("old-scope")).unwrap();
    fs::create_dir(&scope).unwrap();
    fs::write(scope.join("entry.txt"), b"changed file contents").unwrap();
    let replaced = workspace.list_page(Some(&target), 10, None).unwrap();
    assert_eq!(replaced.entries(), removed.entries());
    assert_ne!(removed.listing_version(), replaced.listing_version());
}

#[test]
fn directory_version_changes_for_rapid_file_renames() {
    let directory = TestDirectory::new("directory-version-rapid-rename");
    let mut source = directory.path().join("entry-a");
    let mut destination = directory.path().join("entry-b");
    fs::write(&source, b"contents").unwrap();
    let workspace = workspace(directory.path());
    let mut previous = workspace.list_page(None, 10, None).unwrap();

    for _ in 0..100 {
        fs::rename(&source, &destination).unwrap();
        let current = workspace.list_page(None, 10, None).unwrap();
        assert_ne!(
            previous.listing_version(),
            current.listing_version(),
            "renaming an entry must change the directory version"
        );
        std::mem::swap(&mut source, &mut destination);
        previous = current;
    }
}

#[test]
fn directory_version_changes_for_rapid_file_creation_and_removal() {
    let directory = TestDirectory::new("directory-version-rapid-add-remove");
    let entry = directory.path().join("entry");
    let workspace = workspace(directory.path());
    let mut previous = workspace.list_page(None, 10, None).unwrap();

    for _ in 0..100 {
        fs::write(&entry, b"contents").unwrap();
        let added = workspace.list_page(None, 10, None).unwrap();
        assert_ne!(
            previous.listing_version(),
            added.listing_version(),
            "adding an entry must change the directory version"
        );
        fs::remove_file(&entry).unwrap();
        let removed = workspace.list_page(None, 10, None).unwrap();
        assert_ne!(
            added.listing_version(),
            removed.listing_version(),
            "removing an entry must change the directory version"
        );
        previous = removed;
    }
}

#[test]
fn directory_version_includes_entries_before_the_page_cursor() {
    let directory = TestDirectory::new("directory-version-before-cursor");
    let first = directory.path().join("entry-a");
    let second = directory.path().join("entry-b");
    fs::write(&first, b"contents").unwrap();
    let workspace = workspace(directory.path());
    let initial = workspace
        .list_page(None, 10, Some(OsStr::new("z")))
        .unwrap();
    assert!(initial.entries().is_empty());

    fs::rename(&first, &second).unwrap();
    let renamed = workspace
        .list_page(None, 10, Some(OsStr::new("z")))
        .unwrap();
    assert!(renamed.entries().is_empty());
    assert_ne!(initial.listing_version(), renamed.listing_version());

    fs::remove_file(&second).unwrap();
    fs::create_dir(&second).unwrap();
    let changed_kind = workspace
        .list_page(None, 10, Some(OsStr::new("z")))
        .unwrap();
    assert!(changed_kind.entries().is_empty());
    assert_ne!(renamed.listing_version(), changed_kind.listing_version());
}

#[test]
fn directory_versions_bind_workspace_root_and_path() {
    let directory = TestDirectory::new("directory-version-binding");
    let other_directory = TestDirectory::new("directory-version-other-root");
    fs::create_dir(directory.path().join("first")).unwrap();
    fs::create_dir(directory.path().join("second")).unwrap();
    fs::create_dir(other_directory.path().join("first")).unwrap();
    let other_root = workspace(other_directory.path());
    let workspace = workspace(directory.path());
    let other_workspace_id = ManagedWorkspace::open(
        directory.path(),
        WorkspaceId::new("another-workspace".to_owned()).unwrap(),
    )
    .unwrap();
    let first = path("first");
    let second = path("second");

    let version = workspace.list_page(Some(&first), 10, None).unwrap();
    for other in [
        other_workspace_id.list_page(Some(&first), 10, None),
        other_root.list_page(Some(&first), 10, None),
        workspace.list_page(Some(&second), 10, None),
    ] {
        assert_ne!(version.listing_version(), other.unwrap().listing_version());
    }
}

#[test]
fn reads_line_windows_from_the_middle_through_eof() {
    let directory = TestDirectory::new("line-window");
    fs::write(
        directory.path().join("lines.txt"),
        b"zero\none\ntwo\nthree\nfour\n",
    )
    .unwrap();
    let workspace = workspace(directory.path());

    let middle = workspace
        .read_line_window(&path("lines.txt"), positive(2), positive(2), 1024)
        .unwrap();
    assert_eq!(middle.first_line(), 2);
    assert_eq!(middle.lines(), &[b"one".to_vec(), b"two".to_vec()]);
    assert_eq!(middle.next_line(), Some(4));
    assert!(!middle.final_line_was_truncated());
    assert_eq!(
        (
            middle.byte_offset(),
            middle.returned_bytes(),
            middle.size_bytes()
        ),
        (5, 8, 24)
    );

    let final_page = workspace
        .read_line_window(&path("lines.txt"), positive(4), positive(2), 1024)
        .unwrap();
    assert_eq!(final_page.lines(), &[b"three".to_vec(), b"four".to_vec()]);
    assert_eq!(final_page.next_line(), None);
    assert!(!final_page.final_line_was_truncated());
    assert_eq!(
        (
            final_page.byte_offset(),
            final_page.returned_bytes(),
            final_page.size_bytes()
        ),
        (13, 11, 24)
    );

    let (expected_base, _) = workspace
        .snapshot_mutation_base(&path("lines.txt"))
        .unwrap();
    let ExpectedWorkspaceBaseV1::Existing { identity, content } = expected_base else {
        panic!("the test file must have an existing expected base")
    };
    let expected = WorkspaceLineWindow::read_version_for_snapshot(
        workspace.binding(),
        &path("lines.txt"),
        &identity,
        content.digest(),
    );
    assert_eq!(middle.read_version(), expected);
    assert_eq!(final_page.read_version(), expected);
    let other_digest = Sha256Digest::from_bytes([0x5a; 32]);
    assert_ne!(
        middle.read_version(),
        WorkspaceLineWindow::read_version_for_snapshot(
            workspace.binding(),
            &path("lines.txt"),
            &identity,
            &other_digest,
        )
    );
    let different_workspace_id = WorkspaceRootBindingV1::new(
        WorkspaceId::new("another-workspace".to_owned()).unwrap(),
        workspace.binding().root_identity().clone(),
    );
    assert_ne!(
        middle.read_version(),
        WorkspaceLineWindow::read_version_for_snapshot(
            &different_workspace_id,
            &path("lines.txt"),
            &identity,
            content.digest(),
        )
    );
    let different_root_identity = WorkspaceRootBindingV1::new(
        workspace.binding().workspace_id().clone(),
        PlatformFileIdentityV1::new(b"different-root".to_vec()).unwrap(),
    );
    assert_ne!(
        middle.read_version(),
        WorkspaceLineWindow::read_version_for_snapshot(
            &different_root_identity,
            &path("lines.txt"),
            &identity,
            content.digest(),
        )
    );

    let beyond_eof = workspace
        .read_line_window(&path("lines.txt"), positive(20), positive(3), 1024)
        .unwrap();
    assert_eq!(beyond_eof.first_line(), 20);
    assert!(beyond_eof.lines().is_empty());
    assert_eq!(beyond_eof.next_line(), None);
    assert!(!beyond_eof.final_line_was_truncated());
    assert_eq!(
        (
            beyond_eof.byte_offset(),
            beyond_eof.returned_bytes(),
            beyond_eof.size_bytes()
        ),
        (24, 0, 24)
    );
}

#[test]
fn observes_binary_file_metadata_without_returning_or_decoding_content() {
    let directory = TestDirectory::new("metadata-only");
    let binary = directory.path().join("image.bin");
    fs::write(&binary, [0, 0xff, 0x80, b'x']).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o751)).unwrap();
    symlink(&binary, directory.path().join("image-link")).unwrap();
    let workspace = workspace(directory.path());

    let metadata = workspace.read_file_metadata(&path("image.bin")).unwrap();
    assert_eq!(metadata.size_bytes(), 4);
    assert_eq!(metadata.permissions(), 0o751);
    assert_eq!(
        metadata.read_version(),
        workspace
            .read_line_window(&path("image.bin"), positive(1), positive(1), 16)
            .unwrap()
            .read_version()
    );
    assert!(workspace.read_file_metadata(&path("image-link")).is_err());
}

#[test]
fn refuses_to_issue_read_versions_above_the_managed_file_limit() {
    let directory = TestDirectory::new("read-version-size-limit");
    let file = fs::File::create(directory.path().join("large.bin")).unwrap();
    file.set_len(codepursuit_core::MAX_MANAGED_BLOB_BYTES + 1)
        .unwrap();
    let workspace = workspace(directory.path());

    assert_eq!(
        workspace.read_file_metadata(&path("large.bin")),
        Err(WorkspaceFsError::FileTooLarge)
    );
    assert_eq!(
        workspace.read_line_window(&path("large.bin"), positive(1), positive(1), 128),
        Err(WorkspaceFsError::FileTooLarge)
    );
}

#[test]
fn bounds_an_overlong_selected_line_and_advances() {
    let directory = TestDirectory::new("long-line");
    let mut contents = vec![b'x'; 128 * 1024];
    contents.extend_from_slice(b"\nnext\n");
    fs::write(directory.path().join("long.txt"), contents).unwrap();
    let workspace = workspace(directory.path());

    let page = workspace
        .read_line_window(&path("long.txt"), positive(1), positive(2), 17)
        .unwrap();
    assert_eq!(page.lines(), &[vec![b'x'; 17]]);
    assert_eq!(page.next_line(), Some(2));
    assert!(page.final_line_was_truncated());
    assert_eq!(page.truncated_at_byte(), Some(17));
}

#[test]
fn truncated_source_offset_counts_unselected_lines_and_crlf_bytes() {
    let directory = TestDirectory::new("truncated-source-offset");
    let prefix = "zero\r\nignored\n";
    fs::write(
        directory.path().join("long.txt"),
        format!("{prefix}甲🙂xyz\r\nnext"),
    )
    .unwrap();
    let workspace = workspace(directory.path());

    for (start, count, budget) in [(3, 1, 5), (1, 3, 17)] {
        let page = workspace
            .read_line_window(&path("long.txt"), positive(start), positive(count), budget)
            .unwrap();
        assert!(page.final_line_was_truncated());
        assert_eq!(page.next_line(), Some(4));
        assert_eq!(page.truncated_at_byte(), Some((prefix.len() + 5) as u64));
        assert_eq!(page.lines().last().unwrap(), &"甲🙂".as_bytes()[..5]);
        let start_offset = if start == 1 { 0 } else { prefix.len() };
        assert_eq!(page.byte_offset(), start_offset as u64);
        assert_eq!(
            page.returned_bytes(),
            (prefix.len() + 5 - start_offset) as u64
        );
    }
}

#[test]
fn hashes_unreturned_tail_after_page_budget_ends_at_a_line_boundary() {
    let directory = TestDirectory::new("line-boundary");
    let mut contents = b"one\ntwo\n".to_vec();
    contents.extend(vec![b'x'; 16 * 1024]);
    fs::write(directory.path().join("lines.txt"), contents).unwrap();
    let workspace = workspace(directory.path());
    let target = path("lines.txt");

    let page = workspace
        .read_line_window(&target, positive(1), positive(3), 3)
        .unwrap();
    assert_eq!(page.lines(), &[b"one".to_vec()]);
    assert_eq!(page.next_line(), Some(2));
    assert!(!page.final_line_was_truncated());
    assert_eq!(page.byte_offset(), 0);
    assert_eq!(page.returned_bytes(), 4);
    assert_eq!(page.size_bytes(), (8 + 16 * 1024) as u64);

    let (expected_base, _) = workspace.snapshot_mutation_base(&target).unwrap();
    let ExpectedWorkspaceBaseV1::Existing { identity, content } = expected_base else {
        panic!("the test file must have an existing expected base")
    };
    let snapshot_version = WorkspaceLineWindow::read_version_for_snapshot(
        workspace.binding(),
        &target,
        &identity,
        content.digest(),
    );
    assert_eq!(page.read_version(), snapshot_version);
    assert_eq!(
        page.read_version(),
        workspace
            .read_file_metadata(&target)
            .unwrap()
            .read_version()
    );
}

#[test]
fn file_and_directory_reads_cannot_follow_a_symlink_outside_the_workspace() {
    let directory = TestDirectory::new("symlink");
    let outside = TestDirectory::new("outside");
    fs::write(outside.path().join("secret"), b"outside-secret").unwrap();
    symlink(outside.path(), directory.path().join("escape")).unwrap();
    let workspace = workspace(directory.path());

    assert!(
        workspace
            .read_optional_bounded(&path("missing"), 1024)
            .unwrap()
            .is_none()
    );

    let read = workspace.read_optional_bounded(&path("escape/secret"), 1024);
    assert!(matches!(
        read,
        Err(WorkspaceFsError::SymlinkOrMagicLinkDisallowed)
    ));
    let line_read =
        workspace.read_line_window(&path("escape/secret"), positive(1), positive(1), 1024);
    assert!(matches!(
        line_read,
        Err(WorkspaceFsError::SymlinkOrMagicLinkDisallowed)
    ));
    let list = workspace.list_bounded(Some(&path("escape")), 10);
    assert!(matches!(
        list,
        Err(WorkspaceFsError::SymlinkOrMagicLinkDisallowed)
    ));
    let page = workspace.list_page(Some(&path("escape")), 10, Some(OsStr::new("a")));
    assert!(matches!(
        page,
        Err(WorkspaceFsError::SymlinkOrMagicLinkDisallowed)
    ));
}

#[test]
fn explicit_discovery_leaves_symlinks_and_hardlinks_unvisited() {
    let directory = TestDirectory::new("explicit-leaf-boundary");
    let outside = TestDirectory::new("explicit-leaf-boundary-outside");
    fs::write(outside.path().join("secret.txt"), b"outside-secret").unwrap();
    symlink(
        outside.path().join("secret.txt"),
        directory.path().join("linked.txt"),
    )
    .unwrap();
    fs::write(directory.path().join("source.txt"), b"source-content").unwrap();
    fs::hard_link(
        directory.path().join("source.txt"),
        directory.path().join("hardlinked.txt"),
    )
    .unwrap();
    let workspace = workspace(directory.path());
    let mut visitor_calls = 0;

    let symlink_result =
        workspace.visit_discovery_files(Some(&path("linked.txt")), &mut |_| false, &mut |_, _| {
            visitor_calls += 1;
            Ok(true)
        });
    assert!(matches!(
        symlink_result,
        Err(WorkspaceFsError::SymlinkOrMagicLinkDisallowed)
    ));
    assert_eq!(visitor_calls, 0);

    let hardlink_result = workspace.visit_discovery_files(
        Some(&path("hardlinked.txt")),
        &mut |_| false,
        &mut |_, _| {
            visitor_calls += 1;
            Ok(true)
        },
    );
    assert!(matches!(
        hardlink_result,
        Err(WorkspaceFsError::HardlinkTargetDisallowed)
    ));
    assert_eq!(visitor_calls, 0);
}

#[test]
fn discovery_skips_a_symlinked_ignore_file_without_reading_its_target() {
    let directory = TestDirectory::new("linked-ignore");
    let outside = TestDirectory::new("linked-ignore-target");
    fs::write(outside.path().join("ignore"), "visible.txt\n").unwrap();
    symlink(
        outside.path().join("ignore"),
        directory.path().join(".gitignore"),
    )
    .unwrap();
    fs::write(directory.path().join("visible.txt"), "visible\n").unwrap();
    let mut files = Vec::new();
    workspace(directory.path())
        .visit_discovery_files(None, &mut |_| false, &mut |path, _| {
            files.push(path.to_owned());
            Ok(true)
        })
        .unwrap();
    assert_eq!(files, [Path::new("visible.txt")]);
}

#[test]
fn discovery_is_ignore_aware_in_a_plain_directory_and_keeps_reads_anchored() {
    let directory = TestDirectory::new("discovery");
    let outside = TestDirectory::new("discovery-outside");
    fs::create_dir_all(directory.path().join("src/nested")).unwrap();
    fs::create_dir(directory.path().join("build")).unwrap();
    fs::write(
        directory.path().join(".gitignore"),
        "build/\n*.tmp\n!src/keep.tmp\n",
    )
    .unwrap();
    fs::write(directory.path().join("src/.gitignore"), "nested/\n").unwrap();
    fs::write(directory.path().join(".hidden.rs"), "hidden\n").unwrap();
    fs::write(directory.path().join("src/keep.rs"), "kept\n").unwrap();
    fs::write(directory.path().join("src/keep.tmp"), "kept\n").unwrap();
    fs::write(directory.path().join("src/ignored.tmp"), "ignored\n").unwrap();
    fs::write(directory.path().join("src/nested/ignored.rs"), "ignored\n").unwrap();
    fs::write(directory.path().join("build/generated.rs"), "ignored\n").unwrap();
    fs::write(
        directory.path().join(".git"),
        b"gitdir: /outside/repository\n",
    )
    .unwrap();
    fs::write(outside.path().join("secret.rs"), "outside\n").unwrap();
    symlink(outside.path(), directory.path().join("escape")).unwrap();

    let workspace = workspace(directory.path());
    let mut should_open = |path: &Path| path == Path::new("src/keep.rs");
    let mut discovered = Vec::new();
    let complete = workspace
        .visit_discovery_files(None, &mut should_open, &mut |path, file| {
            if path == Path::new("src/keep.rs") {
                assert!(file.is_some(), "the selected file is opened lazily");
            } else {
                assert!(file.is_none(), "glob-style discovery need not open files");
            }
            discovered.push(path.to_string_lossy().into_owned());
            Ok(true)
        })
        .unwrap();

    assert!(complete);
    assert_eq!(
        discovered,
        [
            ".gitignore",
            ".hidden.rs",
            "src/.gitignore",
            "src/keep.rs",
            "src/keep.tmp",
        ]
    );
}
