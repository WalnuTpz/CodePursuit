use super::*;
use rustix::fs::renameat;

fn pending_result(database: &Path, parent: &str) -> (BackgroundCodingRoot, String, File) {
    let (allocation, mut root) = super::super::tests::allocated(database);
    let path = allocation.workspace.root_path();
    let out = path.join(parent);
    fs::create_dir_all(&out).unwrap();
    fs::write(out.join("result.txt"), "keep").unwrap();
    let preview = release_preview(database, &root).unwrap().unwrap();
    root.lifetime = BackgroundCodingRootLifetime::ReleasePending;
    (root, preview.token, directory(path).unwrap())
}

#[test]
fn release_preserves_a_result_moved_out_with_its_parent() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("parent.db");
    let (root, token, handle) = pending_result(&database, "out");
    let moved = temp.path().join("saved");
    let destination = moved.clone();
    release_hooks::BEFORE_FILE_REMOVE.set(Some(Box::new(move || {
        renameat(handle, "out", rustix::fs::CWD, destination).unwrap();
    })));
    let result = remove_checked(&database, &root, Some(&token));
    let saved = moved.join("result.txt");
    assert!(
        saved.is_file(),
        "moved result lost, release returned {result:?}"
    );
    assert_eq!(fs::read(&saved).unwrap(), b"keep");
    let error = result.unwrap_err();
    assert!(
        error.to_string().contains(saved.to_str().unwrap()),
        "{error}"
    );
    assert!(remove_checked(&database, &root, None).unwrap());
    assert_eq!(fs::read(saved).unwrap(), b"keep");
}

#[test]
fn replacing_the_parent_after_the_move_keeps_both_saves() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("parent.db");
    let (root, token, handle) = pending_result(&database, "out");
    let moved = temp.path().join("saved");
    let destination = moved.clone();
    release_hooks::AFTER_FILE_MOVE.set(Some(Box::new(move || {
        renameat(&handle, "out", rustix::fs::CWD, &destination).unwrap();
        mkdirat(&handle, "out", Mode::from_raw_mode(0o700)).unwrap();
        fs::write(destination.join("result.txt"), "second").unwrap();
    })));
    let error = remove_checked(&database, &root, Some(&token)).unwrap_err();
    let held = fs::read_dir(&root.spec.owner_container_path)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_file())
        .expect("the original file must be kept separately");
    assert!(
        error.to_string().contains(held.to_str().unwrap()),
        "{error}"
    );
    let saved = moved.join("result.txt");
    assert!(
        error.to_string().contains(saved.to_str().unwrap()),
        "{error}"
    );
    let retry = remove_coding_workspace(&database, &root).unwrap_err();
    assert!(
        retry.to_string().contains(held.to_str().unwrap()),
        "{retry}"
    );
    assert_eq!(fs::read(held).unwrap(), b"keep");
    assert_eq!(fs::read(saved).unwrap(), b"second");
}

#[test]
fn a_symlink_to_the_moved_ancestor_cannot_authorize_deletion() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("parent.db");
    let (root, token, handle) = pending_result(&database, "out/sub");
    release_hooks::AFTER_FILE_MOVE.set(Some(Box::new(move || {
        renameat(&handle, "out", &handle, "saved").unwrap();
        rustix::fs::symlinkat("saved", &handle, "out").unwrap();
    })));
    let error = remove_checked(&database, &root, Some(&token)).unwrap_err();
    let remaining = release_root(&database, &root).unwrap().unwrap();
    let saved = remaining.path.join("saved/sub/result.txt");
    assert_eq!(fs::read(&saved).unwrap(), b"keep");
    assert!(
        error.to_string().contains(saved.to_str().unwrap()),
        "{error}"
    );
}

#[test]
fn only_parent_cleanup_accepts_a_late_edit_moved_out_of_the_checkout() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("parent.db");
    let (allocation, mut root) = super::super::tests::allocated(&database);
    root.spec.base_commit =
        baseline::tests::prepare_checkout(&allocation.workspace, &[("tracked", "initial")]);
    let workspace = publish_coding_workspace(&database, &root.spec).unwrap();
    root.setup_phase = BackgroundCodingSetupPhase::ChildBound;
    assert!(release_preview(&database, &root).unwrap().is_none());

    let tracked = workspace.root_path().join("tracked");
    fs::write(&tracked, "late edit").unwrap();
    let blocked = remove_coding_workspace(&database, &root).unwrap_err();
    assert!(blocked.to_string().contains("tracked"));
    let saved = temp.path().join("saved");
    fs::rename(&tracked, &saved).unwrap();
    let preview = release_preview(&database, &root).unwrap().unwrap();
    assert!(preview.summary.contains("tracked"));
    root.lifetime = BackgroundCodingRootLifetime::ReleasePending;
    assert!(remove_checked(&database, &root, None).is_err());
    assert!(workspace.root_path().join(".git/HEAD").is_file());
    assert!(remove_coding_workspace(&database, &root).unwrap());
    assert_eq!(fs::read(saved).unwrap(), b"late edit");
    assert_eq!(fs::read_dir(allocation.container_path).unwrap().count(), 0);
}

// Leave one file in a real, partially deleted workspace. Directory iteration
// order varies by filesystem, so use whichever file survived the interruption.
fn interrupted(database: &Path) -> (BackgroundCodingRoot, PathBuf, String) {
    let (allocation, mut root) = super::super::tests::allocated(database);
    for name in ["first", "second"] {
        fs::write(allocation.workspace.root_path().join(name), "before").unwrap();
    }
    root.lifetime = BackgroundCodingRootLifetime::ReleasePending;
    let preview = release_preview(database, &root).unwrap().unwrap();
    release_hooks::INTERRUPT_AFTER_UNLINK.set(true);
    let error = remove_checked(database, &root, Some(&preview.token)).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("interrupted after the first unlink")
    );
    let dir = release_root(database, &root).unwrap().unwrap().path;
    assert!(error.to_string().contains(dir.to_str().unwrap()));
    let file = fs::read_dir(dir).unwrap().next().unwrap().unwrap().path();
    let remaining = release_preview(database, &root).unwrap().unwrap();
    (root, file, remaining.token)
}

#[test]
fn retry_detaches_the_reported_path_before_an_editor_saves() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("parent.db");
    let (root, file, token) = interrupted(&database);
    let edit = temp.path().join("editor-save");
    fs::write(&edit, "edited").unwrap();
    let saved = temp.path().join("saved-elsewhere");
    let destination = saved.clone();
    release_hooks::BEFORE_FILE_REMOVE.set(Some(Box::new(move || {
        if let Err(error) = fs::rename(&edit, file) {
            assert_eq!(error.kind(), io::ErrorKind::NotFound);
            fs::rename(edit, destination).unwrap();
        }
    })));
    let result = remove_checked(&database, &root, Some(&token));
    assert!(
        saved.exists(),
        "editor save lost, release returned {result:?}"
    );
    assert_eq!(fs::read(saved).unwrap(), b"edited");
    assert!(result.unwrap());
}

#[test]
fn retry_reports_a_recreated_recovery_directory() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("parent.db");
    let (root, file, token) = interrupted(&database);
    let edit = file.clone();
    release_hooks::BEFORE_FILE_REMOVE.set(Some(Box::new(move || {
        fs::create_dir_all(edit.parent().unwrap()).unwrap();
        fs::write(edit, "saved again").unwrap();
    })));
    let result = remove_checked(&database, &root, Some(&token));
    assert_eq!(fs::read(&file).unwrap(), b"saved again");
    let error = result.unwrap_err();
    assert!(
        error
            .to_string()
            .contains(file.parent().unwrap().to_str().unwrap()),
        "{error}"
    );
    fs::rename(file.parent().unwrap(), temp.path().join("saved")).unwrap();
    assert!(remove_checked(&database, &root, None).unwrap());
}

#[test]
fn retry_preserves_an_atomic_save_through_an_open_directory() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("parent.db");
    let (root, file, token) = interrupted(&database);
    let held = directory(file.parent().unwrap()).unwrap();
    let name = file.file_name().unwrap().to_owned();
    let edit = temp.path().join("editor-save");
    fs::write(&edit, "edited").unwrap();
    release_hooks::BEFORE_FILE_REMOVE.set(Some(Box::new(move || {
        renameat(rustix::fs::CWD, edit, held, name).unwrap();
    })));
    let result = remove_checked(&database, &root, Some(&token));
    let remaining = release_root(&database, &root).unwrap();
    assert!(
        remaining.is_some(),
        "replacement lost, release returned {result:?}"
    );
    let retained = remaining.unwrap().path.join(file.file_name().unwrap());
    assert_eq!(fs::read(&retained).unwrap(), b"edited");
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains(retained.parent().unwrap().to_str().unwrap())
    );
    assert!(!restore_unstarted_release(&database, &root).unwrap());
    assert!(remove_checked(&database, &root, Some(&token)).is_err());
    fs::rename(retained, temp.path().join("saved")).unwrap();
    assert!(remove_checked(&database, &root, None).unwrap());
    assert_eq!(fs::read(temp.path().join("saved")).unwrap(), b"edited");
}

#[test]
fn a_second_save_blocks_restoration_and_the_held_file_blocks_cleanup() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("parent.db");
    let (root, file, token) = interrupted(&database);
    let container = file.parent().unwrap().parent().unwrap();
    for (hook, contents) in [
        (&release_hooks::BEFORE_FILE_REMOVE, "first save"),
        (&release_hooks::AFTER_FILE_MOVE, "second save"),
    ] {
        let held = directory(file.parent().unwrap()).unwrap();
        let name = file.file_name().unwrap().to_owned();
        let edit = temp.path().join(contents);
        fs::write(&edit, contents).unwrap();
        hook.set(Some(Box::new(move || {
            renameat(rustix::fs::CWD, edit, held, name).unwrap();
        })));
    }
    let error = remove_checked(&database, &root, Some(&token)).unwrap_err();
    let mut entries = fs::read_dir(container)
        .unwrap()
        .map(|entry| entry.unwrap().path());
    let held = entries.find(|entry| entry.is_file()).unwrap();
    assert!(
        error.to_string().contains(held.to_str().unwrap()),
        "{error}"
    );
    assert_eq!(fs::read(&held).unwrap(), b"first save");
    let current = fs::read_dir(container)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|entry| entry.is_dir())
        .unwrap()
        .join(file.file_name().unwrap());
    assert_eq!(fs::read(&current).unwrap(), b"second save");
    fs::rename(current, temp.path().join("saved-2")).unwrap();
    let retry = remove_coding_workspace(&database, &root).unwrap_err();
    assert!(
        retry.to_string().contains(held.to_str().unwrap()),
        "{retry}"
    );
    fs::rename(&held, temp.path().join("saved-1")).unwrap();
    assert!(remove_coding_workspace(&database, &root).unwrap());
    assert_eq!(
        fs::read(temp.path().join("saved-1")).unwrap(),
        b"first save"
    );
    assert_eq!(
        fs::read(temp.path().join("saved-2")).unwrap(),
        b"second save"
    );
    assert_eq!(fs::read_dir(container).unwrap().count(), 0);
}

#[test]
fn same_size_write_through_a_hard_link_survives_rename_and_retry() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("parent.db");
    let (allocation, mut root) = super::super::tests::allocated(&database);
    let path = allocation.workspace.root_path();
    let outside = temp.path().join("outside");
    fs::create_dir(path.join("nested")).unwrap();
    fs::write(&outside, "before").unwrap();
    for name in ["first", "nested/second"] {
        fs::hard_link(&outside, path.join(name)).unwrap();
    }
    root.lifetime = BackgroundCodingRootLifetime::ReleasePending;
    let preview = release_preview(&database, &root).unwrap().unwrap();
    let edit = outside.clone();
    release_hooks::BEFORE_FILE_REMOVE.set(Some(Box::new(move || {
        fs::write(edit, "edited").unwrap();
    })));
    assert!(remove_checked(&database, &root, Some(&preview.token)).is_err());
    let remaining = release_root(&database, &root).unwrap().unwrap().path;
    assert_eq!(fs::read(remaining.join("first")).unwrap(), b"edited");
    assert_eq!(
        fs::read(remaining.join("nested/second")).unwrap(),
        b"edited"
    );
    let fresh = release_preview(&database, &root).unwrap().unwrap();
    assert!(remove_checked(&database, &root, Some(&fresh.token)).unwrap());
    assert_eq!(fs::read(&outside).unwrap(), b"edited");
    assert_eq!(fs::metadata(outside).unwrap().nlink(), 1);
    assert_eq!(fs::read_dir(allocation.container_path).unwrap().count(), 0);
}
