use super::*;
use rustix::io::Errno;

// Only the CLI subprocess gets this restriction. Keep stdout and stderr available
// so a failed staging write must still produce the command's actual diagnostic.
const NO_SPACE_ON_WRITE: &str = r#"
import ctypes, errno, os, struct, sys

lib = ctypes.CDLL("libseccomp.so.2")
lib.seccomp_init.restype = ctypes.c_void_p
SCMP_ACT_ALLOW = 0x7fff0000
SCMP_ACT_ERRNO = 0x00050000
SCMP_CMP_GT = 6
ctx = ctypes.c_void_p(lib.seccomp_init(SCMP_ACT_ALLOW))
write = lib.seccomp_syscall_resolve_name(b"write")
if not ctx.value or write < 0:
    raise RuntimeError("cannot initialize the write fault")
# struct scmp_arg_cmp for write(fd, ...) with fd > STDERR_FILENO.
fd = struct.pack("IIQQ", 0, SCMP_CMP_GT, 2, 0)
if lib.seccomp_rule_add_array(ctx, SCMP_ACT_ERRNO | errno.ENOSPC, write, 1, fd) != 0:
    raise RuntimeError("cannot configure ENOSPC on write")
if lib.seccomp_load(ctx) != 0:
    raise RuntimeError("cannot load the write fault")
lib.seccomp_release(ctx)
os.execv(sys.argv[1], sys.argv[1:])
"#;

enum Operation {
    Backup,
    Restore,
}

enum Fault {
    NoSpace,
    MissingBlob,
}

fn check_failure(operation: Operation, fault: Fault) {
    let directory = TestDirectory::new();
    let root = directory.path();
    let source = root.join("source");
    let workspace_root = source.join("workspace");
    fs::create_dir_all(&workspace_root).unwrap();
    let session = SessionId::new("n18-failed-copy").unwrap();
    let database = source.join("main.db");
    let config = source.join("config.json");
    let captured: &[u8] = b"original queued attachment";
    let edited: &[u8] = b"later edit in the workspace";
    {
        let workspace = ManagedWorkspace::open(
            &workspace_root,
            WorkspaceId::new("n18-backup-workspace").unwrap(),
        )
        .unwrap();
        seed_database(&database, session.clone(), &workspace, captured, true);
    }
    fs::write(workspace_root.join("notes.txt"), edited).unwrap();
    write_config(&config, &database, &workspace_root, &session);

    let binary = env!("CARGO_BIN_EXE_codepursuit");
    let mut command = match fault {
        Fault::NoSpace => {
            let mut child = Command::new("python3");
            child.args(["-I", "-B", "-c", NO_SPACE_ON_WRITE, binary]);
            child
        }
        Fault::MissingBlob => Command::new(binary),
    };
    let (config, database, project) = match operation {
        Operation::Backup => {
            command.args(["backup", "--config"]).arg(&config);
            (config, database, source.clone())
        }
        Operation::Restore => {
            let backup = root.join("backup");
            assert_eq!(backup_data(&config, &backup).unwrap().blobs, 1);
            let offline = root.join("offline");
            fs::rename(&source, &offline).unwrap();
            command.args(["restore", "--from"]).arg(&backup);
            (
                backup.join("source-config.json"),
                backup.join("data/main.db"),
                offline,
            )
        }
    };
    let original_config = fs::read(&config).unwrap();
    let original_image = fs::read(&database).unwrap();
    let journal = SqliteRuntimeJournal::open_read_only(&database, session.clone()).unwrap();
    let queue = journal.follow_up_queue().unwrap();
    let draft = journal.input_draft().unwrap().unwrap();
    drop(journal);
    let reference = queue[0].captured_attachments[0].blob();
    let digest = reference.digest().to_lower_hex();
    let cas = sibling_cas(&database);
    let object = cas.join("objects").join(&digest);
    let saved = root.join("saved-object");
    if matches!(fault, Fault::MissingBlob) {
        fs::rename(&object, &saved).unwrap();
    }

    let parent = root.join("destination");
    fs::create_dir(&parent).unwrap();
    let output = parent.join("copy");
    let result = command
        .arg("--output")
        .arg(&output)
        .arg("--json")
        .output()
        .unwrap();
    let error = String::from_utf8(result.stderr).unwrap();
    assert_eq!(result.status.code(), Some(3), "{error}");
    assert!(result.stdout.is_empty(), "{:?}", result.stdout);
    assert!(!output.try_exists().unwrap());
    let leftovers = fs::read_dir(&parent)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(
        leftovers.is_empty(),
        "staging files left behind: {leftovers:?}"
    );
    assert_eq!(fs::read(&config).unwrap(), original_config);
    assert_eq!(fs::read(&database).unwrap(), original_image);
    if matches!(operation, Operation::Restore) {
        assert!(!source.try_exists().unwrap());
    }
    assert_eq!(
        fs::read(project.join("workspace/notes.txt")).unwrap(),
        edited
    );
    match fault {
        Fault::NoSpace => {
            assert!(error.contains(&Errno::NOSPC.to_string()), "{error}");
            assert!(error.contains(parent.to_str().unwrap()), "{error}");
        }
        Fault::MissingBlob => {
            assert!(error.contains(&digest), "{error}");
            assert!(error.contains(&Errno::NOENT.to_string()), "{error}");
            assert!(!object.try_exists().unwrap());
            fs::rename(&saved, &object).unwrap();
        }
    }
    let journal = SqliteRuntimeJournal::open_read_only(&database, session).unwrap();
    assert_eq!(journal.input_draft().unwrap(), Some(draft));
    assert_eq!(journal.follow_up_queue().unwrap(), queue);
    assert_eq!(journal.read_cas_blob(&cas, reference).unwrap(), captured);
}

#[test]
fn backup_enospc_preserves_input_and_cleans_staging() {
    check_failure(Operation::Backup, Fault::NoSpace);
}

#[test]
fn restore_enospc_preserves_input_and_cleans_staging() {
    check_failure(Operation::Restore, Fault::NoSpace);
}

#[test]
fn backup_missing_cas_object_preserves_input_and_cleans_staging() {
    check_failure(Operation::Backup, Fault::MissingBlob);
}

#[test]
fn restore_missing_cas_object_preserves_input_and_cleans_staging() {
    check_failure(Operation::Restore, Fault::MissingBlob);
}
