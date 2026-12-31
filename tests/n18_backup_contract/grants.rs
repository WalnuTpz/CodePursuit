use super::*;
use codepursuit_core::{
    EffectRecovery, PlannedEffect, ToolIntent, ToolPrincipal, ToolPrincipalKind,
};
use codepursuit_protocol::{EffectId, ToolCallId};
use codepursuit_storage::{BackgroundCodingSetupPhase, BackgroundCodingTask};
use sha2::{Digest, Sha256};

pub(super) fn research_tasks(
    journal: &SqliteRuntimeJournal,
    workspace: &ManagedWorkspace,
) -> ([BackgroundResearchTaskSpec; 2], SessionDescriptor) {
    let workspace_id = workspace.binding().workspace_id();
    let parent = journal.projection().session_id();
    let parent_descriptor = journal.session_descriptor().unwrap();
    let target = parent_descriptor.provider_target();
    let make_task = |invocation: u32, child: Option<&str>| {
        let objective = format!("Investigate module {invocation}");
        let mut grant = json!({
            "schema_version": 1, "task": objective, "background": true,
            "scope": "read-only Workspace", "max_model_requests": 8,
            "timeout_ms": 120000, "max_summary_bytes": 8192, "depth": 1,
            "root_grant": {"linked_workspace": null, "references": []}
        });
        if let Some(id) = child {
            grant["child_session_id"] = json!(id);
        }
        let tool_call_id = format!("research-call-{invocation}");
        let effect_id = format!("research-effect:{tool_call_id}");
        let intent = ToolIntent::new(
            ToolCallId::new(tool_call_id.clone()).unwrap(),
            ToolPrincipal::new(
                ToolPrincipalKind::RuntimeSubagent,
                "research",
                workspace_id.clone(),
            )
            .unwrap(),
            "agent.research",
            grant.to_string(),
            vec![format!("workspace:{}:.:read", workspace_id.as_str())],
            vec![target.endpoint().origin().to_owned()],
            vec![PlannedEffect::new(
                EffectId::new(effect_id.clone()).unwrap(),
                EffectRecovery::ManualRecovery,
            )],
        )
        .unwrap();
        let attempt_id = format!("parent-attempt-{invocation}");
        let intent_digest = intent.digest().as_str().to_owned();
        let child_session_id = child.map(str::to_owned).unwrap_or_else(|| {
            let identity =
                serde_json::to_vec(&(parent.as_str(), &attempt_id, &intent_digest)).unwrap();
            format!("research-{:x}", Sha256::digest(identity))
        });
        let task = BackgroundResearchTaskSpec {
            task_id: format!("research-task-{invocation}"),
            child_session_id,
            turn_id: format!("parent-turn-{invocation}"),
            attempt_id,
            tool_call_id,
            effect_id,
            intent_digest,
            objective,
            model: target.model().as_str().to_owned(),
            effort: None,
        };
        (task, grant)
    };
    let (first, grant) = make_task(1, None);
    let (second, _) = make_task(2, Some(&first.child_session_id));
    let snapshot = json!({
        "parent_session_id": parent,
        "parent_attempt_id": first.attempt_id,
        "parent_intent": first.intent_digest,
        "grant": grant
    });
    let child = parent_descriptor
        .with_configuration_snapshot(snapshot.to_string())
        .unwrap();
    ([first, second], child)
}

fn identity(path: &Path) -> BackgroundCodingFileIdentity {
    let metadata = fs::symlink_metadata(path).unwrap();
    BackgroundCodingFileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
        mode: u64::from(metadata.mode()),
        uid: u64::from(metadata.uid()),
    }
}

pub(super) fn seed_coding_child(
    database: &Path,
    parent: &mut SqliteRuntimeJournal,
) -> (BackgroundCodingTask, SessionDescriptor) {
    let parent_id = parent.projection().session_id().clone();
    let parent_descriptor = parent.session_descriptor().unwrap().clone();
    let attempt = "parent-coding-attempt";
    let intent = format!("sha256:{}", "c".repeat(64));
    let bytes = format!("{}\0{attempt}\0{intent}", parent_id.as_str());
    let digest = format!("{:x}", Sha256::digest(bytes.as_bytes()));
    let suffix = &digest[..24];
    let child = SessionId::new(format!("coding-{suffix}")).unwrap();
    let container = database.with_added_extension("coding-roots");
    let staging = container.join(format!("{suffix}.preparing"));
    fs::create_dir_all(&staging).unwrap();
    let root = BackgroundCodingRootSpec {
        child_session_id: child.as_str().to_owned(),
        root_owner_task_id: "n18-coding-task".into(),
        base_commit: "a".repeat(40),
        object_format: BackgroundCodingObjectFormat::Sha1,
        materialization_policy: BackgroundCodingMaterializationPolicy {
            autocrlf: "false".into(),
            eol: "lf".into(),
            safecrlf: "false".into(),
            check_roundtrip_encoding: "SHIFT-JIS".into(),
        },
        owner_container_path: fs::canonicalize(&container)
            .unwrap()
            .to_str()
            .unwrap()
            .into(),
        owner_container_identity: identity(&container),
        workspace_id: format!("coding-workspace-{suffix}"),
        root_identity: identity(&staging),
    };
    let task = BackgroundCodingTaskSpec {
        task_id: root.root_owner_task_id.clone(),
        child_session_id: root.child_session_id.clone(),
        turn_id: "parent-coding-turn".into(),
        attempt_id: attempt.into(),
        tool_call_id: "coding-call".into(),
        effect_id: "coding-child-effect:coding-call".into(),
        intent_digest: intent,
        task: "Implement the requested change".into(),
        acceptance: "Verify the isolated result".into(),
        model: parent_descriptor
            .provider_target()
            .model()
            .as_str()
            .to_owned(),
        effort: None,
        child_turn_id: "coding-child-turn".into(),
        start_command_id: "coding-child-start".into(),
        deadline_at_milliseconds: i64::MAX,
    };
    parent.prepare_background_coding_task(&root, &task).unwrap();
    parent
        .advance_background_coding_root(&task.task_id, BackgroundCodingSetupPhase::Prepared)
        .unwrap();
    let published = container.join(suffix);
    fs::rename(staging, &published).unwrap();
    parent
        .advance_background_coding_root(&task.task_id, BackgroundCodingSetupPhase::Published)
        .unwrap();
    let workspace = ManagedWorkspace::open(
        &published,
        WorkspaceId::new(root.workspace_id.clone()).unwrap(),
    )
    .unwrap();
    let grant = json!({
        "schema_version": 2, "operation": "agent.coding",
        "parent_session_id": parent_id, "parent_turn_id": task.turn_id,
        "parent_attempt_id": task.attempt_id, "parent_intent_digest": task.intent_digest,
        "max_model_requests": 32, "timeout_ms": 600000, "depth": 1,
        "scope": "background Build-only coding child in isolated Strong Workspace with network denied",
        "execution_scope": {"kind": "isolated", "root": root}
    });
    let descriptor = parent_descriptor
        .with_configuration_snapshot(grant.to_string())
        .unwrap();
    let children = database.with_added_extension("coding-data");
    fs::create_dir(&children).unwrap();
    seed_database_with_descriptor(
        &children.join(format!("{suffix}.db")),
        child,
        &workspace,
        &descriptor,
        b"coding captured payload",
        false,
    );
    parent
        .advance_background_coding_root(&task.task_id, BackgroundCodingSetupPhase::ChildBound)
        .unwrap();
    // Binding created the journal even though the worker failed before its first Turn.
    let terminal = parent
        .record_background_coding_task_terminal(
            &task.task_id,
            BackgroundCodingTaskState::Failed,
            r#"{"reason":"worker failed after child binding"}"#,
            None,
        )
        .unwrap();
    (terminal, descriptor)
}
