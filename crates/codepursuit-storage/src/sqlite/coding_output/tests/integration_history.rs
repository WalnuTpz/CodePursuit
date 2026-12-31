use super::*;
use codepursuit_core::{
    IntentDigest, MANAGED_MUTATION_OPERATION_NAME_V1, ManagedMutationOperation,
    PlatformFileIdentityV1, ToolIntentBindingV1, WorkspaceRelativePathV1,
};

const CHILD: &str = "coding-aaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER: &str = "coding-bbbbbbbbbbbbbbbbbbbbbbbb";
const PARENT_EDITS: &str = "[[1, 1, 1, 2]]";

fn target() -> WorkspaceRelativePathV1 {
    WorkspaceRelativePathV1::new("invoice.js").unwrap()
}

fn workspace() -> WorkspaceRootBindingV1 {
    WorkspaceRootBindingV1::new(
        WorkspaceId::new("parent-workspace").unwrap(),
        PlatformFileIdentityV1::new(vec![1]).unwrap(),
    )
}

fn setup() -> RecordFixture {
    let mut f = RecordFixture::new();
    f.journal.bind_workspace_root(&workspace()).unwrap();
    f.journal
        .bind_cas_root(f.database.with_extension("cas"))
        .unwrap();
    let (turn, command) = f.start_turn("adopt");
    let identity = BackgroundCodingFileIdentity {
        device: 1,
        inode: 2,
        mode: 0o40700,
        uid: 3,
    };
    for (name, child) in [("first", CHILD), ("next", CHILD), ("other", OTHER)] {
        let mut spec = preview_task(&f, &turn, &command, EventSequence(1)).spec;
        spec.task_id = name.into();
        spec.child_session_id = child.into();
        spec.attempt_id = format!("launch-{name}");
        spec.effect_id = format!("launch-effect-{name}");
        spec.child_turn_id = format!("child-turn-{name}");
        spec.start_command_id = format!("child-start-{name}");
        if name == "next" {
            f.journal
                .prepare_background_coding_continuation_task(&spec, "first", &"a".repeat(40))
                .unwrap();
        } else {
            let root = BackgroundCodingRootSpec {
                child_session_id: child.into(),
                root_owner_task_id: name.into(),
                base_commit: "a".repeat(40),
                object_format: BackgroundCodingObjectFormat::Sha1,
                materialization_policy: BackgroundCodingMaterializationPolicy {
                    autocrlf: "false".into(),
                    eol: "lf".into(),
                    safecrlf: "false".into(),
                    check_roundtrip_encoding: "SHIFT-JIS".into(),
                },
                owner_container_path: "/fixture".into(),
                owner_container_identity: identity.clone(),
                workspace_id: format!("workspace-{child}"),
                root_identity: identity.clone(),
            };
            f.journal
                .prepare_background_coding_task(&root, &spec)
                .unwrap();
            for phase in [
                BackgroundCodingSetupPhase::Prepared,
                BackgroundCodingSetupPhase::Published,
                BackgroundCodingSetupPhase::ChildBound,
            ] {
                f.journal
                    .advance_background_coding_root(name, phase)
                    .unwrap();
            }
        }
        let start = if name == "next" { 12 } else { 1 };
        f.journal
            .mark_background_coding_task_started(name, start)
            .unwrap();
        f.journal
            .record_background_coding_task_terminal(
                name,
                BackgroundCodingTaskState::Completed,
                "{}",
                Some(start + 10),
            )
            .unwrap();
    }
    f
}

fn source(task: &str, merged: bool) -> Vec<String> {
    let mut resources = vec![
        format!("coding-task:{task}"),
        format!("coding-source:sha256:{}", "b".repeat(64)),
        format!("coding-base:{}", "a".repeat(40)),
    ];
    if merged {
        resources.push(format!("coding-merged:v1:{PARENT_EDITS}"));
    }
    resources
}

fn write(
    f: &mut RecordFixture,
    before: Option<&str>,
    after: Option<&str>,
    mut resources: Vec<String>,
    finish: bool,
) {
    let turn = f.journal.projection().current_turn().unwrap().id().clone();
    let n = f.serial;
    let attempt = ModelAttemptId::new(format!("attempt-{n}")).unwrap();
    let call = ToolCallId::new(format!("call-{n}")).unwrap();
    let effect = EffectId::new(format!("effect-{n}")).unwrap();
    let mutation = WorkspaceMutationId::new(format!("mutation-{n}")).unwrap();
    let blob = |text: &str| {
        MutationBlobInput::new(
            text.as_bytes().to_vec(),
            "text/plain",
            CasSensitivity::Workspace,
        )
        .unwrap()
    };
    let request = |digest| {
        let binding = ToolIntentBindingV1::new(
            f.session.clone(),
            turn.clone(),
            attempt.clone(),
            call.clone(),
            digest,
            effect.clone(),
        );
        let expected = match before {
            None => ExpectedWorkspaceBaseV1::Absent,
            Some(text) => ExpectedWorkspaceBaseV1::Existing {
                identity: PlatformFileIdentityV1::new(vec![2]).unwrap(),
                content: blob(text).reference(),
            },
        };
        PrepareMutationRequest::new(
            mutation.clone(),
            workspace().workspace_id().clone(),
            target(),
            match (before, after) {
                (None, Some(_)) => ManagedMutationOperation::Create,
                (Some(_), Some(_)) => ManagedMutationOperation::Replace,
                (Some(_), None) => ManagedMutationOperation::Delete,
                (None, None) => unreachable!(),
            },
            expected,
            after.map(blob),
            before.map(blob),
            binding,
        )
        .unwrap()
    };
    let operation = if after.is_some() {
        "managed-write"
    } else {
        "managed-delete"
    };
    resources.insert(
        0,
        format!("workspace:parent-workspace:invoice.js:{operation}"),
    );
    let intent = ToolIntent::new(
        call.clone(),
        ToolPrincipal::new(
            ToolPrincipalKind::Builtin,
            BUILTIN_TOOL_PRINCIPAL_ID_V1,
            workspace().workspace_id().clone(),
        )
        .unwrap(),
        MANAGED_MUTATION_OPERATION_NAME_V1,
        request(IntentDigest::new("planning").unwrap())
            .record()
            .canonical_intent_arguments(),
        resources,
        vec![],
        vec![PlannedEffect::new(
            effect.clone(),
            EffectRecovery::ManualRecovery,
        )],
    )
    .unwrap();
    let request = request(intent.digest().clone());
    let proposal = ToolProposal::new(
        call,
        intent.normalized_operation(),
        intent.normalized_arguments(),
    )
    .unwrap();
    f.apply(
        ReducerAction::StartModelAttempt {
            attempt_id: attempt.clone(),
        },
        vec![],
    );
    f.apply(
        ReducerAction::RecordProviderBatch {
            attempt_id: attempt.clone(),
            continuation_offer: None,
            observation: None,
            assistant_items: vec![],
            proposals: vec![proposal],
            usage: vec![],
            diagnostics: vec![],
            terminal: ProviderTerminal::completed(),
        },
        vec![],
    );
    f.authorize(&turn, &attempt, &intent, true);
    f.prepare(&attempt, &intent);
    let command = f.command_id();
    f.journal
        .prepare_managed_mutation(
            f.database.with_extension("cas"),
            command,
            f.journal.projection().revision(),
            &request,
        )
        .unwrap();
    f.start(&attempt, &intent);
    let command = f.command_id();
    f.journal
        .record_managed_mutation_applied(
            command,
            f.journal.projection().revision(),
            mutation.clone(),
            &workspace(),
        )
        .unwrap();
    let command = f.command_id();
    f.journal
        .finalize_managed_mutation(
            command,
            f.journal.projection().revision(),
            mutation,
            &workspace(),
        )
        .unwrap();
    f.outcome(&attempt, &intent, EffectOutcome::Applied, None);
    if finish {
        f.commit_outcome(&turn, &attempt, &intent);
    }
}

#[test]
fn reopens_merged_chain_across_parent_edit_and_stops_at_another_child() {
    let mut f = setup();
    write(&mut f, None, Some("A"), source("first", false), true);
    write(&mut f, Some("A"), Some("A\nnote"), vec![], true);
    write(
        &mut f,
        Some("A\nnote"),
        Some("B\nnote"),
        source("next", true),
        true,
    );
    f.journal = SqliteRuntimeJournal::open(&f.database, f.session.clone()).unwrap();
    let cas = f.database.with_extension("cas");
    let store = f.journal.tool_output_store(&cas).unwrap();
    let history = |child: &str| {
        store
            .read_coding_integration_history(workspace().workspace_id(), &target(), child)
            .unwrap()
    };
    let counts = f.journal.durable_counts().unwrap();
    let points = history(CHILD);
    assert_eq!(points.len(), 2);
    assert_eq!(points[0].task.spec.task_id, "first");
    assert_eq!(points[0].proposed.as_deref(), Some(b"A".as_slice()));
    assert!(points[0].parent_edits.is_none());
    assert_eq!(points[1].task.spec.task_id, "next");
    assert_eq!(
        points[1].source_version,
        format!("sha256:{}", "b".repeat(64))
    );
    assert_eq!(points[1].parent_edits.as_deref(), Some(PARENT_EDITS));
    assert_eq!(points[1].proposed.as_deref(), Some(b"B\nnote".as_slice()));
    assert!(history(OTHER).is_empty());
    assert!(
        store
            .read_coding_integration_history(&WorkspaceId::new("other").unwrap(), &target(), CHILD)
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .read_coding_integration_history(
                workspace().workspace_id(),
                &WorkspaceRelativePathV1::new("quote.js").unwrap(),
                CHILD
            )
            .unwrap()
            .is_empty()
    );
    assert_eq!(f.journal.durable_counts().unwrap(), counts);

    write(
        &mut f,
        Some("B\nnote"),
        Some("C"),
        source("other", false),
        true,
    );
    assert!(history(CHILD).is_empty());
    assert_eq!(history(OTHER).len(), 1);
}

#[test]
fn merged_history_stops_at_another_child_without_losing_the_confirmed_suffix() {
    let mut f = setup();
    write(&mut f, None, Some("A"), source("first", false), true);
    write(&mut f, Some("A"), Some("B"), source("other", false), true);
    write(&mut f, Some("B"), Some("BC"), source("next", true), true);
    let store = f
        .journal
        .tool_output_store(f.database.with_extension("cas"))
        .unwrap();
    let points = store
        .read_coding_integration_history(workspace().workspace_id(), &target(), CHILD)
        .unwrap();
    assert_eq!(points.len(), 1);
    assert_eq!(points[0].task.spec.task_id, "next");
    assert_eq!(points[0].proposed.as_deref(), Some(b"BC".as_slice()));
    assert_eq!(points[0].parent_edits.as_deref(), Some(PARENT_EDITS));
}

#[test]
fn uncommitted_result_blocks_previous_adoptions() {
    let mut f = setup();
    write(&mut f, None, Some("A"), source("first", false), true);
    write(&mut f, Some("A"), Some("B"), source("next", false), false);
    let store = f
        .journal
        .tool_output_store(f.database.with_extension("cas"))
        .unwrap();
    assert!(
        store
            .read_coding_integration_history(workspace().workspace_id(), &target(), CHILD)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn direct_adoption_reads_only_its_verified_proposal() {
    let mut f = setup();
    write(&mut f, None, Some("old"), source("first", false), true);
    write(
        &mut f,
        Some("edited"),
        Some("new"),
        source("next", false),
        true,
    );
    let cas = f.database.with_extension("cas");
    let store = f.journal.tool_output_store(&cas).unwrap();
    let history =
        || store.read_coding_integration_history(workspace().workspace_id(), &target(), CHILD);
    let object = |text: &str| {
        let blob = MutationBlobInput::new(
            text.as_bytes().to_vec(),
            "text/plain",
            CasSensitivity::Workspace,
        )
        .unwrap();
        cas.join("objects")
            .join(blob.reference().digest().to_lower_hex())
    };
    std::fs::remove_file(object("old")).unwrap();
    std::fs::remove_file(object("edited")).unwrap();
    let points = history().unwrap();
    assert_eq!(points.len(), 1);
    assert_eq!(points[0].proposed.as_deref(), Some(b"new".as_slice()));
    assert!(points[0].parent_edits.is_none());
    std::fs::remove_file(object("new")).unwrap();
    assert!(matches!(history(), Err(SqliteJournalError::Cas { .. })));
}

#[test]
fn confirmed_child_deletion_survives_reopen_and_differs_from_an_empty_file() {
    let mut f = setup();
    write(&mut f, None, Some("A"), source("first", false), true);
    write(&mut f, Some("A"), None, source("next", false), true);
    f.journal = SqliteRuntimeJournal::open(&f.database, f.session.clone()).unwrap();
    let store = f
        .journal
        .tool_output_store(f.database.with_extension("cas"))
        .unwrap();
    let history = |child: &str| {
        store
            .read_coding_integration_history(workspace().workspace_id(), &target(), child)
            .unwrap()
    };
    let points = history(CHILD);
    assert_eq!(points.len(), 1);
    assert_eq!(points[0].task.spec.task_id, "next");
    assert!(points[0].proposed.is_none());
    assert!(points[0].parent_edits.is_none());
    assert!(history(OTHER).is_empty());

    write(&mut f, None, Some(""), source("next", false), true);
    let points = history(CHILD);
    assert_eq!(points.len(), 1);
    assert_eq!(points[0].proposed.as_deref(), Some(b"".as_slice()));
}

#[test]
fn parent_deletion_stops_history() {
    let mut f = setup();
    write(&mut f, None, Some("A"), source("first", false), true);
    write(&mut f, Some("A"), None, vec![], true);
    let store = f
        .journal
        .tool_output_store(f.database.with_extension("cas"))
        .unwrap();
    assert!(matches!(
        store.read_coding_integration_history(workspace().workspace_id(), &target(), CHILD),
        Err(SqliteJournalError::CodingInvocationUnavailable { detail }) if detail.contains("parent removed or moved")
    ));
    assert!(
        store
            .read_coding_integration_history(workspace().workspace_id(), &target(), OTHER)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn rejects_deletion_with_parent_edits() {
    let mut f = setup();
    write(&mut f, None, Some("A"), source("first", false), true);
    write(&mut f, Some("A"), None, source("next", true), true);
    let store = f
        .journal
        .tool_output_store(f.database.with_extension("cas"))
        .unwrap();
    let result =
        store.read_coding_integration_history(workspace().workspace_id(), &target(), CHILD);
    assert!(
        matches!(result, Err(SqliteJournalError::CodingInvocationUnavailable { detail }) if detail.contains("deletion"))
    );
}
