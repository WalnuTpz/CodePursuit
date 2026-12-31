use super::*;
use codepursuit::{
    BuiltinToolPolicy, SessionApproval, SessionRuntime, WORKSPACE_PATCH_OPERATION,
    WorkspaceInstructionPolicy,
};

const FILE: &str = "result.txt";
const AFTER: &str = "header\n修改完成\ntail";

fn edit_child(database: &Path, parent: &SessionId) -> (SessionId, String) {
    let mut journal = SqliteRuntimeJournal::open(database, parent.clone()).unwrap();
    let (task, descriptor) = grants::seed_coding_child(database, &mut journal);
    let child = SessionId::new(task.spec.child_session_id).unwrap();
    let root = journal.background_coding_root(child.as_str()).unwrap().spec;
    drop(journal);

    let suffix = child.as_str().strip_prefix("coding-").unwrap();
    let child_database = database
        .with_added_extension("coding-data")
        .join(format!("{suffix}.db"));
    let mut journal = SqliteRuntimeJournal::open(&child_database, child.clone()).unwrap();
    assert_eq!(journal.clear_follow_up_queue().unwrap(), 1);
    drop(journal);

    let workspace = Path::new(&root.owner_container_path).join(suffix);
    let file = workspace.join(FILE);
    fs::write(&file, "header\nbefore\ntail").unwrap();
    let mut runtime = SessionRuntime::open(
        child_database,
        workspace,
        child.clone(),
        WorkspaceId::new(root.workspace_id).unwrap(),
        &descriptor,
        BuiltinToolPolicy::IsolatedCodingChild,
        SessionApproval::AllowOnce,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap();
    let mut provider = scripted_tools::ScriptedProvider::default();
    provider.calls.push_back((
        WORKSPACE_PATCH_OPERATION,
        json!({
            "schema_version": 1, "path": FILE,
            "edits": [{"old_text": "before", "new_text": "修改完成"}]
        }),
    ));
    scripted_tools::run(&mut runtime, &mut provider);
    assert_eq!(fs::read(&file).unwrap(), AFTER.as_bytes());
    let [record] = runtime.projection().managed_mutations() else {
        panic!("expected one managed edit in the isolated child");
    };
    (child, record.mutation_id().as_str().to_owned())
}

#[test]
fn extract_restored_coding_edit_without_the_source_workspace_or_database() {
    let directory = TestDirectory::new();
    let base = directory.path();
    let source = base.join("source");
    let workspace = source.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let managed = ManagedWorkspace::open(
        &workspace,
        WorkspaceId::new("n18-backup-workspace").unwrap(),
    )
    .unwrap();
    let parent = SessionId::new("coding-parent").unwrap();
    let database = source.join("main.db");
    let config = source.join("config.json");
    seed_database(&database, parent.clone(), &managed, b"parent", false);
    write_config(&config, &database, &workspace, &parent);
    let (child, expected_id) = edit_child(&database, &parent);

    // A second database has the same parent Session ID but no grant for this child.
    let other = base.join("other.db");
    let other_config = base.join("other.json");
    seed_database(&other, parent.clone(), &managed, b"other", false);
    write_config(&other_config, &other, &workspace, &parent);
    drop(managed);

    let backup = base.join("backup");
    backup_data(&config, &backup).unwrap();
    fs::rename(&source, base.join("offline")).unwrap();
    let restored = base.join("restored");
    let config = restore_data(&backup, &restored).unwrap().config_path;
    fs::rename(backup, base.join("offline-backup")).unwrap();

    let listing = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["changes", "--config"])
        .arg(&config)
        .args(["--history", "--coding", child.as_str(), "--json"])
        .output()
        .unwrap();
    assert!(listing.status.success(), "{listing:?}");
    let listing: serde_json::Value = serde_json::from_slice(&listing.stdout).unwrap();
    assert_eq!(listing["paths"], json!([FILE]));

    let changes = |config: &Path| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_codepursuit"));
        command
            .args(["changes", "--config"])
            .arg(config)
            .args(["--history", "--coding", child.as_str()])
            .args(["--path", FILE, "--json"])
            .env_remove("CODEPURSUIT_N18_UNUSED_CREDENTIAL");
        command
    };
    let output = changes(&config).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let history: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let entry = &history["managed_history"][0];
    assert_eq!(entry["path"], FILE);
    let id = entry["mutation_id"].as_str().unwrap();
    assert_eq!(id, expected_id);
    let save = |config: &Path, destination: &Path| {
        changes(config)
            .args(["--mutation", id, "--save"])
            .arg(destination)
            .arg(parent.as_str())
            .output()
            .unwrap()
    };
    let saved = base.join("saved.txt");
    let output = save(&config, &saved);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read(&saved).unwrap(), AFTER.as_bytes());
    assert_eq!(fs::metadata(&saved).unwrap().mode() & 0o777, 0o600);
    let reference = base.join("reference");
    fs::create_dir(&reference).unwrap();
    let mut document: serde_json::Value =
        serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    document["reference_directories"] = json!({"docs": reference});
    fs::write(&config, document.to_string()).unwrap();
    let original = base.join("offline/workspace");
    let mode = fs::metadata(&original).unwrap().mode();
    fs::set_permissions(&original, fs::Permissions::from_mode(mode ^ 0o040)).unwrap();
    for directory in [
        "offline/workspace",
        "offline/main.db.coding-roots",
        "offline/main.db.cas/objects",
        "reference",
    ] {
        let target = base.join(directory).join("must-not-write");
        assert!(!save(&config, &target).status.success());
        assert!(!target.exists());
    }
    fs::write(&saved, b"manual edit").unwrap();
    assert!(!save(&config, &saved).status.success());
    assert_eq!(fs::read(&saved).unwrap(), b"manual edit");

    // The child database and its CAS are present, so the missing grant matters.
    fs::rename(
        restored.join("data/main.db.coding-data"),
        other.with_added_extension("coding-data"),
    )
    .unwrap();
    let denied = base.join("denied.txt");
    assert!(!changes(&other_config).output().unwrap().status.success());
    assert!(!save(&other_config, &denied).status.success());
    assert!(!denied.try_exists().unwrap());
    assert!(!source.try_exists().unwrap());
}
