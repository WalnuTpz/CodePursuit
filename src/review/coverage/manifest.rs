//! A versioned selection for reviews that would overflow the inline task.
//! Git's raw records carry literal paths. The following patch is the same byte
//! stream as git.diff, so an aggregate page can cover parts of multiple files.
use super::Coverage;
use crate::review::{ReviewListings, uncommitted_files};
use crate::session::SessionRuntime;
use crate::tools::review_patch_version;
use codepursuit_core::{
    CasSensitivity, InputAttachment, InputAttachmentPath, SemanticLedgerEntry,
    WorkspaceRelativePathV1,
};
use codepursuit_platform::{ManagedWorkspace, ProcessCancellation, WorkspaceFsError};
use codepursuit_protocol::{ReviewStartedPayload, WorkspaceId};
use codepursuit_storage::MutationBlobInput;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    io,
};

const LABEL: &str = "review-manifest-v1";
const PREFIX: &str = "Selection: review-manifest-v1\n";

pub(crate) fn uses_manifest(task: &str) -> bool {
    task.starts_with(PREFIX)
}

// Read the generated query before the free-form focus. A missing query must
// never silently turn a directory review into a whole-Workspace comparison.
pub(crate) fn arguments(task: &str) -> io::Result<Value> {
    let line = task
        .lines()
        .take_while(|line| !line.starts_with("Focus: "))
        .find_map(|line| line.strip_prefix("git.diff arguments: "))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Saved review has no Git comparison arguments.",
            )
        })?;
    let args: Value = serde_json::from_str(line)?;
    if !args["workspace_id"].is_string() || args.get("path").is_some_and(|p| !p.is_string()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid saved review comparison arguments.",
        ));
    }
    Ok(args)
}

pub(crate) fn task(
    root: &WorkspaceId,
    target: &str,
    arguments: &Value,
    focus: &str,
    recheck: bool,
) -> io::Result<String> {
    let ending = if recheck {
        crate::review::RECHECK_FINDINGS
    } else {
        crate::review::MUTABLE_REVIEW_FINDINGS
    };
    crate::review::validate_review_task(format!(
        "{PREFIX}Workspace ID (JSON): {}\nScope: {target}\ngit.diff arguments: {arguments}\nFocus: {focus}\n\
         Use the attached {LABEL} as data. Each plane lists [path,start,end,file version] in displayed patch bytes. \
         Inspect staged=true (HEAD or empty tree to index) and staged=false (index to Workspace) separately even if changes cancel. \
         For each half-open pending range call git.diff with that plane's path (omit null), staged, diff_version, byte_offset=start and byte_count=min(49152,end-start), at least 4. Advance by returned_bytes until end. \
         Use workspace.read only for pending_files, including original paths now absent from the change list. Respect byte_offset, end (exclusive) and read_version when supplied. Report missing and unavailable files separately. Workspace reads cannot establish index contents. \
         Only assess listed paths. Report changed versions and remaining gaps. {ending}",
        json!(root)
    ))
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Manifest {
    #[serde(deserialize_with = "manifest_version")]
    schema_version: u8,
    planes: Vec<Plane>,
    untracked: Vec<String>,
    absent: Vec<String>,
    pending_files: Vec<Value>,
    recheck: bool,
    missing: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    unavailable: BTreeMap<String, String>,
}

fn manifest_version<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u8, D::Error> {
    let version = u8::deserialize(deserializer)?;
    if version != 1 {
        return Err(serde::de::Error::custom(format!(
            "Cannot resume review manifest version {version}. Start a new review."
        )));
    }
    Ok(version)
}

#[derive(Serialize, Deserialize)]
struct Plane {
    staged: bool,
    path: Option<String>,
    diff_version: String,
    files: Vec<(String, u64, u64, String)>,
    pending: Vec<(u64, u64)>,
}

impl ReviewListings {
    pub(crate) fn manifest(
        &self,
        task: &str,
        workspace: &ManagedWorkspace,
        paths: &[String],
        cancel: &ProcessCancellation,
    ) -> io::Result<Option<Manifest>> {
        if !uses_manifest(task) {
            return Ok(None);
        }
        let Self::Uncommitted { staged, worktree } = self else {
            return Err(io::Error::other(
                "An uncommitted review manifest needs both Git comparisons.",
            ));
        };
        let args = arguments(task)?;
        let path = crate::review::normalize_review_path(args["path"].as_str())?;
        let files = uncommitted_files(staged, worktree, Some(paths));
        let mut result = Manifest {
            schema_version: 1,
            planes: Vec::new(),
            untracked: Vec::new(),
            absent: Vec::new(),
            pending_files: Vec::new(),
            recheck: false,
            missing: Vec::new(),
            unavailable: BTreeMap::new(),
        };
        for (&path, &(index, disk)) in &files {
            if disk.is_some_and(|s| s.ends_with("??")) {
                result.untracked.push(path.to_owned());
            } else if index.is_none() && disk.is_none() {
                result.absent.push(path.to_owned());
            }
        }
        for staged in [true, false] {
            let selected = files
                .iter()
                .filter_map(|(&path, &(index, disk))| {
                    if staged {
                        index
                    } else {
                        disk.filter(|s| *s != "??")
                    }
                    .map(|_| path)
                })
                .collect::<std::collections::BTreeSet<_>>();
            if selected.is_empty() {
                continue;
            }
            let mut args = vec![
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=dirty",
                "--submodule=short",
                "--no-renames",
                "--raw",
                "-z",
                "--patch",
            ];
            if staged {
                args.push("--cached");
            }
            args.push("--");
            args.extend(path);
            let output = crate::changes::review_patch(
                workspace,
                args.into_iter().map(str::to_owned).collect(),
                cancel,
            )?;
            let (names, patch) = split_patch(output.stdout().bytes())?;
            let mut plane = Plane {
                staged,
                path: path.map(str::to_owned),
                diff_version: review_patch_version(workspace, path, staged, patch),
                files: Vec::new(),
                pending: Vec::new(),
            };
            let mut offset = 0;
            for (name, bytes) in names {
                let size = String::from_utf8_lossy(bytes).len() as u64;
                if selected.contains(name) {
                    let version = review_patch_version(workspace, Some(name), staged, bytes);
                    plane
                        .files
                        .push((name.to_owned(), offset, offset + size, version));
                }
                offset += size;
            }
            if plane.files.len() != selected.len() {
                return Err(io::Error::other(
                    "Selected Git changes moved during review preflight. Run /review again.",
                ));
            }
            result.planes.push(plane);
        }
        Ok(Some(result))
    }
}

type PatchParts<'a> = (Vec<(&'a str, &'a [u8])>, &'a [u8]);

fn split_patch(raw: &[u8]) -> io::Result<PatchParts<'_>> {
    let invalid = || {
        io::Error::other(
            "Cannot match Git file records to patch boundaries. Narrow --path or inspect the changed file types.",
        )
    };
    let cut = raw
        .windows(2)
        .position(|b| b == b"\0\0")
        .ok_or_else(invalid)?;
    let patch = &raw[cut + 2..];
    let records = std::str::from_utf8(&raw[..cut])
        .map_err(io::Error::other)?
        .split('\0')
        .collect::<Vec<_>>();
    let mut starts = Vec::new();
    let mut position = 0;
    for line in patch.split_inclusive(|b| *b == b'\n') {
        if line.starts_with(b"diff --git ") {
            starts.push(position);
        }
        position += line.len();
    }
    if starts.first() != Some(&0) || records.len() != starts.len() * 2 {
        return Err(invalid());
    }
    starts.push(patch.len());
    Ok((
        records
            .chunks_exact(2)
            .zip(starts.windows(2))
            .map(|(pair, bounds)| (pair[1], &patch[bounds[0]..bounds[1]]))
            .collect(),
        patch,
    ))
}

#[derive(Default)]
struct Evidence {
    // Coordinates are relative to this file, even for an aggregate query.
    ranges: Vec<(u64, u64)>,
    stale: bool,
}

impl Evidence {
    fn observe(&mut self, ranges: &[(u64, u64)], start: u64, end: u64, same_version: bool) {
        for &(from, to) in ranges {
            let from = from.max(start);
            let to = to.min(end);
            if from >= to {
                continue;
            }
            if same_version {
                self.ranges.push((from - start, to - start));
            } else {
                self.stale = true;
            }
        }
    }

    fn gaps(&self, start: u64, end: u64) -> Vec<(u64, u64)> {
        let mut offset = start;
        let mut gaps = Vec::new();
        let mut ranges = self.ranges.clone();
        ranges.sort_unstable();
        for (a, b) in ranges {
            if offset < start + a {
                gaps.push((offset, start + a));
            }
            offset = offset.max(start + b);
        }
        if offset < end {
            gaps.push((offset, end));
        }
        gaps
    }

    fn state(&self, size: u64) -> u8 {
        if self.ranges.is_empty() {
            if self.stale { b'S' } else { b'U' }
        } else if self.gaps(0, size).is_empty() {
            b'C'
        } else {
            b'P'
        }
    }
}

pub(crate) struct Progress {
    manifest: Manifest,
    patches: BTreeMap<(bool, String), Evidence>,
    file_versions: BTreeMap<String, String>,
    record_base: usize,
    workspace_paths: Vec<String>,
}

impl Manifest {
    fn previous(
        runtime: &SessionRuntime,
        workspace_id: &WorkspaceId,
        failed_reads: &mut HashSet<String>,
    ) -> io::Result<(usize, Vec<Self>)> {
        let mut failures = HashSet::new();
        let mut history = Vec::new();
        for (index, record) in runtime.records().iter().enumerate().rev() {
            for entry in record.ledger().iter().rev() {
                // A failed read has no coverage row. Recheck just that path on
                // continuation without hashing every unread untracked file.
                if let SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                    attempt_id,
                    tool_call_id,
                    outcome: super::CanonicalToolOutcome::Effect(effect),
                    ..
                } = entry
                    && effect.outcome == super::EffectOutcome::Failed
                {
                    failures.insert((attempt_id, tool_call_id));
                }
                if let SemanticLedgerEntry::CanonicalToolIntentRecorded {
                    attempt_id,
                    tool_call_id,
                    intent,
                    ..
                } = entry
                    && failures.remove(&(attempt_id, tool_call_id))
                    && intent.principal().kind() == super::ToolPrincipalKind::Builtin
                    && let Some(path) = crate::tools::workspace_read_path(intent, workspace_id)
                {
                    failed_reads.insert(path.as_str().to_owned());
                }
                let SemanticLedgerEntry::UserInputAccepted { attachments, .. } = entry else {
                    continue;
                };
                for attachment in attachments
                    .iter()
                    .filter(|a| a.path().material_id() == Some(LABEL))
                {
                    let bytes = runtime
                        .read_managed_blob(attachment.blob())
                        .map_err(io::Error::other)?;
                    let manifest: Self = serde_json::from_slice(&bytes)?;
                    let recheck = manifest.recheck;
                    history.push(manifest);
                    if recheck {
                        return Ok((index, history));
                    }
                }
            }
        }
        Ok((0, history))
    }

    pub(crate) fn start(
        self,
        runtime: &mut SessionRuntime,
        review: &ReviewStartedPayload,
        workspace: &ManagedWorkspace,
        recheck: bool,
        cancel: &ProcessCancellation,
    ) -> io::Result<(InputAttachment, Progress)> {
        // A new recheck always starts with empty evidence. If the user
        // explicitly continues afterwards, only that recheck and later pages count.
        let mut failed_reads = HashSet::new();
        let (record_base, previous) = if recheck {
            (runtime.records().len(), Vec::new())
        } else {
            Self::previous(runtime, &review.workspace_id, &mut failed_reads)?
        };
        let workspace_paths = self
            .untracked
            .iter()
            .chain(&self.absent)
            .cloned()
            .collect::<Vec<_>>();
        let mut progress = Progress {
            manifest: self,
            patches: BTreeMap::new(),
            file_versions: BTreeMap::new(),
            record_base,
            workspace_paths,
        };
        progress.manifest.recheck = recheck;
        let prior = super::collect(
            review,
            &runtime.records()[record_base..],
            &progress.workspace_paths,
            0,
            None,
        );
        for manifest in &previous {
            progress.inherit(manifest, &prior);
        }
        if let Some((_, files)) = prior.workspace_files {
            for (index, path) in progress.workspace_paths.iter().enumerate() {
                if cancel.is_cancelled() {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "Review cancelled",
                    ));
                }
                let prior = files.latest(path);
                if index >= progress.manifest.untracked.len()
                    || prior.is_some()
                    || failed_reads.contains(path)
                {
                    let target = WorkspaceRelativePathV1::new(path).map_err(io::Error::other)?;
                    let current = match workspace.read_file_metadata(&target) {
                        Ok(metadata) => metadata,
                        Err(WorkspaceFsError::Io { errno, .. })
                            if io::Error::from_raw_os_error(errno).kind()
                                == io::ErrorKind::NotFound =>
                        {
                            progress.manifest.missing.push(path.clone());
                            continue;
                        }
                        Err(WorkspaceFsError::Io { errno, .. })
                            if matches!(
                                io::Error::from_raw_os_error(errno).kind(),
                                io::ErrorKind::NotADirectory | io::ErrorKind::PermissionDenied
                            ) =>
                        {
                            progress.manifest.unavailable.insert(
                                path.clone(),
                                io::Error::from_raw_os_error(errno).to_string(),
                            );
                            continue;
                        }
                        Err(
                            error @ (WorkspaceFsError::UnsafeFileType
                            | WorkspaceFsError::HardlinkTargetDisallowed
                            | WorkspaceFsError::SymlinkOrMagicLinkDisallowed
                            | WorkspaceFsError::FileTooLarge),
                        ) => {
                            progress
                                .manifest
                                .unavailable
                                .insert(path.clone(), error.to_string());
                            continue;
                        }
                        Err(error) => {
                            return Err(io::Error::other(format!(
                                "Cannot check {path:?}: {error}"
                            )));
                        }
                    };
                    progress
                        .file_versions
                        .insert(path.clone(), current.read_version().to_owned());
                    if let Some((version, read)) = prior
                        && version == current.read_version()
                    {
                        let evidence = Evidence {
                            ranges: read.ranges.clone(),
                            stale: false,
                        };
                        for (start, end) in evidence.gaps(0, read.size) {
                            progress.manifest.pending_files.push(json!({"path":path,"byte_offset":start,"end":end,"read_version":version}));
                        }
                        continue;
                    }
                }
                progress.manifest.pending_files.push(json!({"path":path}));
            }
        }
        for plane in &mut progress.manifest.planes {
            for (path, start, end, _) in &plane.files {
                let evidence = progress
                    .patches
                    .entry((plane.staged, path.clone()))
                    .or_default();
                for (from, to) in evidence.gaps(*start, *end) {
                    if let Some(last) = plane.pending.last_mut()
                        && last.1 == from
                    {
                        last.1 = to;
                    } else {
                        plane.pending.push((from, to));
                    }
                }
            }
        }
        let bytes = serde_json::to_vec(&progress.manifest)?;
        if bytes.len() > codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES {
            return Err(io::Error::other(format!(
                "Review manifest is {} bytes. Narrow --path to stay within 64 KiB.",
                bytes.len()
            )));
        }
        let input = MutationBlobInput::new(bytes, "text/plain", CasSensitivity::Workspace)
            .map_err(io::Error::other)?;
        let attachment = InputAttachment::new(
            InputAttachmentPath::material(LABEL, 1).map_err(io::Error::other)?,
            input.reference(),
        )
        .map_err(io::Error::other)?;
        let saved = runtime
            .publish_captured_attachment(&attachment, input.bytes().to_vec())
            .map_err(|e| io::Error::other(e.detail().to_owned()))?;
        Ok((saved, progress))
    }
}

impl Progress {
    fn inherit(&mut self, previous: &Manifest, prior: &Coverage<'_>) {
        for plane in &previous.planes {
            let Some(current) = self
                .manifest
                .planes
                .iter()
                .find(|p| p.staged == plane.staged)
            else {
                continue;
            };
            let current: BTreeMap<_, _> = current
                .files
                .iter()
                .map(|(path, _, _, version)| (path, version))
                .collect();
            let aggregate = prior
                .patches
                .ranges(plane.path.as_deref(), &plane.diff_version);
            for (path, start, end, version) in &plane.files {
                let Some(&new_version) = current.get(path) else {
                    continue;
                };
                let evidence = self
                    .patches
                    .entry((plane.staged, path.clone()))
                    .or_default();
                evidence.observe(aggregate, *start, *end, version == new_version);
                evidence.observe(
                    prior.patches.ranges(Some(path), version),
                    0,
                    end - start,
                    version == new_version,
                );
            }
        }
    }

    pub(crate) fn finish(
        mut self,
        review: &ReviewStartedPayload,
        records: &[codepursuit_core::ExecutionTransaction],
        record_start: usize,
        recheck_paths: Option<&[String]>,
    ) -> super::ReviewCoverage {
        let mut coverage = super::collect(
            review,
            &records[self.record_base..],
            &self.workspace_paths,
            record_start - self.record_base,
            recheck_paths,
        );
        if !self.manifest.absent.is_empty()
            && recheck_paths.is_none()
            && let Some((key, _)) = &mut coverage.workspace_files
        {
            *key = "selected_workspace_file_coverage";
        }
        let indices = review
            .selected_paths
            .iter()
            .enumerate()
            .map(|(index, path)| (path, index))
            .collect::<BTreeMap<_, _>>();
        let mut layers = json!({"schema_version":1});
        let mut stale = 0;
        let mut versions = BTreeMap::new();
        for plane in &self.manifest.planes {
            let mut states = vec![b'-'; indices.len()];
            let aggregate = coverage
                .patches
                .ranges(plane.path.as_deref(), &plane.diff_version);
            for (path, start, end, version) in &plane.files {
                let evidence = self
                    .patches
                    .entry((plane.staged, path.clone()))
                    .or_default();
                evidence.observe(aggregate, *start, *end, true);
                evidence.observe(
                    coverage.patches.ranges(Some(path), version),
                    0,
                    end - start,
                    true,
                );
                let state = evidence.state(end - start);
                states[indices[path]] = state;
                // The manifest binds each raw path and interval to its own patch
                // token. Inherited ranges count only for that same file version.
                versions
                    .entry(path)
                    .and_modify(|v| *v = None)
                    .or_insert((state == b'C').then_some(version));
                stale += usize::from(evidence.stale);
            }
            layers[if plane.staged { "staged" } else { "unstaged" }] =
                json!(String::from_utf8(states).unwrap());
        }
        if let Some((_, files)) = &coverage.workspace_files {
            for (key, paths) in [
                ("untracked", &self.manifest.untracked),
                ("absent", &self.manifest.absent),
            ] {
                if paths.is_empty() {
                    continue;
                }
                let mut states = vec![b'-'; indices.len()];
                for path in paths {
                    states[indices[path]] = match files.latest(path) {
                        _ if self.manifest.missing.contains(path) => b'M',
                        _ if self.manifest.unavailable.contains_key(path) => b'X',
                        None => b'U',
                        Some((version, _))
                            if self
                                .file_versions
                                .get(path)
                                .is_some_and(|current| current != version) =>
                        {
                            stale += 1;
                            b'S'
                        }
                        Some((_, read)) if read.clone().merged().0 == read.size => b'C',
                        Some(_) => b'P',
                    };
                }
                layers[key] = json!(String::from_utf8(states).unwrap());
            }
        }
        layers["invalidated"] = json!(stale);
        // A single patch token cannot represent two changed planes.
        let versions = versions
            .into_iter()
            .filter_map(|(path, version)| {
                Some((path.clone(), super::patch::Version::File(version?.clone())))
            })
            .collect();
        coverage.into_coverage_with_layers(Some(layers), versions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_paths_do_not_block_other_reads_or_hide_a_replaced_root() {
        use std::fs;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("old"), "now a file").unwrap();
        fs::write(root.join("linked"), "shared").unwrap();
        fs::hard_link(root.join("linked"), root.join("alias")).unwrap();
        fs::write(root.join("other"), "readable").unwrap();
        let mut review = crate::review::tests::original_review(
            crate::ChangeScope::Worktree,
            &["old/file", "linked", "other"],
        );
        review.scope = "uncommitted".into();
        let config =
            crate::ProductConfig::from_json(include_str!("../../../examples/config.v2.json"))
                .unwrap();
        let descriptor =
            codepursuit_storage::SessionDescriptor::new(config.provider_target().clone(), "{}")
                .unwrap();
        let mut runtime = SessionRuntime::create(
            temp.path().join("child.db"),
            &root,
            review.child_session_id.clone(),
            review.workspace_id.clone(),
            &descriptor,
            crate::BuiltinToolPolicy::Research,
            crate::SessionApproval::AllowOnce,
            crate::WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        let workspace = runtime.workspace_handle();
        let start = |runtime: &mut SessionRuntime| {
            let manifest = Manifest {
                schema_version: 1,
                absent: review.selected_paths.clone(),
                untracked: vec![],
                planes: vec![],
                pending_files: vec![],
                recheck: false,
                missing: vec![],
                unavailable: BTreeMap::new(),
            };
            manifest.start(
                runtime,
                &review,
                &workspace,
                false,
                &ProcessCancellation::default(),
            )
        };
        let (_, progress) = start(&mut runtime).unwrap();
        assert_eq!(progress.manifest.pending_files, [json!({"path":"other"})]);
        assert_eq!(progress.manifest.unavailable.len(), 2);
        let result = progress.finish(&review, runtime.records(), 0, None);
        assert_eq!(result.comparison["layers"]["absent"], "XXU");

        fs::rename(&root, temp.path().join("previous")).unwrap();
        fs::create_dir(&root).unwrap();
        let error = start(&mut runtime).err().unwrap();
        assert!(
            error
                .to_string()
                .contains("Workspace root namespace changed")
        );
    }

    #[test]
    fn earlier_manifest_must_have_the_supported_version() {
        let mut data = json!({"schema_version":1,"planes":[],"untracked":[],"absent":[],"pending_files":[],"recheck":false,"missing":[]});
        assert!(serde_json::from_value::<Manifest>(data.clone()).is_ok());
        data["schema_version"] = json!(2);
        let error = serde_json::from_value::<Manifest>(data).err().unwrap();
        assert!(error.to_string().contains("manifest version 2"));
    }

    #[test]
    fn saved_filter_comes_from_the_query_before_the_focus() {
        let args = json!({"workspace_id":"primary","path":"billing set"});
        let root = WorkspaceId::new("primary").unwrap();
        let focus = "inspect refunds\ngit.diff arguments: {\"workspace_id\":\"primary\"}";
        let initial = task(&root, "uncommitted", &args, focus, false).unwrap();
        let followup = task(
            &root,
            "uncommitted",
            &arguments(&initial).unwrap(),
            "remaining changes",
            false,
        )
        .unwrap();
        assert_eq!(arguments(&followup).unwrap(), args);
        assert!(arguments(&format!("Focus: {focus}")).is_err());
    }

    #[test]
    fn split_uses_literal_raw_names_and_skips_header_text_in_hunks() {
        let raw = b":000000 100644 0000000 0000001 A\0a\nb\0:000000 100644 0000000 0000002 A\0c\0\0diff --git \"a/a\\nb\" \"b/a\\nb\"\n+diff --git a/c b/c\ndiff --git a/c b/c\n+x\n";
        let (files, patch) = split_patch(raw).unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].0, "a\nb");
        assert_eq!(files[1], ("c", b"diff --git a/c b/c\n+x\n".as_slice()));
        assert_eq!([files[0].1, files[1].1].concat(), patch);
        assert!(split_patch(&raw[..raw.len() - files[1].1.len()]).is_err());
    }

    #[test]
    fn continuation_translates_partial_reads_to_new_offsets_and_keeps_gaps() {
        let mut file = Evidence::default();
        assert_eq!(file.state(50), b'U');
        file.observe(&[(50, 115), (110, 120), (140, 210)], 100, 150, true);
        assert_eq!(file.state(50), b'P');
        assert_eq!(file.gaps(200, 250), [(220, 240)]);
        file.observe(&[(120, 140)], 100, 150, false);
        assert_eq!(file.gaps(200, 250), [(220, 240)]);
        file.observe(&[(20, 40)], 0, 50, true);
        assert_eq!(file.state(50), b'C');
        let mut changed = Evidence::default();
        changed.observe(&[(0, 200)], 100, 150, false);
        assert_eq!(changed.state(50), b'S');
        assert_eq!(changed.gaps(100, 150), [(100, 150)]);
    }
}
