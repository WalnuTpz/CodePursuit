use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("--git-dir=.git")
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn checkout_base() -> Option<String> {
    // HEAD can stay symbolic while a commit advances its branch. Resolve both
    // paths through Git so linked worktrees watch their own HEAD and shared refs.
    let head = git(&["rev-parse", "--git-path", "HEAD"])?;
    println!("cargo::rerun-if-changed={head}");
    if let Some(branch) = git(&["symbolic-ref", "--quiet", "HEAD"]) {
        let path = git(&["rev-parse", "--git-path", &branch])?;
        println!("cargo::rerun-if-changed={path}");
    }
    git(&["rev-parse", "--verify", "HEAD"])
}

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-env-changed=CODEPURSUIT_ARCHIVE_REVISION");
    let source = if let Ok(revision) = std::env::var("CODEPURSUIT_ARCHIVE_REVISION") {
        assert!(
            matches!(revision.len(), 40 | 64)
                && revision.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "expected the full archive commit ID"
        );
        format!("archive {revision}")
    } else if let Some(revision) = checkout_base() {
        format!("checkout base {revision} (local edits possible)")
    } else {
        "unknown".to_owned()
    };
    println!("cargo::rustc-env=CODEPURSUIT_SOURCE={source}");
}
