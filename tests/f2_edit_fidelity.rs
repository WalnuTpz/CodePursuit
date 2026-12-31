#[path = "support/cli_approval.rs"]
mod cli_approval;
#[path = "support/scripted_tools.rs"]
mod scripted_tools;

use codepursuit::{
    BuiltinToolPolicy, CliOptions, ProductViewContent, RunExit, SessionApproval, SessionRuntime,
    WORKSPACE_DELETE_OPERATION, WORKSPACE_MOVE_OPERATION, WORKSPACE_PATCH_OPERATION,
    WORKSPACE_READ_OPERATION, WORKSPACE_WRITE_OPERATION, WorkspaceInstructionPolicy, serve_cli,
};
use codepursuit_core::{
    AccountProfileIdentity, ManagedMutationPhase, ProviderApiSurfaceV1, ProviderEndpointV1,
    ProviderKind, ProviderModelIdentity, ProviderTargetV1, ProviderTransportOptionsFingerprint,
    TurnTerminalState,
};
use codepursuit_protocol::{EffectOutcome, SessionId, WorkspaceId};
use codepursuit_storage::SessionDescriptor;
use scripted_tools::{ScriptedProvider, outcome_texts, run};
use serde_json::{Value, json};
use std::fs;
use std::io::Cursor;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn session(root: &Path, approval: SessionApproval) -> SessionRuntime {
    let target = ProviderTargetV1::new(
        ProviderKind::new("fixture").unwrap(),
        ProviderEndpointV1::new("https://fixture.invalid", "/v1", "fixture-destination-v1")
            .unwrap(),
        AccountProfileIdentity::profile("fixture-profile").unwrap(),
        ProviderApiSurfaceV1::new("fixture", "v1").unwrap(),
        ProviderModelIdentity::new("fixture-model").unwrap(),
        ProviderTransportOptionsFingerprint::new("fixture-transport-v1").unwrap(),
    );
    let workspace = root.join("project");
    fs::create_dir(&workspace).unwrap();
    SessionRuntime::create(
        root.join("session.db"),
        workspace,
        SessionId::new("f2").unwrap(),
        WorkspaceId::new("project").unwrap(),
        &SessionDescriptor::new(target, r#"{"mode":"coding"}"#).unwrap(),
        BuiltinToolPolicy::Coding,
        approval,
        WorkspaceInstructionPolicy::Disabled,
    )
    .unwrap()
}

struct Editor {
    runtime: SessionRuntime,
    provider: ScriptedProvider,
}

impl Editor {
    fn new(root: &Path) -> Self {
        Self {
            runtime: session(root, SessionApproval::AllowOnce),
            provider: ScriptedProvider::default(),
        }
    }

    fn edit(&mut self, name: &'static str, arguments: Value) {
        let before = self.runtime.projection().managed_mutations().len();

        self.provider.calls.push_back((name, arguments));
        let (_, diagnostics) = run(&mut self.runtime, &mut self.provider);
        let state = self.runtime.projection();
        assert_eq!(state.managed_mutations().len(), before + 1, "{diagnostics}");
        let id = state.managed_mutations()[before].mutation_id();
        assert_eq!(
            state.managed_mutation_phase(id),
            Some(ManagedMutationPhase::Finalized)
        );
    }

    fn read_version(&mut self, path: &str) -> String {
        self.provider
            .calls
            .push_back((WORKSPACE_READ_OPERATION, json!({"path":path})));
        let (_, diagnostics) = run(&mut self.runtime, &mut self.provider);
        let (outcome, text) = outcome_texts(&self.provider).pop().unwrap();
        assert_eq!(outcome, EffectOutcome::Applied, "{diagnostics}");
        text.lines()
            .find_map(|line| line.strip_prefix("read_version: "))
            .unwrap()
            .to_owned()
    }
}

fn assert_file(path: &Path, bytes: &[u8], mode: u32) {
    assert_eq!(fs::read(path).unwrap(), bytes);
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o7777,
        mode
    );
}

#[test]
fn inserted_line_inherits_crlf_and_explicit_conversions_are_literal() {
    let root = tempfile::tempdir().unwrap();
    let mut editor = Editor::new(root.path());
    let file = root.path().join("project/list.txt");
    editor.edit(
        WORKSPACE_WRITE_OPERATION,
        json!({"path":"list.txt","content":"first\r\nsecond\r\n"}),
    );
    assert_file(&file, b"first\r\nsecond\r\n", 0o600);
    editor.read_version("list.txt");
    editor.edit(
        WORKSPACE_PATCH_OPERATION,
        json!({"path":"list.txt","edits":[
            {"old_text":"second","new_text":"second\nthird"}
        ]}),
    );
    assert_file(&file, b"first\r\nsecond\r\nthird\r\n", 0o600);
    editor.edit(
        WORKSPACE_PATCH_OPERATION,
        json!({"path":"list.txt","edits":[
            {"old_text":"first\r\n","new_text":"first\n"},
            {"old_text":"third","new_text":"third\r\nfourth"}
        ]}),
    );
    assert_file(&file, b"first\nsecond\r\nthird\r\nfourth\r\n", 0o600);
    let version = editor.read_version("list.txt");
    editor.edit(
        WORKSPACE_WRITE_OPERATION,
        json!({
            "path":"list.txt","content":"first\nsecond\nthird\nfourth","read_version":version
        }),
    );
    assert_file(&file, b"first\nsecond\nthird\nfourth", 0o600);
}

fn git(project: &Path, args: &[&str]) -> Vec<u8> {
    let result = Command::new("git")
        .current_dir(project)
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(args)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    result.stdout
}

#[test]
fn mixed_endings_follow_each_edit_and_move_and_delete_leave_staged_script_intact() {
    let root = tempfile::tempdir().unwrap();
    let mut editor = Editor::new(root.path());
    let project = root.path().join("project");
    let source = project.join("work.py");
    let destination = project.join("ready.py");
    git(&project, &["init", "-q"]);
    let staged = b"print('staged')\n";
    fs::write(&source, staged).unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o644)).unwrap();
    git(&project, &["add", "work.py"]);
    let index = git(&project, &["ls-files", "--stage"]);
    assert!(index.starts_with(b"100644 "));
    let check_index = || {
        assert_eq!(git(&project, &["ls-files", "--stage"]), index);
        assert_eq!(git(&project, &["show", ":work.py"]), staged);
    };
    fs::write(
        &source,
        "\u{feff}# 中文\nstart()\r\nnext()\n# tail\r\nend()",
    )
    .unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o751)).unwrap();
    editor.edit(
        WORKSPACE_PATCH_OPERATION,
        json!({"path":"work.py","edits":[
            {"old_text":"end()","new_text":"cleanup()\nend()"},
            {"old_text":"start()","new_text":"start()\ncheck()"},
            {"old_text":"next()","new_text":"next()\ncheck()"}
        ]}),
    );
    let expected =
        "\u{feff}# 中文\nstart()\r\ncheck()\r\nnext()\ncheck()\n# tail\r\ncleanup()\r\nend()"
            .as_bytes();
    assert_file(&source, expected, 0o751);
    check_index();
    let version = editor.read_version("work.py");
    editor.edit(
        WORKSPACE_MOVE_OPERATION,
        json!({
            "source":"work.py","destination":"ready.py","read_version":version
        }),
    );
    assert!(!source.try_exists().unwrap());
    assert_file(&destination, expected, 0o751);
    check_index();
    let version = editor.read_version("ready.py");
    editor.edit(
        WORKSPACE_DELETE_OPERATION,
        json!({"path":"ready.py","read_version":version}),
    );
    assert!(!destination.try_exists().unwrap());
    check_index();
}

#[test]
fn stale_versions_and_incomplete_or_ambiguous_batches_preserve_external_changes() {
    let root = tempfile::tempdir().unwrap();
    let mut editor = Editor::new(root.path());
    let file = root.path().join("project/list.txt");
    fs::write(&file, "one\r\ntwo").unwrap();
    let version = editor.read_version("list.txt");
    let saved = b"one\r\ntwo\r\ntwo";
    fs::write(&file, saved).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o740)).unwrap();
    editor.provider.calls.extend([
        (
            WORKSPACE_WRITE_OPERATION,
            json!({"path":"list.txt","content":"overwrite","read_version":version}),
        ),
        (
            WORKSPACE_MOVE_OPERATION,
            json!({"source":"list.txt","destination":"lost.txt","read_version":version}),
        ),
        (
            WORKSPACE_DELETE_OPERATION,
            json!({"path":"list.txt","read_version":version}),
        ),
        (
            WORKSPACE_PATCH_OPERATION,
            json!({"path":"list.txt","edits":[
                {"old_text":"one","new_text":"1"}, {"old_text":"two","new_text":"2"}
            ]}),
        ),
        (
            WORKSPACE_PATCH_OPERATION,
            json!({"path":"list.txt","edits":[
                {"old_text":"two\r\ntwo","new_text":"2"}, {"old_text":"one\n","new_text":"1"}
            ]}),
        ),
    ]);
    run(&mut editor.runtime, &mut editor.provider);
    let view = editor.runtime.product_view();
    let rejected: Vec<_> = view
        .items
        .iter()
        .filter_map(|item| match &item.content {
            ProductViewContent::ToolRejected { message, .. } => Some(message),
            _ => None,
        })
        .collect();
    assert_eq!(rejected.len(), 5, "{rejected:?}");
    assert!(rejected[..3].iter().all(|m| m.contains("reread")));
    assert!(rejected[3].contains("multiple matches"));
    assert!(rejected[4].contains("0 matches"));
    assert!(editor.runtime.projection().managed_mutations().is_empty());
    assert_file(&file, saved, 0o740);
    assert!(!file.with_file_name("lost.txt").try_exists().unwrap());
}

#[test]
fn approved_patch_rechecks_the_whole_base_even_when_the_match_survives() {
    let root = tempfile::tempdir().unwrap();
    let mut runtime = session(root.path(), SessionApproval::RequireResponse);
    let file = root.path().join("project/list.txt");
    fs::write(&file, "one\r\ntwo").unwrap();
    let mut provider = ScriptedProvider::default();
    provider.calls.push_back((
        WORKSPACE_PATCH_OPERATION,
        json!({"path":"list.txt","edits":[
            {"old_text":"two","new_text":"two\nthree"}
        ]}),
    ));
    let exit = serve_cli(
        &mut runtime,
        &mut provider,
        Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &mut Vec::new(),
        CliOptions {
            prompt: Some("Append three to list.txt".to_owned()),
            attachments: vec![],
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: false,
            local_config_display: None,
        },
    )
    .unwrap();
    assert_eq!(exit, RunExit::ActionRequired);
    fs::write(&file, "saved\r\ntwo").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o750)).unwrap();
    let (_, screen) = cli_approval::approve(&mut runtime, &mut provider, "", "allow");
    assert!(screen.contains("inspect the current file"), "{screen}");
    assert_eq!(
        runtime.projection().current_turn().unwrap().terminal(),
        Some(TurnTerminalState::Failed)
    );
    assert!(runtime.projection().managed_mutations().is_empty());
    assert_file(&file, b"saved\r\ntwo", 0o750);
}
