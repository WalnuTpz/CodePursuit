use codepursuit::{set_config, show_config, unset_config};
use serde_json::{Value, json};
use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const MODEL: &[&str] = &["set", "provider.model", "deepseek-v4-pro"];
const RULES: &[&str] = &["set", "instruction_policy", "agents"];

fn config(directory: &Path) -> PathBuf {
    let path = directory.join("config.json");
    let mut document: Value =
        serde_json::from_str(include_str!("../examples/config.v2.json")).unwrap();
    document["provider"]["origin"] = json!("https://provider.invalid");
    document["provider"]["model"] = json!("deepseek-flash");
    document["instruction_policy"] = json!("disabled");
    document["response_language"] = json!("en");
    fs::write(&path, document.to_string()).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    path
}

fn reopen(path: &Path) -> Value {
    serde_json::from_str(&show_config(path).unwrap()).unwrap()
}

fn replacements(parent: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(parent)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "tmp"))
}

// Hold the actual publication lock until every process has read the old file
// and created its replacement. No scheduling assumption about which wins.
fn overlap<const N: usize>(
    path: &Path,
    commands: [&[&str]; N],
    before_publish: impl FnOnce(),
) -> [Output; N] {
    let parent = path.parent().unwrap();
    let lock = File::open(parent).unwrap();
    lock.lock().unwrap();
    let mut children = commands.map(|args| {
        Command::new(env!("CARGO_BIN_EXE_codepursuit"))
            .env_clear()
            .current_dir(parent)
            .args(["config", args[0], "--config"])
            .arg(path)
            .args(&args[1..])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        // The writer creates each temporary file with 0600 and copies the
        // original mode only after writing all bytes.
        let staged = replacements(parent)
            .filter(|file| file.metadata().is_ok_and(|m| m.mode() & 0o777 == 0o640))
            .count();
        if staged == N
            || children
                .iter_mut()
                .any(|child| child.try_wait().unwrap().is_some())
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "only {staged}/{N} writers staged"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    before_publish();
    drop(lock);
    children.map(|child| child.wait_with_output().unwrap())
}

fn conflict(output: &Output) {
    let message = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert!(output.stdout.is_empty());
    assert!(message.contains("version conflict"), "{message}");
    assert!(message.contains("config.json"), "{message}");
}

#[test]
fn concurrent_model_and_rules_report_the_lost_race_and_allow_a_fresh_edit() {
    let root = tempfile::tempdir().unwrap();
    let path = config(root.path());
    let [model, rules] = overlap(&path, [MODEL, RULES], || {});
    let saved = reopen(&path);
    if model.status.success() {
        conflict(&rules);
        assert_eq!(saved["provider"]["model"], "deepseek-v4-pro");
        set_config(&path, "instruction_policy", "agents").unwrap();
    } else {
        conflict(&model);
        assert!(rules.status.success(), "{rules:?}");
        assert_eq!(saved["instruction_policy"], "agents");
        set_config(&path, "provider.model", "deepseek-v4-pro").unwrap();
    }
    let saved = reopen(&path);
    assert_eq!(saved["provider"]["model"], "deepseek-v4-pro");
    assert_eq!(saved["instruction_policy"], "agents");
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
}

#[test]
fn same_field_cannot_silently_replace_the_winning_value() {
    let root = tempfile::tempdir().unwrap();
    let path = config(root.path());
    let [first, second] = overlap(
        &path,
        [MODEL, &["set", "provider.model", "another-model"]],
        || {},
    );
    let expected = if first.status.success() {
        conflict(&second);
        "deepseek-v4-pro"
    } else {
        conflict(&first);
        assert!(second.status.success(), "{second:?}");
        "another-model"
    };
    assert_eq!(reopen(&path)["provider"]["model"], expected);
}

#[test]
fn stale_edit_cannot_resurrect_an_unset_field_or_lose_a_model_change() {
    let root = tempfile::tempdir().unwrap();
    let path = config(root.path());
    let [unset, model] = overlap(&path, [&["unset", "response_language"], MODEL], || {});
    let saved = reopen(&path);
    if unset.status.success() {
        conflict(&model);
        assert!(saved.get("response_language").is_none());
        set_config(&path, "provider.model", "deepseek-v4-pro").unwrap();
    } else {
        conflict(&unset);
        assert!(model.status.success(), "{model:?}");
        assert_eq!(saved["provider"]["model"], "deepseek-v4-pro");
        unset_config(&path, "response_language").unwrap();
    }
    let saved = reopen(&path);
    assert!(saved.get("response_language").is_none());
    assert_eq!(saved["provider"]["model"], "deepseek-v4-pro");
}

#[test]
fn reads_follow_links_but_edits_preserve_both_the_link_and_target() {
    let root = tempfile::tempdir().unwrap();
    let path = config(root.path());
    let link = root.path().join("alias.json");
    symlink("config.json", &link).unwrap();
    let before = fs::read(&path).unwrap();
    assert_eq!(reopen(&link), reopen(&path));
    for result in [
        set_config(&link, "provider.model", "changed"),
        unset_config(&link, "response_language"),
    ] {
        let message = result.unwrap_err().to_string();
        assert!(message.contains("symbolic link"), "{message}");
    }
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("config.json"));
    assert_eq!(fs::read(&path).unwrap(), before);
    fs::remove_file(&path).unwrap();
    assert!(set_config(&link, "provider.model", "changed").is_err());
    assert!(link.is_symlink());
    assert!(!path.exists());
}

#[test]
fn a_link_substituted_after_read_is_not_replaced_even_with_identical_contents() {
    let root = tempfile::tempdir().unwrap();
    let path = config(root.path());
    let original = root.path().join("original.json");
    let before = fs::read(&path).unwrap();
    let [output] = overlap(&path, [MODEL], || {
        fs::rename(&path, &original).unwrap();
        symlink("original.json", &path).unwrap();
    });
    conflict(&output);
    assert_eq!(fs::read_link(&path).unwrap(), Path::new("original.json"));
    assert_eq!(fs::read(&original).unwrap(), before);
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
}

#[test]
fn a_link_at_the_temporary_name_is_neither_published_nor_removed() {
    let root = tempfile::tempdir().unwrap();
    let path = config(root.path());
    let before = fs::read(&path).unwrap();
    let [output] = overlap(&path, [MODEL], || {
        let staged = replacements(root.path()).next().unwrap();
        fs::remove_file(&staged).unwrap();
        symlink("other.json", &staged).unwrap();
    });
    conflict(&output);
    assert_eq!(fs::read(&path).unwrap(), before);
    let link = replacements(root.path()).next().unwrap();
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("other.json"));
}

#[test]
fn in_place_changes_to_staged_contents_or_permissions_abort_publication() {
    for change_mode in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let path = config(root.path());
        let before = fs::read(&path).unwrap();
        let [output] = overlap(&path, [MODEL], || {
            let staged = replacements(root.path()).next().unwrap();
            let original = staged.metadata().unwrap();
            if change_mode {
                fs::set_permissions(&staged, fs::Permissions::from_mode(0o666)).unwrap();
            } else {
                let text = fs::read_to_string(&staged).unwrap();
                assert!(text.contains("deepseek-v4-pro"));
                fs::write(&staged, text.replace("deepseek-v4-pro", "deepseek-v4-bad")).unwrap();
            }
            let updated = staged.metadata().unwrap();
            assert_eq!(updated.ino(), original.ino());
            assert_eq!(updated.len(), original.len());
        });
        conflict(&output);
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o640);
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }
}
