use codepursuit_protocol::SessionId;
use codepursuit_storage::{SqliteJournalError, SqliteRuntimeJournal, backup_database};
use std::env;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

#[test]
fn database_and_sidecars_stay_private_in_an_existing_directory() {
    const CHILD: &str = "CODEPURSUIT_PRIVATE_DATABASE_CHILD";
    if env::var_os(CHILD).is_none() {
        let status = Command::new("/bin/sh")
            .args(["-c", r#"umask 022 && exec "$0" --nocapture --exact "$1""#])
            .arg(env::current_exe().unwrap())
            .arg("database_and_sidecars_stay_private_in_an_existing_directory")
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }

    let directory = TempDir::new().unwrap();
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755)).unwrap();
    let database = directory.path().join("session.db");
    let check_permissions = || {
        for name in ["session.db", "session.db-wal", "session.db-shm"] {
            let path = directory.path().join(name);
            if path != database && !path.try_exists().unwrap() {
                continue;
            }
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o066, 0, "{name} has mode {mode:o}");
        }
    };

    let session = SessionId::new("private-database").unwrap();
    let mut journal = SqliteRuntimeJournal::create(&database, session.clone()).unwrap();
    journal
        .save_input_draft("private draft".to_owned(), Vec::new())
        .unwrap();
    check_permissions();

    let backup = directory.path().join("backup.db");
    backup_database(&database, &backup).unwrap();
    assert_eq!(backup.metadata().unwrap().mode() & 0o777, 0o600);
    for name in ["backup.db-wal", "backup.db-shm", "backup.db-journal"] {
        assert!(!directory.path().join(name).try_exists().unwrap(), "{name}");
    }
    drop(journal);

    let reopened = SqliteRuntimeJournal::open(&database, session).unwrap();
    assert_eq!(
        reopened.input_draft().unwrap().unwrap().input,
        "private draft"
    );
    check_permissions();
}

fn check_writers(mut check: impl FnMut(&str, &dyn Fn(&Path) -> Result<(), SqliteJournalError>)) {
    let directory = TempDir::new().unwrap();
    let source = directory.path().join("source.db");
    let session = SessionId::new("source").unwrap();
    let mut journal = SqliteRuntimeJournal::create(&source, session.clone()).unwrap();
    journal
        .save_input_draft("keep me".to_owned(), vec![])
        .unwrap();

    check("create", &|path| {
        SqliteRuntimeJournal::create(path, session.clone()).map(drop)
    });
    check("backup", &|path| backup_database(&source, path));
    assert_eq!(journal.input_draft().unwrap().unwrap().input, "keep me");
}

#[test]
fn create_and_backup_preserve_existing_database_files() {
    let mut failures = Vec::new();
    check_writers(|operation, write| {
        for suffix in ["", "-wal", "-journal", "-shm"] {
            for link in [None, Some("original"), Some("missing")] {
                let target = TempDir::new().unwrap();
                let database = target.path().join("session.db");
                let existing = target.path().join(format!("session.db{suffix}"));
                let original = target.path().join("original");
                fs::write(&original, b"original data").unwrap();
                if let Some(name) = link {
                    symlink(name, &existing).unwrap();
                } else {
                    fs::rename(&original, &existing).unwrap();
                }
                let inode = existing.symlink_metadata().unwrap().ino();
                let result = write(&database);
                let data = if link.is_some() { &original } else { &existing };
                let intact = existing.symlink_metadata().is_ok_and(|m| m.ino() == inode)
                    && link.is_none_or(|name| {
                        fs::read_link(&existing).is_ok_and(|path| path == Path::new(name))
                    })
                    && fs::read(data).is_ok_and(|bytes| bytes == b"original data")
                    && !target.path().join("missing").try_exists().unwrap();
                let main_present = database.symlink_metadata().is_ok();
                if !matches!(&result, Err(SqliteJournalError::DatabaseAlreadyExists { path }) if path == &existing)
                    || !intact
                    || main_present != suffix.is_empty()
                {
                    failures.push(format!(
                        "{operation} session.db{suffix} link={link:?} {result:?} \
                         intact={intact} main_present={main_present}"
                    ));
                }
            }
        }
    });
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn failed_sqlite_open_removes_only_the_new_empty_database() {
    let directory = TempDir::new().unwrap();
    let mut parent = directory.path().canonicalize().unwrap();
    // The Unix VFS needs room to append its journal suffix to an absolute path.
    while parent.as_os_str().len() + 200 < 505 {
        parent.push("d".repeat(180));
    }
    fs::create_dir_all(&parent).unwrap();
    let mut failures = Vec::new();
    check_writers(|operation, write| {
        let database = parent.join(format!(
            "{operation}{}",
            "x".repeat(505 - parent.as_os_str().len() - 1 - operation.len())
        ));
        assert_eq!(database.as_os_str().len(), 505);
        let result = write(&database);
        assert!(
            matches!(result, Err(SqliteJournalError::Sqlite { .. })),
            "{operation} {result:?}"
        );
        if database.try_exists().unwrap() {
            failures.push(format!(
                "{operation} {result:?} left {} bytes",
                database.metadata().unwrap().len()
            ));
        }

        fs::write(&database, b"").unwrap();
        let inode = database.metadata().unwrap().ino();
        assert!(
            matches!(write(&database), Err(SqliteJournalError::DatabaseAlreadyExists { path }) if path == database)
        );
        assert_eq!(database.metadata().unwrap().ino(), inode);
        assert_eq!(fs::read(&database).unwrap(), b"");
    });
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn readonly_initialization_does_not_leave_an_empty_database() {
    const CHILD: &str = "CODEPURSUIT_READONLY_DATABASE_TEST_DIR";
    let session = SessionId::new("readonly-creation").unwrap();
    if let Some(directory) = env::var_os(CHILD) {
        let directory = Path::new(&directory);
        let database = directory.join("new.db");
        let backup = directory.join("backup.db");
        let create = SqliteRuntimeJournal::create(&database, session).map(drop);
        let copy = backup_database(&directory.join("source.db"), &backup);
        for (path, result) in [(backup, copy), (database, create)] {
            if let Err(error) = result {
                assert!(
                    matches!(error, SqliteJournalError::Sqlite { .. }),
                    "{error}"
                );
                assert!(
                    !path.try_exists().unwrap(),
                    "{} failed with {error} and left {:?}",
                    path.display(),
                    path.metadata()
                        .map(|m| (format!("{:o}", m.mode() & 0o777), m.len()))
                );
            } else {
                // A privileged test runner can still write a 0400 file.
                let metadata = path.metadata().unwrap();
                assert_eq!(metadata.mode() & 0o777, 0o400);
                assert!(metadata.len() > 0);
            }
        }
        return;
    }

    // Create the writable parent and backup source before masking out owner writes.
    let directory = TempDir::new().unwrap();
    let source = directory.path().join("source.db");
    let journal = SqliteRuntimeJournal::create(&source, session.clone()).unwrap();
    let status = Command::new("/bin/sh")
        .args(["-c", r#"umask 0277 && exec "$0" --nocapture --exact "$1""#])
        .arg(env::current_exe().unwrap())
        .arg("readonly_initialization_does_not_leave_an_empty_database")
        .env(CHILD, directory.path())
        .status()
        .unwrap();
    assert!(status.success());
    let database = directory.path().join("new.db");
    if !database.try_exists().unwrap() {
        SqliteRuntimeJournal::create(&database, session).unwrap();
    }
    let backup = directory.path().join("backup.db");
    if !backup.try_exists().unwrap() {
        backup_database(&source, &backup).unwrap();
    }
    drop(journal);
}
