use super::*;
use codepursuit::WORKSPACE_PATCH_OPERATION;
use codepursuit_core::{ContextFragmentContent, ProviderRequest, WorkspaceRootBindingV1};
use serde_json::Value;

const SOURCE: &str = "before-move";
const FORK: &str = "after-move";
const PRIOR: &str = "The project notes need a status update.";
const CONTINUED: &str = "Updated the notes in the project copy.";

fn workspaces(linked: bool) -> &'static [&'static str] {
    if linked {
        &["project", "linked"]
    } else {
        &["project"]
    }
}

fn source_binding(database: &Path) -> (SessionDescriptor, Vec<WorkspaceRootBindingV1>) {
    let id = SessionId::new(SOURCE).unwrap();
    (
        SqliteRuntimeJournal::read_session_descriptor(database, id.clone()).unwrap(),
        SqliteRuntimeJournal::read_session_workspace_bindings(database, &id).unwrap(),
    )
}

fn offline_backup(root: &Path, linked: bool) -> (SessionDescriptor, Vec<WorkspaceRootBindingV1>) {
    offline_backup_with(root, linked, |_| {})
}

fn offline_backup_with(
    root: &Path,
    linked: bool,
    before_backup: impl FnOnce(&Path),
) -> (SessionDescriptor, Vec<WorkspaceRootBindingV1>) {
    let source = root.join("source");
    let database = source.join("main.db");
    let config = source.join("config.json");
    for &name in workspaces(linked) {
        let original = source.join(name);
        let copy = root.join(name);
        fs::create_dir_all(&original).unwrap();
        fs::create_dir(&copy).unwrap();
        fs::write(original.join("notes.txt"), name).unwrap();
        fs::copy(original.join("notes.txt"), copy.join("notes.txt")).unwrap();
    }
    let mut document = json!({
        "schema_version": 2, "database_path": database, "session_id": SOURCE,
        "workspace_id": "project", "workspace_root": source.join("project"),
        "provider": {
            "kind": "custom", "api_surface": "chat_completions",
            "origin": "http://127.0.0.1:1", "base_path": "/v1",
            "destination_fingerprint": "n18-local", "account_profile": null,
            "api_revision": "fixture", "model": "scripted-no-network",
            "transport_options_fingerprint": "n18-local"
        },
        "builtin_policy": "coding", "approval_policy": "auto",
        "instruction_policy": "disabled", "egress": {"expires_at_unix_ms": u64::MAX}
    });
    if linked {
        document["linked_workspace"] =
            json!({"workspace_id": "linked", "root": source.join("linked")});
    }
    let text = document.to_string();
    fs::write(&config, &text).unwrap();
    let product = Product::open_or_create(
        ProductConfig::from_json(&text).unwrap(),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    record_answer(product, PRIOR);
    before_backup(&database);
    let binding = source_binding(&database);
    backup_data(&config, &source.join("backup")).unwrap();
    // Move the database, CAS, both roots and the archive in one operation.
    fs::rename(source, root.join("offline")).unwrap();
    binding
}

fn record_answer(mut product: Product, answer: &'static str) -> String {
    let mut provider = scripted_tools::ScriptedProvider {
        final_text: Some(answer),
        ..Default::default()
    };
    scripted_tools::run(product.parts_mut().0, &mut provider);
    product
        .parts_mut()
        .0
        .projection()
        .session_id()
        .as_str()
        .to_owned()
}

fn restore(root: &Path, project: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_codepursuit"));
    command
        .args(["restore", "--from"])
        .arg(root.join("offline/backup"))
        .arg("--output")
        .arg(root.join("restored"))
        .arg("--project-copy")
        .arg(project)
        .args(["--session", SOURCE, "--as", FORK]);
    command
}

fn answers(config: &Path, session: &str) -> Vec<String> {
    let output = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["inspect", "--config"])
        .arg(config)
        .args(["--json", session])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let view: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(view["session_id"], session);
    view["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| &item["content"])
        .filter(|content| content["kind"] == "assistant")
        .map(|content| content["value"]["text"].as_str().unwrap().to_owned())
        .collect()
}

fn resume_copy(linked: bool) {
    let directory = TestDirectory::new();
    let root = directory.path();
    let prior_binding = offline_backup(root, linked);
    let original = root.join("offline/main.db");
    let original_bytes = fs::read(&original).unwrap();
    let nested = root.join("project/assets");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("marker-v1"), "project asset").unwrap();
    let mut command = restore(root, &root.join("project"));
    if linked {
        command.arg("--linked-copy").arg(root.join("linked"));
    }
    let output = command.arg("--json").output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let path = root.join("restored/config.json");
    assert_eq!(report["config_path"], json!(path));
    assert_eq!(report["sessions"], 2);
    fs::rename(root.join("offline/backup"), root.join("offline/detached")).unwrap();

    let config = ProductConfig::from_json(&fs::read_to_string(&path).unwrap()).unwrap();
    let fork = SessionId::new(FORK).unwrap();
    let database = root.join("restored/data/main.db");
    assert_eq!(config.database_path(), database);
    assert_eq!(config.session_id(), &fork);
    assert_eq!(config.workspace_root(), root.join("project"));
    assert_eq!(
        config.linked_workspace().map(|(_, path)| path.to_owned()),
        linked.then(|| root.join("linked"))
    );
    let journal = SqliteRuntimeJournal::open_read_only(&database, fork.clone()).unwrap();
    assert_eq!(
        journal.lineage().unwrap().parent_session_id().as_str(),
        SOURCE
    );
    assert_eq!(
        journal.session_descriptor().unwrap().provider_target(),
        prior_binding.0.provider_target()
    );
    drop(journal);
    let preflight = config.resume_preflight(&fork).unwrap();
    assert!(
        preflight.is_compatible() && preflight.credential_ready(),
        "{preflight:?}"
    );
    assert_eq!(answers(&path, SOURCE), [PRIOR]);
    assert_eq!(answers(&path, FORK), [PRIOR]);

    let mut product =
        Product::open_existing(config, fork, ProcessCancellation::default(), |_| {}).unwrap();
    let mut provider = scripted_tools::ScriptedProvider {
        final_text: Some(CONTINUED),
        ..Default::default()
    };
    for &name in workspaces(linked) {
        provider.calls.push_back((
            WORKSPACE_PATCH_OPERATION,
            json!({
                "workspace_id": name, "path": "notes.txt",
                "edits": [{"old_text": name, "new_text": format!("{name} resumed")}]
            }),
        ));
    }
    let (_, diagnostics) = scripted_tools::run(product.parts_mut().0, &mut provider);
    drop(product);
    let ProviderRequest::Start { context, .. } = &provider.requests[0] else {
        panic!("expected a new turn with the inherited conversation");
    };
    assert!(context.fragments().iter().any(|fragment| matches!(
        fragment.content(), ContextFragmentContent::AssistantMessage { text, .. } if text == PRIOR
    )));
    for &name in workspaces(linked) {
        let notes = root.join(name).join("notes.txt");
        let original = root.join("offline").join(name).join("notes.txt");
        assert_eq!(
            fs::read_to_string(notes).unwrap(),
            format!("{name} resumed"),
            "{diagnostics}"
        );
        assert_eq!(fs::read_to_string(original).unwrap(), name);
    }
    assert_eq!(answers(&path, SOURCE), [PRIOR]);
    assert_eq!(answers(&path, FORK), [PRIOR, CONTINUED]);
    assert_eq!(source_binding(&database), prior_binding);
    assert!(fs::read(original).unwrap() == original_bytes);
    assert!(!root.join("source").try_exists().unwrap());
}

#[test]
fn backup_warns_about_unverified_references_without_printing_private_paths() {
    let directory = TestDirectory::new();
    let root = directory.path();
    offline_backup_with(root, false, |_| {
        let refs = root.join("private-reference-marker");
        let nested = refs.join("nested");
        fs::create_dir_all(&nested).unwrap();
        let mut config: Value =
            serde_json::from_slice(&fs::read(root.join("source/config.json")).unwrap()).unwrap();
        config["reference_directories"] = json!({"one": refs, "two": nested});
        let path = root.join("overlap.json");
        fs::write(&path, config.to_string()).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
            .args(["backup", "--config"])
            .arg(path)
            .arg("--output")
            .arg(root.join("history"))
            .arg("--json")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["sessions"], 1);
        let warning = String::from_utf8(output.stderr).unwrap();
        assert!(!warning.contains("private-reference-marker"), "{warning}");
        assert!(!warning.contains(root.to_str().unwrap()), "{warning}");
        assert!(
            warning.contains("reference directories") && warning.contains("--project-copy"),
            "{warning}"
        );
    });
}

#[test]
fn mixed_config_backup_identifies_history_only_sessions_and_each_copy_can_continue() {
    let mut newer = String::new();
    const RECENT: &str = "Review the release notes.";
    let directory = TestDirectory::new();
    let root = directory.path();
    offline_backup_with(root, false, |_| {
        let source = root.join("source");
        let mut config: Value =
            serde_json::from_slice(&fs::read(source.join("config.json")).unwrap()).unwrap();
        config["instruction_policy"] = json!("agents");
        let product = Product::create_new(
            ProductConfig::from_json(&config.to_string()).unwrap(),
            ProcessCancellation::default(),
            |_| {},
        )
        .unwrap();
        newer = record_answer(product, RECENT);
        // A different startup model on the same connection is compatible.
        config["provider"]["model"] = json!("other-default");
        let path = source.join("new.json");
        fs::write(&path, config.to_string()).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
            .args(["backup", "--config"])
            .arg(path)
            .arg("--output")
            .arg(root.join("new-backup"))
            .arg("--json")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["sessions"], 2);
        let warning = String::from_utf8(output.stderr).unwrap();
        assert!(
            warning.contains(SOURCE)
                && warning.contains("history only")
                && warning.contains("instruction_policy"),
            "{warning:?}"
        );
        assert!(
            warning.contains("backup --config") && !warning.contains(&newer),
            "{warning}"
        );
        assert!(!warning.contains(PRIOR) && !warning.contains("127.0.0.1"));
    });

    let new_backup = root.join("new-backup");
    let old_backup = root.join("offline/backup");
    let project = root.join("project");
    let rebound = |backup: &Path, session: &str, copy: &Path, output: &Path| {
        Command::new(env!("CARGO_BIN_EXE_codepursuit"))
            .args(["restore", "--from"])
            .arg(backup)
            .arg("--output")
            .arg(output)
            .arg("--project-copy")
            .arg(copy)
            .args(["--session", session, "--as", FORK])
            .output()
            .unwrap()
    };
    let rejected = root.join("rejected");
    let failed = rebound(&new_backup, SOURCE, &project, &rejected);
    assert_eq!(failed.status.code(), Some(3), "{failed:?}");
    assert!(!rejected.exists());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("--project-copy"));

    let second = root.join("second-copy");
    fs::create_dir(&second).unwrap();
    fs::copy(project.join("notes.txt"), second.join("notes.txt")).unwrap();
    for (backup, session, copy, prior) in [
        (old_backup, SOURCE, project, PRIOR),
        (new_backup, newer.as_str(), second, RECENT),
    ] {
        let output = root.join(session);
        let restored = rebound(&backup, session, &copy, &output);
        assert!(restored.status.success(), "{restored:?}");
        let path = output.join("config.json");
        assert_eq!(answers(&path, SOURCE), [PRIOR]);
        assert_eq!(answers(&path, &newer), [RECENT]);
        let config = ProductConfig::from_json(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(config.workspace_root(), copy);
        let product = Product::open_existing(
            config,
            SessionId::new(FORK).unwrap(),
            ProcessCancellation::default(),
            |_| {},
        )
        .unwrap();
        record_answer(product, CONTINUED);
        assert_eq!(answers(&path, FORK), [prior, CONTINUED]);
        assert_eq!(answers(&path, session), [prior]);
    }
    assert!(!root.join("source").exists());
}

#[test]
fn restore_forks_history_and_resumes_in_the_independent_project() {
    resume_copy(false);
}

#[test]
fn restore_rebinds_both_writable_roots_for_resume() {
    resume_copy(true);
}

fn assert_blocked(root: &Path, project: &Path) -> String {
    let output = restore(root, project).output().unwrap();
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(!root.join("restored").try_exists().unwrap());
    String::from_utf8(output.stderr).unwrap()
}

#[test]
fn restore_rejects_the_original_path_and_the_renamed_original_directory() {
    let directory = TestDirectory::new();
    let root = directory.path();
    offline_backup(root, false);
    assert_blocked(root, &root.join("offline/project"));
    fs::create_dir(root.join("offline/project/inside")).unwrap();
    assert_blocked(root, &root.join("offline/project/inside"));
    let same_path = root.join("source/project");
    fs::create_dir_all(&same_path).unwrap();
    fs::copy(root.join("project/notes.txt"), same_path.join("notes.txt")).unwrap();
    assert_blocked(root, &same_path);
}

#[test]
fn restore_cannot_claim_a_moved_isolated_coding_workspace_as_a_copy() {
    let directory = TestDirectory::new();
    let root = directory.path();
    let mut saved = PathBuf::new();
    offline_backup_with(root, false, |database| {
        let mut journal =
            SqliteRuntimeJournal::open(database, SessionId::new(SOURCE).unwrap()).unwrap();
        let (task, _) = grants::seed_coding_child(database, &mut journal);
        let suffix = task.spec.child_session_id.strip_prefix("coding-").unwrap();
        saved = root.join("offline/main.db.coding-roots").join(suffix);
    });
    let nested = saved.join("unadopted");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("notes.txt"), b"original").unwrap();
    assert_blocked(root, &saved);
    assert_blocked(root, &nested);
    assert_eq!(fs::read(nested.join("notes.txt")).unwrap(), b"original");
}

#[test]
fn restore_never_publishes_data_inside_a_moved_original_workspace() {
    let directory = TestDirectory::new();
    let root = directory.path();
    offline_backup(root, true);
    for name in ["project", "linked", "main.db.cas/objects"] {
        let output = root.join("offline").join(name).join("new-parent/restored");
        assert!(restore_data(&root.join("offline/backup"), &output).is_err());
        assert!(!output.parent().unwrap().exists());
    }
}

#[test]
fn restore_cannot_use_the_original_cas_as_a_writable_project() {
    let directory = TestDirectory::new();
    let root = directory.path();
    offline_backup(root, false);
    let moved = root.join("offline/main.db.cas");
    assert_blocked(root, &moved);
    assert_blocked(root, &moved.join("objects"));
    fs::rename(root.join("offline"), root.join("source")).unwrap();
    fs::create_dir(root.join("offline")).unwrap();
    fs::rename(root.join("source/backup"), root.join("offline/backup")).unwrap();
    let cas = root.join("source/main.db.cas");
    assert!(cas.join("marker-v1").is_file());
    assert_blocked(root, &cas);
}

#[test]
fn restore_rejects_a_copy_containing_a_moved_original_workspace() {
    let directory = TestDirectory::new();
    let root = directory.path();
    offline_backup(root, false);
    let copy = root.join("project");
    let nested = copy.join("old");
    fs::rename(root.join("offline/project"), &nested).unwrap();
    assert_blocked(root, &copy);
    assert_eq!(fs::read(nested.join("notes.txt")).unwrap(), b"project");
}

#[test]
fn restore_requires_a_copy_of_the_linked_workspace_before_publication() {
    let directory = TestDirectory::new();
    let root = directory.path();
    offline_backup(root, true);
    let error = assert_blocked(root, &root.join("project"));
    assert!(error.contains("--linked-copy"), "{error}");
}

#[test]
fn restore_does_not_need_permission_to_enter_the_original_project() {
    let directory = TestDirectory::new();
    let root = directory.path();
    offline_backup(root, false);
    let source = root.join("source");
    fs::rename(root.join("offline"), &source).unwrap();
    fs::create_dir(root.join("offline")).unwrap();
    fs::rename(source.join("backup"), root.join("offline/backup")).unwrap();
    let previous = fs::metadata(&source).unwrap().permissions();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o000)).unwrap();
    let result = restore(root, &root.join("project")).arg("--json").output();
    fs::set_permissions(&source, previous).unwrap();
    let output = result.unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(answers(&root.join("restored/config.json"), FORK), [PRIOR]);
}
