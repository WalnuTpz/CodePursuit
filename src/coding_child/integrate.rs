mod merge;

use super::*;
use crate::tools::{BuiltinToolError, managed_intent};
use codepursuit_core::{
    CasSensitivity, ExpectedWorkspaceBaseV1, MANAGED_MUTATION_OPERATION_NAME_V1,
    ManagedMutationOperation, Sha256Digest, ToolIntentBindingV1, ToolProposal,
    WorkspaceRelativePathV1,
};
use codepursuit_platform::{
    PreparedGitWorkspace, WorkspaceLineWindow, normalize_git_blob, read_git_workspace_base_entry,
};
use codepursuit_protocol::WorkspaceMutationId;
use codepursuit_storage::{CodingIntegrationPoint, MutationBlobInput, PrepareMutationRequest};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct IntegrationRequest {
    task_id: String,
    path: String,
    source_version: String,
    #[serde(default)]
    read_version: Option<String>,
}

impl IntegrationRequest {
    fn parse(json: &str) -> Result<Self, String> {
        let request: Self = serde_json::from_str(json).map_err(|error| error.to_string())?;
        if !valid_coding_task_id(&request.task_id) {
            return Err("task_id must be a canonical coding task ID".into());
        }
        WorkspaceRelativePathV1::new(request.path.clone()).map_err(|error| error.to_string())?;
        if !request
            .source_version
            .strip_prefix("sha256:")
            .is_some_and(|digest| Sha256Digest::from_lower_hex(digest).is_ok())
        {
            return Err(
                "source_version must be the sha256 version from the selected file preview".into(),
            );
        }
        Ok(request)
    }
}

pub(super) struct IntegrationSource {
    pub(super) base: ExpectedWorkspaceBaseV1,
    pub(super) bytes: Option<Vec<u8>>,
    mode: &'static str,
}

struct IntegrationMaterial {
    request: PrepareMutationRequest,
    resources: Vec<String>,
    owner: Arc<crate::session::SessionOwnerLock>,
}

pub(super) fn capture_source(
    workspace: &ManagedWorkspace,
    path: &WorkspaceRelativePathV1,
) -> Result<IntegrationSource, String> {
    let (base, bytes) = workspace
        .snapshot_mutation_base(path)
        .map_err(|error| error.to_string())?;
    if let Some(bytes) = &bytes {
        let text = std::str::from_utf8(bytes).map_err(|_| "integration requires UTF-8 text")?;
        if text.contains('\0') {
            return Err("integration does not apply binary files".into());
        }
    }
    let mode = git_mode(&base)?;
    Ok(IntegrationSource { base, bytes, mode })
}

// Git records executable semantics; the complete original mode remains in the
// expected-base identity used by managed publication.
fn git_mode(base: &ExpectedWorkspaceBaseV1) -> Result<&'static str, String> {
    match base {
        ExpectedWorkspaceBaseV1::Absent => Ok("000000"),
        ExpectedWorkspaceBaseV1::Existing { identity, .. } => {
            let mode = ManagedWorkspace::ordinary_permissions_from_identity(identity)
                .ok_or("file permissions are unavailable")?;
            Ok(if mode & 0o100 != 0 {
                "100755"
            } else {
                "100644"
            })
        }
    }
}

pub(super) fn source_version(
    scope: &serde_json::Value,
    path: &str,
    source: &IntegrationSource,
) -> String {
    let content = match &source.base {
        ExpectedWorkspaceBaseV1::Absent => None,
        ExpectedWorkspaceBaseV1::Existing { content, .. } => {
            Some((content.digest().to_lower_hex(), content.size_bytes()))
        }
    };
    version_for_content(scope, path, source.mode, content)
}

fn version_for_content(
    scope: &serde_json::Value,
    path: &str,
    mode: &str,
    content: Option<(String, u64)>,
) -> String {
    super::changes::version(scope, &("raw-integration-source-v1", path, mode, content))
}

enum LastIntegration {
    Initial,
    Deleted,
    File(Vec<u8>),
}

// The accepted parent content can include both shared and parent-only edits.
// Undo only the ranges recorded as parent-only, then verify the child version.
fn previous_candidate(
    history: Vec<CodingIntegrationPoint>,
    root: &serde_json::Value,
    path: &str,
    mode: &str,
) -> Result<LastIntegration, String> {
    let mut previous = LastIntegration::Initial;
    for point in history {
        let scope = super::changes::integration_scope(&point.task, root);
        let candidate = match point.parent_edits {
            None => point.proposed,
            Some(edits) => {
                let (LastIntegration::File(child), Some(combined)) = (previous, point.proposed)
                else {
                    return Err(
                        "Missing the previous file needed to verify the child version.".into(),
                    );
                };
                let edits: Vec<[usize; 4]> = serde_json::from_str(&edits)
                    .map_err(|_| "Invalid edit ranges for the last coding integration.")?;
                Some(merge::restore_candidate(&child, &combined, &edits)?)
            }
        };
        let content = candidate
            .as_ref()
            .map(|bytes| (format!("{:x}", Sha256::digest(bytes)), bytes.len() as u64));
        let candidate_mode = if content.is_some() { mode } else { "000000" };
        if version_for_content(&scope, path, candidate_mode, content) != point.source_version {
            return Err("The last integrated child version could not be verified. Review the file contents and executable mode before integrating.".into());
        }
        previous = candidate.map_or(LastIntegration::Deleted, LastIntegration::File);
    }
    Ok(previous)
}

pub(crate) fn is_integration_intent(intent: &ToolIntent) -> bool {
    intent.normalized_operation() == MANAGED_MUTATION_OPERATION_NAME_V1
        && intent
            .resources()
            .iter()
            .any(|resource| resource.starts_with("coding-source:"))
}

impl CodingChildRegistry {
    pub(super) fn integration_intent(
        &self,
        call: &FinalizedToolCall,
    ) -> Result<ToolIntent, RuntimePortError> {
        let input = IntegrationRequest::parse(call.arguments()).map_err(planning_error)?;
        let binding = ToolIntentBindingV1::new(
            self.parent_session_id.clone(),
            TurnId::new("coding-integration-planning").expect("fixed Turn ID"),
            call.attempt_id().clone(),
            call.tool_call_id().clone(),
            IntentDigest::new("coding-integration-planning").expect("fixed intent ID"),
            EffectId::new("coding-integration-planning").expect("fixed effect ID"),
        );
        let material = self
            .integration_material(&input, binding)
            .map_err(planning_error)?;
        integration_intent_from_request(&material.request, material.resources)
            .map_err(planning_error)
    }

    pub(crate) fn integration_request(
        &self,
        session: &SessionId,
        turn: &TurnId,
        attempt: &ModelAttemptId,
        proposal: &ToolProposal,
        intent: &ToolIntent,
    ) -> Result<
        (
            PrepareMutationRequest,
            Arc<crate::session::SessionOwnerLock>,
        ),
        BuiltinToolError,
    > {
        let input = IntegrationRequest::parse(proposal.finalized_arguments())
            .map_err(BuiltinToolError::InvalidArguments)?;
        let binding = ToolIntentBindingV1::new(
            session.clone(),
            turn.clone(),
            attempt.clone(),
            proposal.tool_call_id().clone(),
            intent.digest().clone(),
            intent.effect().effect_id().clone(),
        );
        let material = self
            .integration_material(&input, binding)
            .map_err(BuiltinToolError::InvalidArguments)?;
        let rebuilt = integration_intent_from_request(&material.request, material.resources)?;
        if rebuilt != *intent {
            return Err(BuiltinToolError::ManagedBaseChanged);
        }
        Ok((material.request, material.owner))
    }

    fn integration_material(
        &self,
        input: &IntegrationRequest,
        binding: ToolIntentBindingV1,
    ) -> Result<IntegrationMaterial, String> {
        let source = self.open_stopped_workspace(&input.task_id)?;
        let path =
            WorkspaceRelativePathV1::new(input.path.clone()).map_err(|error| error.to_string())?;
        let history = self.integration_history(&source.scope, &path)?;
        prepare_stopped_integration(&self.workspace, source, input, binding, history)
    }

    pub(super) fn integration_history(
        &self,
        scope: &serde_json::Value,
        path: &WorkspaceRelativePathV1,
    ) -> Result<Vec<CodingIntegrationPoint>, String> {
        let child = scope["child_session_id"]
            .as_str()
            .ok_or("coding child identity is unavailable")?;
        self.parent_store
            .as_ref()
            .ok_or("current parent coding store is unavailable")?
            .read_coding_integration_history(self.workspace.binding().workspace_id(), path, child)
            .map_err(coding_output_storage_cause)
    }
}

fn prepare_stopped_integration(
    parent: &ManagedWorkspace,
    source: super::changes::StoppedCodingWorkspace,
    input: &IntegrationRequest,
    binding: ToolIntentBindingV1,
    history: Vec<CodingIntegrationPoint>,
) -> Result<IntegrationMaterial, String> {
    let (request, resources) = prepare_integration(
        parent,
        &source.workspace,
        &source.prepared,
        &source.scope,
        input,
        binding,
        history,
    )?;
    Ok(IntegrationMaterial {
        request,
        resources,
        owner: source.owner,
    })
}

fn prepare_integration(
    parent: &ManagedWorkspace,
    workspace: &ManagedWorkspace,
    prepared: &PreparedGitWorkspace,
    scope: &serde_json::Value,
    input: &IntegrationRequest,
    binding: ToolIntentBindingV1,
    history: Vec<CodingIntegrationPoint>,
) -> Result<(PrepareMutationRequest, Vec<String>), String> {
    let path =
        WorkspaceRelativePathV1::new(input.path.clone()).map_err(|error| error.to_string())?;
    let mut source = capture_source(workspace, &path)?;
    if source_version(scope, &input.path, &source) != input.source_version {
        return Err("source_version changed; preview the selected coding file again".into());
    }
    let started = Instant::now();
    let cancellation = ProcessCancellation::default();
    let remaining = || {
        Duration::from_secs(30)
            .checked_sub(started.elapsed())
            .ok_or_else(|| "coding integration preparation timed out".to_owned())
    };
    let original =
        read_git_workspace_base_entry(workspace, prepared, &path, remaining()?, &cancellation)
            .map_err(|error| error.to_string())?;
    let (expected, parent_bytes) = parent
        .snapshot_mutation_base(&path)
        .map_err(|error| error.to_string())?;
    match (&expected, input.read_version.as_deref()) {
        (ExpectedWorkspaceBaseV1::Existing { identity, content }, Some(version)) => {
            if WorkspaceLineWindow::read_version_for_snapshot(
                parent.binding(),
                &path,
                identity,
                content.digest(),
            ) != version
            {
                return Err(
                    "parent read_version changed; reread the target before integrating".into(),
                );
            }
        }
        (ExpectedWorkspaceBaseV1::Existing { .. }, None) => {
            return Err("an existing parent target requires its read_version".into());
        }
        (ExpectedWorkspaceBaseV1::Absent, Some(_)) => {
            return Err("parent target is absent; omit read_version for a new file".into());
        }
        (ExpectedWorkspaceBaseV1::Absent, None) => {}
    }
    let mut resources = vec![
        format!("coding-task:{}", input.task_id),
        format!("coding-source:{}", input.source_version),
        format!("coding-base:{}", prepared.commit),
    ];
    let deadline = started + Duration::from_secs(30);
    let prior = previous_candidate(history, &scope["root"], &input.path, git_mode(&expected)?)?;
    if let LastIntegration::File(prior) = prior {
        let current=parent_bytes.as_deref().ok_or("The previously integrated parent file is missing. Review the deletion before integrating.")?;
        if std::str::from_utf8(current).is_err() || current.contains(&0) {
            return Err("integration requires a UTF-8 parent file".into());
        }
        if source.mode != "000000" && source.mode != git_mode(&expected)? {
            return Err("integration does not apply executable-mode changes".into());
        }
        if let Some(candidate) = source.bytes.as_mut() {
            if current != prior {
                let (combined, edits) =
                    merge::merge_with_edits(&prior, current, candidate, deadline)?;
                if &combined != candidate {
                    let ranges = serde_json::to_string(&edits).expect("edit coordinates serialize");
                    // Leave room for the rest of the bounded Headless approval reply.
                    if ranges.len() > 32 * 1024 {
                        return Err("Too many separate parent edits to preview safely. Review and apply the changes manually.".into());
                    }
                    resources.push(format!("coding-merged:v1:{ranges}"));
                    *candidate = combined;
                }
            }
        } else if current != prior {
            return Err("Delete conflict. The parent changed after the last integration. Review the file before removing it.".into());
        }
    } else if matches!(prior, LastIntegration::Deleted) {
        if parent_bytes.is_some() {
            return Err("A parent file now occupies the previously deleted path. Review it before integrating.".into());
        }
        if original
            .as_ref()
            .is_some_and(|entry| entry.mode != source.mode)
        {
            return Err("integration does not apply executable-mode changes".into());
        }
    } else if let Some(original) = &original {
        if !matches!(original.mode.as_str(), "100644" | "100755") {
            return Err("integration supports ordinary files only".into());
        }
        if source.mode != "000000" && source.mode != original.mode {
            return Err("integration does not apply executable-mode changes".into());
        }
        let Some(bytes) = parent_bytes.as_deref() else {
            return Err("parent target is missing relative to the original commit".into());
        };
        if git_mode(&expected)? != original.mode {
            return Err("parent executable mode differs from the original commit".into());
        }
        if std::str::from_utf8(bytes).is_err() || bytes.contains(&0) {
            return Err("integration requires a UTF-8 parent file".into());
        }
        let oid = normalize_git_blob(
            workspace,
            prepared,
            &path,
            bytes,
            remaining()?,
            &cancellation,
        )
        .map_err(|error| error.to_string())?;
        if oid != original.object_oid {
            return Err("parent content differs from the original commit; resolve this conflict before integrating".into());
        }
    } else if !matches!(expected, ExpectedWorkspaceBaseV1::Absent) {
        return Err("the candidate is new but a parent file already occupies this path".into());
    }
    #[cfg(test)]
    tests::after_git_preparation();
    let final_version = source_version(scope, &input.path, &capture_source(workspace, &path)?);
    if final_version != input.source_version {
        return Err(
            "source_version changed during preparation; preview the selected coding file again"
                .into(),
        );
    }
    if parent_bytes.is_none() && source.bytes.is_none() {
        return Err("the selected candidate no longer exists".into());
    }
    let operation = if source.bytes.is_none() {
        ManagedMutationOperation::Delete
    } else if parent_bytes.is_none() {
        ManagedMutationOperation::Create
    } else {
        ManagedMutationOperation::Replace
    };
    let mutation_id = WorkspaceMutationId::new(format!(
        "builtin-mutation:{}:{}",
        binding.attempt_id().as_str(),
        binding.tool_call_id().as_str()
    ))
    .map_err(|error| error.to_string())?;
    let proposed = source
        .bytes
        .map(|bytes| {
            MutationBlobInput::new(
                bytes,
                "text/plain; charset=utf-8",
                CasSensitivity::Workspace,
            )
        })
        .transpose()
        .map_err(|error| error.to_string())?;
    let backup = parent_bytes
        .map(|bytes| {
            MutationBlobInput::new(bytes, "application/octet-stream", CasSensitivity::Workspace)
        })
        .transpose()
        .map_err(|error| error.to_string())?;
    let mut request = PrepareMutationRequest::new(
        mutation_id,
        parent.binding().workspace_id().clone(),
        path,
        operation,
        expected,
        proposed,
        backup,
        binding,
    )
    .map_err(|error| error.to_string())?;
    if operation == ManagedMutationOperation::Create && source.mode == "100755" {
        request = request
            .with_proposed_permissions(0o700)
            .map_err(|error| error.to_string())?;
    }
    Ok((request, resources))
}

fn integration_intent_from_request(
    request: &PrepareMutationRequest,
    source_resources: Vec<String>,
) -> Result<ToolIntent, BuiltinToolError> {
    let record = request.record();
    let base = managed_intent(record.workspace_id().clone(), record)?;
    let mut resources = base.resources().to_vec();
    resources.extend(source_resources);
    ToolIntent::new(
        base.tool_call_id().clone(),
        base.principal().clone(),
        base.normalized_operation(),
        base.normalized_arguments(),
        resources,
        vec![],
        base.effects().to_vec(),
    )
    .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_platform::{
        ReferenceDirectory, capture_git_materialization_policy, prepare_git_workspace,
    };
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::Command;

    thread_local! {
        static AFTER_GIT_PREPARATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn after_git_preparation() {
        if let Some(observer) = AFTER_GIT_PREPARATION.with_borrow_mut(Option::take) {
            observer();
        }
    }

    fn git(root: &Path, args: &[&str]) -> Vec<u8> {
        let output = Command::new("/usr/bin/git")
            .args(args)
            .current_dir(root)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    struct Fixture {
        _temp: tempfile::TempDir,
        parent: ManagedWorkspace,
        child: ManagedWorkspace,
        prepared: PreparedGitWorkspace,
        scope: serde_json::Value,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("parent");
            let child = temp.path().join("child");
            fs::create_dir(&root).unwrap();
            fs::create_dir(&child).unwrap();
            git(&root, &["init", "--quiet"]);
            git(&root, &["config", "core.autocrlf", "false"]);
            git(&root, &["config", "core.eol", "lf"]);
            fs::write(root.join(".gitattributes"), "line.txt text eol=crlf\n").unwrap();
            fs::write(root.join("clean.py"), "value = 17\n").unwrap();
            fs::write(root.join("dirty.py"), "value = 17\n").unwrap();
            fs::write(root.join("remove.txt"), "remove me\n").unwrap();
            fs::write(root.join("line.txt"), "value = 17\r\n").unwrap();
            fs::write(root.join("check.sh"), "#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(root.join("check.sh"), fs::Permissions::from_mode(0o700)).unwrap();
            git(&root, &["add", "."]);
            git(&root, &["commit", "--quiet", "-m", "H"]);
            let commit = String::from_utf8(git(&root, &["rev-parse", "HEAD"]))
                .unwrap()
                .trim()
                .to_owned();
            fs::write(root.join("dirty.py"), "value = 23\n").unwrap();
            git(&root, &["add", "dirty.py"]);
            fs::write(root.join("dirty.py"), "value = 29\n").unwrap();
            fs::write(root.join("note.txt"), "parent note\n").unwrap();
            let parent =
                ManagedWorkspace::open(&root, WorkspaceId::new("integration-parent").unwrap())
                    .unwrap();
            let child =
                ManagedWorkspace::open(&child, WorkspaceId::new("integration-child").unwrap())
                    .unwrap();
            let reference = ReferenceDirectory::open("parent", &root).unwrap();
            let cancel = ProcessCancellation::default();
            let policy =
                capture_git_materialization_policy(&reference, Duration::from_secs(30), &cancel)
                    .unwrap();
            let prepared = prepare_git_workspace(
                &child,
                &reference,
                &commit,
                &policy,
                Duration::from_secs(30),
                &cancel,
            )
            .unwrap();
            let scope = serde_json::json!({"task_id":"coding-task-111111111111111111111111", "end":12, "root_identity":child.binding().root_identity().as_bytes(), "base_commit":commit});
            Self {
                _temp: temp,
                parent,
                child,
                prepared,
                scope,
            }
        }

        fn input(&self, path: &str) -> IntegrationRequest {
            let path_value = WorkspaceRelativePathV1::new(path).unwrap();
            let source = capture_source(&self.child, &path_value).unwrap();
            let read_version = match self.parent.inspect_expected_base(&path_value).unwrap() {
                ExpectedWorkspaceBaseV1::Absent => None,
                ExpectedWorkspaceBaseV1::Existing { identity, content } => {
                    Some(WorkspaceLineWindow::read_version_for_snapshot(
                        self.parent.binding(),
                        &path_value,
                        &identity,
                        content.digest(),
                    ))
                }
            };
            IntegrationRequest {
                task_id: self.scope["task_id"].as_str().unwrap().into(),
                path: path.into(),
                source_version: source_version(&self.scope, path, &source),
                read_version,
            }
        }

        fn prepare(
            &self,
            input: &IntegrationRequest,
        ) -> Result<(PrepareMutationRequest, Vec<String>), String> {
            prepare_integration(
                &self.parent,
                &self.child,
                &self.prepared,
                &self.scope,
                input,
                ToolIntentBindingV1::new(
                    SessionId::new("parent").unwrap(),
                    TurnId::new("turn").unwrap(),
                    ModelAttemptId::new("attempt").unwrap(),
                    ToolCallId::new("integrate").unwrap(),
                    IntentDigest::new("intent").unwrap(),
                    EffectId::new("effect").unwrap(),
                ),
                Vec::new(),
            )
        }
    }

    #[test]
    fn coding_integration_material_preserves_parent_state_and_expected_base() {
        let fixture = Fixture::new();
        let root = fixture.parent.root_path();
        let index = fs::read(root.join(".git/index")).unwrap();
        fs::write(fixture.child.root_path().join("clean.py"), "value = 37\n").unwrap();
        let input = fixture.input("clean.py");
        let (request, resources) = fixture.prepare(&input).unwrap();
        assert_eq!(
            request.record().operation(),
            ManagedMutationOperation::Replace
        );
        assert_eq!(request.proposed().unwrap().bytes(), b"value = 37\n");
        assert_eq!(request.backup().unwrap().bytes(), b"value = 17\n");
        let intent = integration_intent_from_request(&request, resources).unwrap();
        assert_eq!(
            intent.normalized_arguments(),
            request.record().canonical_intent_arguments()
        );
        assert!(is_integration_intent(&intent));
        assert_eq!(intent.effect().recovery(), &EffectRecovery::ManualRecovery);
        assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
        assert_eq!(fs::read(root.join("dirty.py")).unwrap(), b"value = 29\n");
        assert_eq!(fs::read(root.join("note.txt")).unwrap(), b"parent note\n");
        fs::write(root.join("clean.py"), "parent edited while approving\n").unwrap();
        let changed = fixture
            .parent
            .inspect_expected_base(&WorkspaceRelativePathV1::new("clean.py").unwrap())
            .unwrap();
        assert_ne!(&changed, request.record().expected_base());
        assert!(
            fixture
                .prepare(&input)
                .unwrap_err()
                .contains("read_version changed")
        );
    }

    #[test]
    fn coding_integration_material_rejects_parent_and_candidate_conflicts() {
        let fixture = Fixture::new();
        fs::write(fixture.child.root_path().join("dirty.py"), "value = 37\n").unwrap();
        assert!(
            fixture
                .prepare(&fixture.input("dirty.py"))
                .unwrap_err()
                .contains("parent content differs")
        );
        fs::write(fixture.child.root_path().join("note.txt"), "parent note\n").unwrap();
        assert!(
            fixture
                .prepare(&fixture.input("note.txt"))
                .unwrap_err()
                .contains("already occupies")
        );
        fs::write(fixture.child.root_path().join("clean.py"), "value = 37\n").unwrap();
        let input = fixture.input("clean.py");
        fs::write(fixture.child.root_path().join("clean.py"), "value = 41\n").unwrap();
        assert!(
            fixture
                .prepare(&input)
                .unwrap_err()
                .contains("source_version changed")
        );
    }

    #[test]
    fn coding_integration_rechecks_source_after_git_preparation() {
        let fixture = Fixture::new();
        let path = fixture.child.root_path().join("clean.py");
        fs::write(&path, "value = 37\n").unwrap();
        let input = fixture.input("clean.py");
        AFTER_GIT_PREPARATION.with_borrow_mut(|observer| {
            *observer = Some(Box::new(move || {
                fs::write(path, "value = 41\n").unwrap();
            }));
        });
        let result = fixture.prepare(&input);
        assert_eq!(
            fs::read(fixture.child.root_path().join("clean.py")).unwrap(),
            b"value = 41\n"
        );
        assert!(
            result.is_err_and(|error| error.contains("source_version changed")),
            "the candidate changed after capture while the original Git checks ran"
        );
        assert_eq!(
            fs::read(fixture.parent.root_path().join("clean.py")).unwrap(),
            b"value = 17\n"
        );
    }

    #[test]
    fn coding_integration_keeps_original_owner_during_material_handoff() {
        let fixture = Fixture::new();
        fs::write(fixture.child.root_path().join("clean.py"), "value = 37\n").unwrap();
        let input = fixture.input("clean.py");
        let database = fixture._temp.path().join("child-runtime.db");
        let owner = crate::session::acquire_owner_lock(&database).unwrap();
        let material = prepare_stopped_integration(
            &fixture.parent,
            super::super::changes::StoppedCodingWorkspace {
                workspace: fixture.child,
                prepared: fixture.prepared,
                scope: fixture.scope,
                owner,
            },
            &input,
            ToolIntentBindingV1::new(
                SessionId::new("parent").unwrap(),
                TurnId::new("turn").unwrap(),
                ModelAttemptId::new("attempt").unwrap(),
                ToolCallId::new("integrate").unwrap(),
                IntentDigest::new("intent").unwrap(),
                EffectId::new("effect").unwrap(),
            ),
            Vec::new(),
        )
        .unwrap();
        assert_eq!(
            material.request.proposed().unwrap().bytes(),
            b"value = 37\n"
        );
        assert!(matches!(
            crate::session::acquire_owner_lock(&database),
            Err(crate::session::SessionRuntimeError::OwnerBusy { .. })
        ));
        drop(material);
        drop(crate::session::acquire_owner_lock(&database).unwrap());
    }

    #[test]
    fn coding_integration_material_handles_crlf_exec_new_and_deleted_files() {
        let fixture = Fixture::new();
        fs::write(fixture.child.root_path().join("line.txt"), "value = 37\r\n").unwrap();
        let (request, _) = fixture.prepare(&fixture.input("line.txt")).unwrap();
        assert_eq!(request.backup().unwrap().bytes(), b"value = 17\r\n");
        assert_eq!(request.proposed().unwrap().bytes(), b"value = 37\r\n");
        fs::write(
            fixture.child.root_path().join("check.sh"),
            "#!/bin/sh\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(
            fixture.child.root_path().join("check.sh"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let (request, _) = fixture.prepare(&fixture.input("check.sh")).unwrap();
        let ExpectedWorkspaceBaseV1::Existing { identity, .. } = request.record().expected_base()
        else {
            panic!("existing script")
        };
        assert_eq!(
            ManagedWorkspace::ordinary_permissions_from_identity(identity),
            Some(0o700)
        );
        fs::set_permissions(
            fixture.child.root_path().join("check.sh"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        assert!(
            fixture
                .prepare(&fixture.input("check.sh"))
                .unwrap_err()
                .contains("executable-mode changes")
        );
        fs::write(fixture.child.root_path().join("new.txt"), "new value\n").unwrap();
        assert_eq!(
            fixture
                .prepare(&fixture.input("new.txt"))
                .unwrap()
                .0
                .record()
                .operation(),
            ManagedMutationOperation::Create
        );
        fs::remove_file(fixture.child.root_path().join("remove.txt")).unwrap();
        let (request, _) = fixture.prepare(&fixture.input("remove.txt")).unwrap();
        assert_eq!(
            request.record().operation(),
            ManagedMutationOperation::Delete
        );
        assert!(request.proposed().is_none());
        assert_eq!(request.backup().unwrap().bytes(), b"remove me\n");
    }
}
