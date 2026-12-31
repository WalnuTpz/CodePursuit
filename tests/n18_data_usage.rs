use codepursuit::{DataUsageError, Product, ProductConfig, data_usage};
use codepursuit_platform::ProcessCancellation;
use serde_json::json;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const CHILD_MARKER: &str = "CODEPURSUIT_N18_DATA_USAGE_CHILD";
const TEST_CREDENTIAL: &str = "CODEPURSUIT_N18_DATA_USAGE_CREDENTIAL";

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-n18-data-usage-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn entry<'a>(
    report: &'a codepursuit::DataUsageReport,
    kind: &str,
) -> &'a codepursuit::DataUsageEntry {
    report
        .entries
        .iter()
        .find(|entry| entry.kind == kind)
        .unwrap()
}

fn run_as_child(test_name: &str) -> bool {
    if std::env::var(CHILD_MARKER).as_deref() == Ok("1") {
        return true;
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args([test_name, "--exact", "--nocapture"])
        .env(CHILD_MARKER, "1")
        .env(TEST_CREDENTIAL, "local-fixture-only")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

#[test]
fn usage_excludes_an_old_workspace_even_for_extensionless_databases() {
    let fixture = Fixture::new();
    let database = fixture.path().join("main");
    fs::write(&database, b"db").unwrap();
    let legacy = fixture.path().join("main.coding-workspaces");
    fs::create_dir(&legacy).unwrap();
    fs::write(legacy.join("file"), b"legacy bytes").unwrap();
    let report = data_usage(&database).unwrap();
    assert_eq!(entry(&report, "coding_roots").bytes, 0);
    assert_eq!(fs::read(legacy.join("file")).unwrap(), b"legacy bytes");
}

#[test]
fn usage_includes_coding_roots_without_following_links_or_opening_fifos() {
    use rustix::fs::{CWD, Mode, mkfifoat};
    use std::os::unix::fs::FileTypeExt;

    let fixture = Fixture::new();
    let database = fixture.path().join("main.db");
    let old_files: &[(&str, &[u8])] = &[
        ("main.db", b"d"),
        ("main.db.cas/objects/nested/blob", b"ca"),
        ("main.db.research-data/child.db", b"res"),
        ("main.db.coding-data/child.db", b"code"),
        ("main.db-wal", b"12345"),
        ("main.db-shm", b"123456"),
        ("main.db-journal", b"1234567"),
        ("main.db.owner.lock", b"12345678"),
    ];
    for (relative, contents) in old_files {
        let path = fixture.path().join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    let coding_roots = database.with_added_extension("coding-roots");
    let workspace = coding_roots.join("child-001");
    let pack = workspace.join(".git/objects/pack/pack-test.pack");
    let source = workspace.join("src/main.rs");
    fs::create_dir_all(pack.parent().unwrap()).unwrap();
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    let pack_contents = b"pack bytes";
    let source_contents = b"fn main() {}\n";
    fs::write(&pack, pack_contents).unwrap();
    fs::write(&source, source_contents).unwrap();

    let outside = fixture.path().join("outside");
    fs::create_dir(&outside).unwrap();
    let outside_file = outside.join("reference.txt");
    let outside_contents = b"reference outside the coding workspace";
    fs::write(&outside_file, outside_contents).unwrap();
    let link = workspace.join("reference");
    symlink(&outside, &link).unwrap();
    let link_metadata = fs::symlink_metadata(&link).unwrap();
    assert!(link_metadata.file_type().is_symlink());

    let fifo = workspace.join("local-pipe");
    mkfifoat(CWD, &fifo, Mode::RUSR | Mode::WUSR).unwrap();
    let fifo_metadata = fs::symlink_metadata(&fifo).unwrap();
    assert!(fifo_metadata.file_type().is_fifo());

    let report = data_usage(&database).unwrap();
    assert_eq!(report.database_path, database);
    assert_eq!(
        report
            .entries
            .iter()
            .take(8)
            .map(|entry| (entry.kind, entry.files, entry.bytes))
            .collect::<Vec<_>>(),
        [
            ("database", 1, 1),
            ("cas", 1, 2),
            ("research", 1, 3),
            ("coding", 1, 4),
            ("wal", 1, 5),
            ("shm", 1, 6),
            ("journal", 1, 7),
            ("owner_lock", 1, 8),
        ]
    );
    for (relative, contents) in old_files {
        assert_eq!(
            fs::read(fixture.path().join(relative)).unwrap().as_slice(),
            *contents
        );
    }
    assert_eq!(fs::read(&pack).unwrap(), pack_contents);
    assert_eq!(fs::read(&source).unwrap(), source_contents);
    assert_eq!(fs::read(&outside_file).unwrap(), outside_contents);
    assert_eq!(fs::read_link(&link).unwrap(), outside);
    assert_eq!(
        fs::symlink_metadata(&link).unwrap().len(),
        link_metadata.len()
    );
    assert!(fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo());

    let roots_entry = report
        .entries
        .get(8)
        .expect("coding_roots must follow the original eight usage categories");
    let root_bytes = pack_contents.len() as u64
        + source_contents.len() as u64
        + link_metadata.len()
        + fifo_metadata.len();
    assert_eq!(roots_entry.kind, "coding_roots");
    assert_eq!(roots_entry.path, coding_roots);
    assert_eq!((roots_entry.files, roots_entry.bytes), (4, root_bytes));
    assert_eq!(report.entries.len(), 9);
    assert_eq!(
        (report.total_files, report.total_bytes),
        (12, 36 + root_bytes)
    );

    let saved_roots = fixture.path().join("saved-coding-workspaces");
    fs::rename(&coding_roots, saved_roots).unwrap();
    symlink(&outside, &coding_roots).unwrap();
    assert!(matches!(
        data_usage(&database),
        Err(DataUsageError::Io { path, .. }) if path == coding_roots
    ));
    assert_eq!(fs::read(&outside_file).unwrap(), outside_contents);
}

#[test]
fn measures_the_configured_file_group_without_writes_or_owner_locking() {
    if !run_as_child("measures_the_configured_file_group_without_writes_or_owner_locking") {
        return;
    }
    let fixture = Fixture::new();
    let database = fixture.path().join("main.db");
    fs::write(&database, b"db-bytes").unwrap();

    let cas = fixture.path().join("main.db.cas");
    fs::create_dir_all(cas.join("objects/nested")).unwrap();
    fs::write(cas.join("objects/nested/blob"), b"blob").unwrap();
    fs::write(cas.join("unknown-file"), b"unknown").unwrap();

    let research = fixture.path().join("main.db.research-data");
    fs::create_dir_all(research.join("child")).unwrap();
    fs::write(research.join("child/child.db"), b"child").unwrap();
    fs::write(research.join("child/child.db-wal"), b"wal").unwrap();
    fs::write(research.join("child/notes"), b"x").unwrap();

    let coding = fixture.path().join("main.db.coding-data");
    fs::create_dir_all(coding.join("nested")).unwrap();
    fs::write(coding.join("nested/source.rs"), b"coding").unwrap();

    for (suffix, contents) in [
        ("-wal", b"wal".as_slice()),
        ("-shm", b"shm??".as_slice()),
        ("-journal", b"journal".as_slice()),
        (".owner.lock", b"lock".as_slice()),
    ] {
        let mut name = database.file_name().unwrap().to_os_string();
        name.push(suffix);
        fs::write(fixture.path().join(name), contents).unwrap();
    }

    let report = data_usage(&database).unwrap();
    assert_eq!(report.database_path, database);
    assert_eq!(
        report
            .entries
            .iter()
            .map(|entry| entry.kind)
            .collect::<Vec<_>>(),
        [
            "database",
            "cas",
            "research",
            "coding",
            "wal",
            "shm",
            "journal",
            "owner_lock",
            "coding_roots"
        ]
    );
    assert_eq!(
        (
            entry(&report, "database").files,
            entry(&report, "database").bytes
        ),
        (1, 8)
    );
    assert_eq!(
        (entry(&report, "cas").files, entry(&report, "cas").bytes),
        (2, 11)
    );
    assert_eq!(
        (
            entry(&report, "research").files,
            entry(&report, "research").bytes
        ),
        (3, 9)
    );
    assert_eq!(
        (
            entry(&report, "coding").files,
            entry(&report, "coding").bytes
        ),
        (1, 6)
    );
    assert_eq!(report.total_files, 11);
    assert_eq!(report.total_bytes, 53);
    let json = serde_json::to_value(&report).unwrap();
    assert!(json["total_bytes"].is_number());
    assert_eq!(json["entries"][1]["kind"], "cas");
    assert_eq!(json["entries"][8]["kind"], "coding_roots");

    let missing = fixture.path().join("missing.db");
    let missing_report = data_usage(&missing).unwrap();
    assert_eq!(missing_report.total_files, 0);
    assert_eq!(missing_report.total_bytes, 0);
    let missing_coding_roots = missing.with_added_extension("coding-roots");
    let missing_roots_entry = entry(&missing_report, "coding_roots");
    assert_eq!(missing_roots_entry.path, missing_coding_roots);
    assert_eq!(
        (missing_roots_entry.files, missing_roots_entry.bytes),
        (0, 0)
    );
    for missing_path in [
        missing.clone(),
        fixture.path().join("missing.db.cas"),
        fixture.path().join("missing.db.research-data"),
        fixture.path().join("missing.db.coding-data"),
        fixture.path().join("missing.db-wal"),
        fixture.path().join("missing.db-shm"),
        fixture.path().join("missing.db-journal"),
        fixture.path().join("missing.db.owner.lock"),
        missing_coding_roots,
    ] {
        assert!(!missing_path.exists(), "created {}", missing_path.display());
    }

    let external = fixture.path().join("external-target");
    fs::write(&external, b"outside").unwrap();
    symlink(&external, cas.join("objects/nested/external-link")).unwrap();
    assert!(matches!(
        data_usage(&database),
        Err(DataUsageError::UnsafeEntry(path)) if path.ends_with("external-link")
    ));

    let workspace = fixture.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let owned_database = fixture.path().join("owned.db");
    let config = ProductConfig::from_json(
        &json!({
            "schema_version": 2,
            "database_path": owned_database,
            "workspace_root": workspace,
            "session_id": "n18-usage-owner-session",
            "workspace_id": "n18-usage-owner-workspace",
            "provider": {
                "kind": "openai",
                "origin": "https://provider.invalid",
                "base_path": "/v1",
                "destination_fingerprint": "n18-usage-fixture",
                "api_revision": "fixture",
                "model": "n18-usage-fixture-model",
                "transport_options_fingerprint": "n18-usage-fixture-transport",
                "credential_env": TEST_CREDENTIAL
            },
            "builtin_policy": "read_only",
            "approval_policy": "deny",
            "instruction_policy": "disabled",
            "egress": { "expires_at_unix_ms": u64::MAX }
        })
        .to_string(),
    )
    .unwrap();
    let product = Product::open_or_create(config, ProcessCancellation::default(), |_| {}).unwrap();
    let owned_report = data_usage(&owned_database).unwrap();
    assert_eq!(entry(&owned_report, "database").files, 1);
    assert_eq!(entry(&owned_report, "owner_lock").files, 1);
    assert!(owned_report.total_bytes >= entry(&owned_report, "database").bytes);
    drop(product);
}
