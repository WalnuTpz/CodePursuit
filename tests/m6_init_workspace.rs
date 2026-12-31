use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;

#[test]
fn parent_init_hints_open_the_parent_despite_a_nearer_child_config() {
    check_init_hints([("..", false), ("../..", true)], false);
}

#[test]
fn parent_init_does_not_open_a_nearer_fifo_to_choose_the_next_command() {
    check_init_hints([("..", false), ("../..", true)], true);
}

#[test]
fn child_init_after_parent_keeps_short_commands_for_the_nearest_workspace() {
    check_init_hints([("../..", false), ("..", false)], false);
}

fn check_init_hints(steps: [(&str, bool); 2], replace_child_with_fifo: bool) {
    use rustix::fs::{CWD, Mode, mkfifoat};
    let home = tempfile::tempdir().unwrap();
    let deeper = home.path().join("my project/child/deeper");
    fs::create_dir_all(&deeper).unwrap();
    let cwd = home.path().join("linked directory");
    symlink(&deeper, &cwd).unwrap();
    let binary = Path::new(env!("CARGO_BIN_EXE_codepursuit"));
    let command = |program: &Path| {
        let mut command = Command::new(program);
        command
            .current_dir(&cwd)
            .env_clear()
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path().join("user's config"))
            .env("XDG_DATA_HOME", home.path().join("user data"))
            .env("PATH", binary.parent().unwrap());
        command
    };

    for (index, (workspace, explicit)) in steps.into_iter().enumerate() {
        let init = command(Path::new("/usr/bin/timeout"))
            .arg("5")
            .arg(binary)
            .args([
                "init",
                "--workspace",
                workspace,
                "--provider",
                "openai",
                "--model",
                "dummy",
            ])
            .output()
            .unwrap();
        assert!(init.status.success(), "{init:?}");
        let text = String::from_utf8(init.stdout).unwrap();
        let mut hints = text
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("codepursuit"));
        let doctor = hints.next().unwrap();
        let start = hints.next().unwrap();

        // Run the printed line unchanged, including Bash quoting. No API key is set.
        let report = command(Path::new("/bin/bash"))
            .args(["-c", doctor])
            .output()
            .unwrap();
        assert_eq!(report.status.code(), Some(4), "{report:?}");
        let body = String::from_utf8(report.stdout).unwrap();
        let root = cwd.join(workspace).canonicalize().unwrap();
        assert!(
            body.contains(&format!("Root cwd={};", root.display())),
            "{text}\n{body}"
        );
        if explicit {
            let config = text
                .lines()
                .find_map(|line| line.strip_prefix("Created "))
                .unwrap();
            assert_eq!(
                shlex::split(doctor).unwrap(),
                ["codepursuit", "doctor", "--config", config]
            );
            assert_eq!(
                shlex::split(start).unwrap(),
                ["codepursuit", "tui", "--config", config]
            );
        } else {
            assert_eq!(doctor, "codepursuit doctor");
            assert_eq!(start, "codepursuit");
        }
        if replace_child_with_fifo && index == 0 {
            let config = text
                .lines()
                .find_map(|s| s.strip_prefix("Created "))
                .unwrap();
            fs::remove_file(config).unwrap();
            mkfifoat(CWD, config, Mode::RUSR | Mode::WUSR).unwrap();
        }
    }
}
