use super::*;
use codepursuit_core::WorkspaceRootBindingV1;
use std::mem::size_of;

const MAX_GIT_GLOB_RESULTS: usize = 100;
// A record this large cannot be passed to git.read_file (whose path limit is
// 4096 bytes). Bound the parser even for Git trees that cannot be checked out.
const MAX_TREE_RECORD_BYTES: usize = MAX_TOOL_RESULT_BYTES;
const MAX_GIT_GLOB_CACHE_BYTES: usize = 8 * 1024 * 1024;

// Keep raw names and their cumulative end offsets so validation remains a
// property of the requested window, not of the whole matching list.
#[derive(Default)]
struct MatchedPaths {
    names: Vec<u8>,
    ends: Vec<u32>,
}

impl MatchedPaths {
    fn push(&mut self, path: &[u8]) -> bool {
        let end = self.names.len() + path.len();
        let index_bytes = (self.ends.len() + 1) * size_of::<u32>();
        let required = end + index_bytes;
        if required > MAX_GIT_GLOB_CACHE_BYTES {
            return false;
        }
        self.names.extend_from_slice(path);
        self.ends.push(end as u32);
        true
    }

    fn compact(&mut self) {
        self.names.shrink_to_fit();
        self.ends.shrink_to_fit();
    }

    fn page(&self, offset: u64, limit: usize) -> Result<(Vec<String>, bool), TreeError> {
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(self.ends.len());
        let end = start.saturating_add(limit).min(self.ends.len());
        let mut paths = Vec::with_capacity(end - start);
        for index in start..end {
            let begin = if index == 0 {
                0
            } else {
                self.ends[index - 1] as usize
            };
            paths.push(validate_candidate(
                &self.names[begin..self.ends[index] as usize],
                index as u64,
            )?);
        }
        Ok((paths, end < self.ends.len()))
    }
}

struct CachedMatches {
    binding: WorkspaceRootBindingV1,
    commit: String,
    pattern: String,
    paths: Arc<MatchedPaths>,
}

#[derive(Default)]
pub(super) struct GitGlobCache {
    entry: Mutex<Option<CachedMatches>>,
}

impl GitGlobCache {
    fn get(
        &self,
        binding: &WorkspaceRootBindingV1,
        commit: &str,
        pattern: &str,
    ) -> Option<Arc<MatchedPaths>> {
        let entry = self.entry.lock().expect("glob cache lock is not poisoned");
        entry.as_ref().and_then(|entry| {
            (entry.binding == *binding && entry.commit == commit && entry.pattern == pattern)
                .then(|| Arc::clone(&entry.paths))
        })
    }

    fn insert(
        &self,
        binding: &WorkspaceRootBindingV1,
        commit: &str,
        pattern: &str,
        mut paths: MatchedPaths,
        cancellation: &ProcessCancellation,
    ) {
        paths.compact();
        let replacement = CachedMatches {
            binding: binding.clone(),
            commit: commit.to_owned(),
            pattern: pattern.to_owned(),
            paths: Arc::new(paths),
        };
        let evicted = {
            let mut entry = self.entry.lock().expect("glob cache lock is not poisoned");
            if cancellation.is_cancelled() {
                return;
            }
            entry.replace(replacement)
        };
        drop(evicted);
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_id: Option<String>,
    commit: String,
    pattern: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    contains: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    offset: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<usize>,
}

pub(super) struct Arguments {
    pub(super) workspace_id: WorkspaceId,
    commit: String,
    pattern: String,
    contains: Option<String>,
    offset: u64,
    limit: usize,
}

pub(super) fn plan(
    workspace: &ManagedWorkspace,
    linked_workspace: Option<&ManagedWorkspace>,
    arguments: &str,
) -> Result<(String, Vec<String>, EffectRecovery, BuiltinOperation), BuiltinToolError> {
    let wire: Wire = parse_arguments(arguments)?;
    require_schema(wire.schema_version)?;
    let workspace_id = selected_workspace_id(
        workspace,
        linked_workspace,
        wire.workspace_id,
        GIT_GLOB_OPERATION,
    )?;
    git_read_file::validate_commit(&wire.commit, GIT_GLOB_OPERATION)?;
    if invalid_git_glob(&wire.pattern) {
        return Err(BuiltinToolError::InvalidArguments(
            "git.glob pattern must be non-empty, Workspace-relative, and contain no NUL".to_owned(),
        ));
    }
    compile_glob_matcher(&wire.pattern)?;
    if wire.contains.as_ref().is_some_and(|literal| {
        literal.is_empty() || literal.contains('\n') || literal.contains('\0')
    }) {
        return Err(BuiltinToolError::InvalidArguments(
            "git.glob contains must be non-empty and contain no LF or NUL".to_owned(),
        ));
    }
    let offset = wire.offset.unwrap_or(0);
    let limit = wire.limit.unwrap_or(MAX_GIT_GLOB_RESULTS);
    if !(1..=MAX_GIT_GLOB_RESULTS).contains(&limit) {
        return Err(BuiltinToolError::InvalidArguments(format!(
            "git.glob limit must be between 1 and {MAX_GIT_GLOB_RESULTS}"
        )));
    }
    let normalized = Wire {
        schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
        workspace_id: Some(workspace_id.as_str().to_owned()),
        commit: wire.commit.clone(),
        pattern: wire.pattern.clone(),
        contains: wire.contains.clone(),
        offset: Some(offset),
        limit: Some(limit),
    };
    let mut resources = vec![
        format!(
            "git:{}:.:glob",
            workspace_id_resource_component(&workspace_id)
        ),
        workspace_resource(&workspace_id, ".", "read"),
    ];
    if wire.contains.is_some() {
        resources.push(format!(
            "git:{}:.:read_file",
            workspace_id_resource_component(&workspace_id)
        ));
    }
    Ok((
        serialize_arguments(&normalized)?,
        resources,
        EffectRecovery::SafeRetry,
        BuiltinOperation::GitGlob(Arguments {
            workspace_id,
            commit: wire.commit,
            pattern: wire.pattern,
            contains: wire.contains,
            offset,
            limit,
        }),
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TreeError {
    InvalidEntry,
    EntryTooLong,
    IncompleteEntry,
    NonUtf8Path(u64),
    UnreadablePath(u64),
}

impl TreeError {
    fn details(self) -> (&'static str, Option<u64>) {
        match self {
            Self::InvalidEntry => ("invalid_tree_entry", None),
            Self::EntryTooLong => ("tree_entry_too_long", None),
            Self::IncompleteEntry => ("incomplete_tree_entry", None),
            Self::NonUtf8Path(index) => ("non_utf8_path", Some(index)),
            Self::UnreadablePath(index) => ("unreadable_path", Some(index)),
        }
    }

    fn grep_details(self) -> (&'static str, Option<u64>) {
        match self {
            Self::InvalidEntry => ("invalid_grep_entry", None),
            Self::EntryTooLong => ("grep_entry_too_long", None),
            Self::IncompleteEntry => ("incomplete_grep_entry", None),
            other => other.details(),
        }
    }
}

fn validate_candidate(path: &[u8], index: u64) -> Result<String, TreeError> {
    let path = std::str::from_utf8(path).map_err(|_| TreeError::NonUtf8Path(index))?;
    WorkspaceRelativePathV1::new(path).map_err(|_| TreeError::UnreadablePath(index))?;
    Ok(path.to_owned())
}

enum CaptureFormat {
    Tree,
    Grep { prefix: Vec<u8> },
}

// Both commands emit NUL-terminated records. Keep one bounded record and the
// requested page; only tree queries may build the bounded matching-name index.
struct TreeCapture {
    format: CaptureFormat,
    matcher: GlobMatcher,
    offset: u64,
    limit: usize,
    pending: Vec<u8>,
    matches: u64,
    paths: Vec<String>,
    has_more: bool,
    error: Option<TreeError>,
    matched: Option<MatchedPaths>,
}

impl TreeCapture {
    fn new(matcher: GlobMatcher, offset: u64, limit: usize) -> Self {
        Self {
            format: CaptureFormat::Tree,
            matcher,
            offset,
            limit,
            pending: Vec::new(),
            matches: 0,
            paths: Vec::new(),
            has_more: false,
            error: None,
            matched: Some(MatchedPaths::default()),
        }
    }

    fn grep(matcher: GlobMatcher, offset: u64, limit: usize, commit: &str) -> Self {
        let mut capture = Self::new(matcher, offset, limit);
        capture.format = CaptureFormat::Grep {
            prefix: format!("{commit}:").into_bytes(),
        };
        capture.matched = None;
        capture
    }

    fn push(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() && self.error.is_none() {
            let end = bytes.iter().position(|byte| *byte == 0);
            let length = end.unwrap_or(bytes.len());
            if self.pending.len().saturating_add(length) > MAX_TREE_RECORD_BYTES {
                self.error = Some(TreeError::EntryTooLong);
                break;
            }
            self.pending.extend_from_slice(&bytes[..length]);
            let Some(end) = end else { break };
            let mut record = std::mem::take(&mut self.pending);
            self.error = self.record(&record).err();
            record.clear();
            self.pending = record;
            bytes = &bytes[end + 1..];
        }
    }

    fn record(&mut self, record: &[u8]) -> Result<(), TreeError> {
        let path = match &self.format {
            CaptureFormat::Tree => {
                let tab = record
                    .iter()
                    .position(|byte| *byte == b'\t')
                    .ok_or(TreeError::InvalidEntry)?;
                let mode_end = record[..tab]
                    .iter()
                    .position(|byte| *byte == b' ')
                    .ok_or(TreeError::InvalidEntry)?;
                if !matches!(&record[..mode_end], b"100644" | b"100755") {
                    return Ok(());
                }
                &record[tab + 1..]
            }
            CaptureFormat::Grep { prefix } => {
                let path = record
                    .strip_prefix(prefix.as_slice())
                    .ok_or(TreeError::InvalidEntry)?;
                if path.is_empty() {
                    return Err(TreeError::InvalidEntry);
                }
                path
            }
        };
        self.match_path(path)
    }

    fn match_path(&mut self, path: &[u8]) -> Result<(), TreeError> {
        if !self
            .matcher
            .is_match_candidate(&globset::Candidate::from_bytes(path))
        {
            return Ok(());
        }
        let index = self.matches;
        self.matches += 1;
        if let Some(matched) = &mut self.matched
            && !matched.push(path)
        {
            self.matched = None;
        }
        if index < self.offset {
            return Ok(());
        }
        if self.paths.len() == self.limit {
            self.has_more = true;
            return Ok(());
        }
        self.paths.push(validate_candidate(path, index)?);
        Ok(())
    }

    fn finish(self) -> Result<(Vec<String>, bool), TreeError> {
        if let Some(error) = self.error {
            return Err(error);
        }
        if !self.pending.is_empty() {
            return Err(TreeError::IncompleteEntry);
        }
        Ok((self.paths, self.has_more))
    }
}

#[derive(Serialize)]
struct Page<'a> {
    schema_version: u16,
    workspace_id: &'a str,
    commit: &'a str,
    pattern: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    contains: Option<&'a str>,
    paths: &'a [String],
    eof: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_offset: Option<u64>,
}

fn render_page(
    arguments: &Arguments,
    mut paths: Vec<String>,
    has_more: bool,
) -> Result<String, &'static str> {
    let serialize = |paths: &[String], eof: bool| {
        serde_json::to_string(&Page {
            schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
            workspace_id: arguments.workspace_id.as_str(),
            commit: &arguments.commit,
            pattern: &arguments.pattern,
            contains: arguments.contains.as_deref(),
            paths,
            eof,
            next_offset: (!eof).then(|| arguments.offset + paths.len() as u64),
        })
        .expect("a page of strings and integers serializes as JSON")
    };
    let final_header = serialize(&[], true).len();
    let more_header = serialize(&[], false).len();
    let offset_digits = arguments.offset.to_string().len();
    let mut entries_bytes = 0;
    let mut fitting = 0;
    for (index, path) in paths.iter().enumerate() {
        entries_bytes += serde_json::to_string(path)
            .expect("a path serializes as JSON")
            .len()
            + usize::from(index != 0);
        let next_digits = (arguments.offset + index as u64 + 1).to_string().len();
        if more_header + entries_bytes + next_digits - offset_digits <= MAX_TOOL_RESULT_BYTES {
            fitting = index + 1;
        }
    }
    if !has_more && final_header + entries_bytes <= MAX_TOOL_RESULT_BYTES {
        return Ok(serialize(&paths, true));
    }
    if more_header > MAX_TOOL_RESULT_BYTES {
        return Err("result_header_too_large");
    }
    if fitting == 0 {
        return Err("result_entry_too_large");
    }
    paths.truncate(fitting);
    Ok(serialize(&paths, false))
}

fn grep_query(arguments: &Arguments) -> Vec<String> {
    vec![
        format!("--attr-source={}", arguments.commit),
        "grep".to_owned(),
        "-l".to_owned(),
        "-z".to_owned(),
        "-F".to_owned(),
        "--text".to_owned(),
        "--no-textconv".to_owned(),
        "--no-recurse-submodules".to_owned(),
        "--full-name".to_owned(),
        "--no-color".to_owned(),
        "-e".to_owned(),
        arguments
            .contains
            .as_ref()
            .expect("content query has a literal")
            .clone(),
        arguments.commit.clone(),
        "--".to_owned(),
    ]
}

fn complete_grep(
    termination: ProcessTermination,
    stdout_end: ProcessCaptureEnd,
    stderr_end: ProcessCaptureEnd,
    stdout_empty: bool,
    stderr_empty: bool,
) -> bool {
    matches!(stdout_end, ProcessCaptureEnd::Eof)
        && matches!(stderr_end, ProcessCaptureEnd::Eof)
        && stderr_empty
        && match termination {
            ProcessTermination::Exited { code: Some(0) } => !stdout_empty,
            ProcessTermination::Exited { code: Some(1) } => stdout_empty,
            _ => false,
        }
}

impl BuiltinToolExecutor<'_> {
    fn git_glob_failure(
        &self,
        arguments: &Arguments,
        stage: &'static str,
        error: &'static str,
        match_index: Option<u64>,
        output: Option<&ProcessOutput>,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let mut result = serde_json::json!({
            "schema_version": BUILTIN_TOOL_SCHEMA_VERSION,
            "operation": GIT_GLOB_OPERATION,
            "workspace_id": arguments.workspace_id.as_str(),
            "commit": arguments.commit,
            "stage": stage,
            "error": error,
        });
        if let Some(index) = match_index {
            result["match_index"] = index.into();
        }
        if let Some(output) = output {
            return git_read_file::git_process_failure(result, output);
        }
        let outcome = if error == "cancelled_before_start" {
            EffectOutcome::Cancelled
        } else {
            EffectOutcome::Failed
        };
        Ok(BuiltinToolExecution {
            outcome,
            result: ToolResult::json(
                result.to_string(),
                ToolResultSensitivity::Workspace,
                ToolResultInjectionBoundary::ToolOutput,
            )?,
        })
    }

    pub(super) fn execute_git_glob(
        &self,
        intent: &ToolIntent,
        arguments: Arguments,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        self.execute_git_glob_inner(intent, &arguments)
            .or_else(|error| {
                self.read_only_execution_failure(Some(&arguments.workspace_id), None, error)
            })
    }

    fn execute_git_glob_inner(
        &self,
        intent: &ToolIntent,
        arguments: &Arguments,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let commit =
            match self.verify_git_commit(intent, &arguments.workspace_id, &arguments.commit) {
                Ok(commit) => commit,
                Err(BuiltinToolError::Process(ProcessExecutionError::CancelledBeforeStart)) => {
                    return self.git_glob_failure(
                        arguments,
                        "commit",
                        "cancelled_before_start",
                        None,
                        None,
                    );
                }
                Err(error) => return Err(error),
            };
        if let Some((output, error)) = commit {
            return self.git_glob_failure(arguments, "commit", error, None, Some(&output));
        }
        if arguments.contains.is_some() {
            return self.execute_git_glob_contains(intent, arguments);
        }
        let workspace = resolve_workspace(
            self.workspace,
            self.linked_workspace,
            &arguments.workspace_id,
        )
        .ok_or_else(|| {
            BuiltinToolError::InvalidArguments("Git selected an unbound Workspace".to_owned())
        })?;
        let pattern = discovery_glob_pattern(&arguments.pattern);
        let cached = self
            .git_read_cache
            .glob
            .get(workspace.binding(), &arguments.commit, &pattern);
        let capture = if cached.is_none() {
            Some(Arc::new(Mutex::new(TreeCapture::new(
                compile_glob_matcher(&arguments.pattern)?,
                arguments.offset,
                arguments.limit,
            ))))
        } else {
            None
        };
        let stream = capture.clone();
        let mut query = vec!["ls-tree".to_owned(), "-r".to_owned()];
        if cached.is_some() {
            query.push("-d".to_owned());
        }
        query.push("-z".to_owned());
        if cached.is_some() {
            query.push("--name-only".to_owned());
        }
        query.extend(["--full-tree".to_owned(), arguments.commit.clone()]);
        let output =
            match self.git_object_command(intent, &arguments.workspace_id, query, move |chunk| {
                if let Some(stream) = &stream
                    && chunk.stream == codepursuit_platform::ProcessOutputStream::Stdout
                {
                    stream
                        .lock()
                        .expect("tree capture lock is not poisoned")
                        .push(&chunk.bytes);
                }
            }) {
                Ok(output) => output,
                Err(BuiltinToolError::Process(ProcessExecutionError::CancelledBeforeStart)) => {
                    return self.git_glob_failure(
                        arguments,
                        "tree",
                        "cancelled_before_start",
                        None,
                        None,
                    );
                }
                Err(error) => return Err(error),
            };
        if !git_read_file::complete_output(&output, false) {
            return self.git_glob_failure(
                arguments,
                "tree",
                "git_query_failed",
                None,
                Some(&output),
            );
        }
        let (page, matched) = if let Some(cached) = cached {
            (cached.page(arguments.offset, arguments.limit), None)
        } else {
            let mut capture = Arc::try_unwrap(capture.expect("cold query has a capture"))
                .unwrap_or_else(|_| unreachable!("tree capture has no remaining readers"))
                .into_inner()
                .expect("tree capture lock is not poisoned");
            let matched = capture.matched.take();
            (capture.finish(), matched)
        };
        let (paths, has_more) = match page {
            Ok(page) => page,
            Err(error) => {
                let (error, index) = error.details();
                return self.git_glob_failure(arguments, "tree", error, index, Some(&output));
            }
        };
        let json = match render_page(arguments, paths, has_more) {
            Ok(json) => json,
            Err(error) => return self.git_glob_failure(arguments, "result", error, None, None),
        };
        let result = ToolResult::json(
            json,
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )?;
        if let Some(matched) = matched {
            self.git_read_cache.glob.insert(
                workspace.binding(),
                &arguments.commit,
                &pattern,
                matched,
                &self.cancellation,
            );
        }
        Ok(BuiltinToolExecution {
            outcome: EffectOutcome::Applied,
            result,
        })
    }

    fn execute_git_glob_contains(
        &self,
        intent: &ToolIntent,
        arguments: &Arguments,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let capture = Arc::new(Mutex::new(TreeCapture::grep(
            compile_glob_matcher(&arguments.pattern)?,
            arguments.offset,
            arguments.limit,
            &arguments.commit,
        )));
        let stream = Arc::clone(&capture);
        let output = match self.git_object_command(
            intent,
            &arguments.workspace_id,
            grep_query(arguments),
            move |chunk| {
                if chunk.stream == codepursuit_platform::ProcessOutputStream::Stdout {
                    stream
                        .lock()
                        .expect("grep capture lock is not poisoned")
                        .push(&chunk.bytes);
                }
            },
        ) {
            Ok(output) => output,
            Err(BuiltinToolError::Process(ProcessExecutionError::CancelledBeforeStart)) => {
                return self.git_glob_failure(
                    arguments,
                    "search",
                    "cancelled_before_start",
                    None,
                    None,
                );
            }
            Err(error) => return Err(error),
        };
        if !complete_grep(
            output.termination(),
            output.stdout_capture_end(),
            output.stderr_capture_end(),
            output.stdout().bytes().is_empty(),
            output.stderr().bytes().is_empty() && !output.stderr().was_truncated(),
        ) {
            return self.git_glob_failure(
                arguments,
                "search",
                "git_query_failed",
                None,
                Some(&output),
            );
        }
        let capture = Arc::try_unwrap(capture)
            .unwrap_or_else(|_| unreachable!("grep capture has no remaining readers"))
            .into_inner()
            .expect("grep capture lock is not poisoned");
        let (paths, has_more) = match capture.finish() {
            Ok(page) => page,
            Err(error) => {
                let (error, index) = error.grep_details();
                return self.git_glob_failure(arguments, "search", error, index, Some(&output));
            }
        };
        let json = match render_page(arguments, paths, has_more) {
            Ok(json) => json,
            Err(error) => return self.git_glob_failure(arguments, "result", error, None, None),
        };
        Ok(BuiltinToolExecution {
            outcome: EffectOutcome::Applied,
            result: ToolResult::json(
                json,
                ToolResultSensitivity::Workspace,
                ToolResultInjectionBoundary::ToolOutput,
            )?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(pattern: &str, offset: u64, limit: usize) -> Arguments {
        Arguments {
            workspace_id: WorkspaceId::new("test-root").unwrap(),
            commit: "a".repeat(40),
            pattern: pattern.to_owned(),
            contains: None,
            offset,
            limit,
        }
    }

    fn entry(mode: &str, kind: &str, path: &[u8]) -> Vec<u8> {
        let mut entry = format!("{mode} {kind} {}\t", "a".repeat(40)).into_bytes();
        entry.extend_from_slice(path);
        entry.push(0);
        entry
    }

    fn capture(
        pattern: &str,
        offset: u64,
        limit: usize,
        stream: &[u8],
        chunk: usize,
    ) -> TreeCapture {
        let mut capture = TreeCapture::new(compile_glob_matcher(pattern).unwrap(), offset, limit);
        for bytes in stream.chunks(chunk) {
            capture.push(bytes);
        }
        capture
    }

    #[test]
    fn planner_binds_the_root_and_settles_pre_cancelled_queries() {
        use codepursuit_protocol::ToolResultContent;

        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let workspace =
            ManagedWorkspace::open(root, WorkspaceId::new("test:root").unwrap()).unwrap();
        let planner = BuiltinToolPlanner::new(&workspace);
        let call = |arguments: serde_json::Value| {
            planner.plan_intent(
                &ModelAttemptId::new("git-glob-attempt").unwrap(),
                ToolCallId::new("git-glob-call").unwrap(),
                GIT_GLOB_OPERATION,
                &arguments.to_string(),
            )
        };
        let commit = "a".repeat(40);
        let intent = call(serde_json::json!({"commit": commit, "pattern": "*.rs"})).unwrap();
        let normalized: serde_json::Value =
            serde_json::from_str(intent.normalized_arguments()).unwrap();
        assert_eq!(
            intent.normalized_arguments(),
            format!(
                "{{\"schema_version\":1,\"workspace_id\":\"test:root\",\"commit\":\"{commit}\",\"pattern\":\"*.rs\",\"offset\":0,\"limit\":100}}"
            )
        );
        assert_eq!(normalized["workspace_id"], "test:root");
        assert_eq!(normalized["offset"], 0);
        assert_eq!(normalized["limit"], 100);
        assert!(
            intent
                .resources()
                .contains(&"git:test%3Aroot:.:glob".to_owned())
        );
        assert!(
            intent
                .resources()
                .contains(&"workspace:test%3Aroot:.:read".to_owned())
        );
        assert_eq!(intent.resources().len(), 2);
        assert_eq!(intent.effects()[0].recovery(), &EffectRecovery::SafeRetry);
        let content_intent = call(serde_json::json!({
            "commit": commit, "pattern": "*.rs", "contains": "-€\r"
        }))
        .unwrap();
        let content: serde_json::Value =
            serde_json::from_str(content_intent.normalized_arguments()).unwrap();
        assert_eq!(content["contains"], "-€\r");
        assert_eq!(
            content_intent.resources(),
            [
                "git:test%3Aroot:.:glob",
                "workspace:test%3Aroot:.:read",
                "git:test%3Aroot:.:read_file",
            ]
        );
        for invalid in [
            serde_json::json!({"commit": "A".repeat(40), "pattern": "*.rs"}),
            serde_json::json!({"commit": commit, "pattern": "../*.rs"}),
            serde_json::json!({"commit": commit, "pattern": "["}),
            serde_json::json!({"commit": commit, "pattern": "*.rs", "limit": 0}),
            serde_json::json!({"commit": commit, "pattern": "*.rs", "limit": 101}),
            serde_json::json!({"commit": commit, "pattern": "*.rs", "offset": -1}),
            serde_json::json!({"commit": commit, "pattern": "*.rs", "contains": ""}),
            serde_json::json!({"commit": commit, "pattern": "*.rs", "contains": "one\ntwo"}),
            serde_json::json!({"commit": commit, "pattern": "*.rs", "contains": "one\0two"}),
            serde_json::json!({"commit": commit, "pattern": "*.rs", "contains": 10}),
        ] {
            assert!(call(invalid).is_err());
        }
        let executor = BuiltinToolExecutor::new(&workspace);
        executor.cancellation().cancel();
        let execution = executor.execute_intent(&intent).unwrap();
        assert_eq!(execution.outcome(), EffectOutcome::Cancelled);
        let ToolResultContent::Json(result) = execution.result().content() else {
            panic!("cancelled git.glob returns a JSON reason");
        };
        let result: serde_json::Value = serde_json::from_str(result).unwrap();
        assert_eq!(result["error"], "cancelled_before_start");
        assert_eq!(result["stage"], "commit");
        assert!(result.get("contains").is_none());

        let execution = executor.execute_intent(&content_intent).unwrap();
        assert_eq!(execution.outcome(), EffectOutcome::Cancelled);
        let ToolResultContent::Json(result) = execution.result().content() else {
            panic!("cancelled content search returns a JSON reason");
        };
        let result: serde_json::Value = serde_json::from_str(result).unwrap();
        assert_eq!(result["error"], "cancelled_before_start");
        assert_eq!(result["commit"], commit);

        let query = serde_json::json!({
            "commit": commit, "pattern": "*.rs", "contains": "x".repeat(65_350)
        });
        let long_intent = call(query).unwrap();
        let execution = executor.execute_intent(&long_intent).unwrap();
        assert_eq!(execution.outcome(), EffectOutcome::Cancelled);
        assert!(execution.result().content().as_str().len() < 1024);
    }

    #[test]
    fn grep_command_passes_the_literal_as_one_fixed_pattern() {
        let mut args = arguments("*.rs", 0, 1);
        args.contains = Some("--needle.* €\r".to_owned());
        assert_eq!(
            grep_query(&args),
            [
                format!("--attr-source={}", args.commit),
                "grep".to_owned(),
                "-l".to_owned(),
                "-z".to_owned(),
                "-F".to_owned(),
                "--text".to_owned(),
                "--no-textconv".to_owned(),
                "--no-recurse-submodules".to_owned(),
                "--full-name".to_owned(),
                "--no-color".to_owned(),
                "-e".to_owned(),
                "--needle.* €\r".to_owned(),
                args.commit.clone(),
                "--".to_owned(),
            ]
        );
    }

    #[test]
    fn grep_stream_uses_glob_windows_and_preserves_escaped_names() {
        let mut args = arguments("src/*.txt", 1, 1);
        args.contains = Some("needle\"€".to_owned());
        let paths = [
            "other/bait.txt",
            "src/first.txt",
            "src/not-a-match.rs",
            "src/line\nwith\t\"quote.txt",
            "src/名称.txt",
        ];
        let stream = paths
            .iter()
            .map(|path| format!("{}:{path}\0", args.commit))
            .collect::<String>();
        for chunk in [1, 7, stream.len()] {
            let mut capture = TreeCapture::grep(
                compile_glob_matcher(&args.pattern).unwrap(),
                args.offset,
                args.limit,
                &args.commit,
            );
            for bytes in stream.as_bytes().chunks(chunk) {
                capture.push(bytes);
            }
            assert!(capture.matched.is_none());
            let (page, more) = capture.finish().unwrap();
            assert_eq!(page, [paths[3]]);
            assert!(more);
            let json = render_page(&args, page, more).unwrap();
            let page: serde_json::Value = serde_json::from_str(&json).unwrap();
            assert_eq!(page["paths"], serde_json::json!([paths[3]]));
            assert_eq!(page["contains"], "needle\"€");
            assert_eq!(page["next_offset"], 2);
            assert_eq!(page["eof"], false);
        }

        let mut last = TreeCapture::grep(
            compile_glob_matcher(&args.pattern).unwrap(),
            2,
            1,
            &args.commit,
        );
        last.push(stream.as_bytes());
        assert_eq!(last.finish().unwrap(), (vec![paths[4].to_owned()], false));
    }

    #[test]
    fn grep_stream_rejects_wrong_prefix_and_incomplete_records() {
        let args = arguments("*.txt", 0, 1);
        let new_capture = || {
            TreeCapture::grep(
                compile_glob_matcher(&args.pattern).unwrap(),
                0,
                1,
                &args.commit,
            )
        };
        let mut capture = new_capture();
        capture.push(format!("{}:valid.txt\0", "b".repeat(40)).as_bytes());
        assert_eq!(capture.finish(), Err(TreeError::InvalidEntry));
        let mut capture = new_capture();
        capture.push(format!("{}:\0", args.commit).as_bytes());
        assert_eq!(capture.finish(), Err(TreeError::InvalidEntry));
        let mut capture = new_capture();
        capture.push(format!("{}:valid.txt", args.commit).as_bytes());
        assert_eq!(capture.finish(), Err(TreeError::IncompleteEntry));
    }

    #[test]
    fn grep_success_requires_complete_capture_and_no_diagnostics() {
        let exited = |code| ProcessTermination::Exited { code: Some(code) };
        let eof = ProcessCaptureEnd::Eof;
        assert!(complete_grep(exited(0), eof, eof, false, true));
        assert!(complete_grep(exited(1), eof, eof, true, true));
        // Git may emit some names and still diagnose a missing matching blob.
        assert!(!complete_grep(exited(0), eof, eof, false, false));
        assert!(!complete_grep(exited(1), eof, eof, true, false));
        assert!(!complete_grep(exited(1), eof, eof, false, true));
        assert!(!complete_grep(exited(0), eof, eof, true, true));
        assert!(!complete_grep(exited(2), eof, eof, true, true));
        assert!(!complete_grep(
            exited(0),
            ProcessCaptureEnd::DrainDeadline,
            eof,
            false,
            true
        ));
        assert!(!complete_grep(
            ProcessTermination::Cancelled,
            eof,
            eof,
            false,
            true
        ));
    }

    #[test]
    fn tree_stream_pages_beyond_the_process_preview_in_git_order() {
        let mut stream = Vec::new();
        for index in 0..300 {
            stream.extend(entry(
                "100644",
                "blob",
                format!("dir/file-{index:04}.rs").as_bytes(),
            ));
        }
        stream.extend(entry("120000", "blob", b"dir/link.rs"));
        stream.extend(entry("160000", "commit", b"dir/submodule.rs"));
        assert!(stream.len() > MAX_READ_ONLY_COMMAND_CAPTURE_BYTES);
        for chunk in [1, 7, 4096, stream.len()] {
            let (paths, has_more) = capture("*.rs", 137, 4, &stream, chunk).finish().unwrap();
            assert_eq!(
                paths,
                (137..141)
                    .map(|index| format!("dir/file-{index:04}.rs"))
                    .collect::<Vec<_>>()
            );
            assert!(has_more);
            let page: serde_json::Value = serde_json::from_str(
                &render_page(&arguments("*.rs", 137, 4), paths, has_more).unwrap(),
            )
            .unwrap();
            assert_eq!(page["next_offset"], 141);
            assert_eq!(page["eof"], false);
            let (last, more) = capture("*.rs", 299, 4, &stream, chunk).finish().unwrap();
            assert_eq!(last, ["dir/file-0299.rs"]);
            assert!(!more);
            assert!(
                capture("*.rs", 301, 4, &stream, chunk)
                    .finish()
                    .unwrap()
                    .0
                    .is_empty()
            );
        }
    }

    #[test]
    fn matching_paths_must_be_usable_by_git_read_file() {
        let mut stream = entry("100755", "blob", b"ok.txt");
        stream.extend(entry("100644", "blob", b"non-utf8-\xff.txt"));
        stream.extend(entry("100644", "blob", b"back\\slash.txt"));
        stream.extend(entry("100644", "blob", b"line\nname.txt"));
        let (first, more) = capture("*.txt", 0, 1, &stream, 11).finish().unwrap();
        assert_eq!(first, ["ok.txt"]);
        assert!(more);
        assert_eq!(
            capture("*.txt", 1, 1, &stream, 11).finish(),
            Err(TreeError::NonUtf8Path(1))
        );
        assert_eq!(
            capture("*.txt", 2, 1, &stream, 11).finish(),
            Err(TreeError::UnreadablePath(2))
        );
        assert_eq!(
            capture("*.txt", 3, 1, &stream, 11).finish().unwrap().0,
            ["line\nname.txt"]
        );
        assert!(
            capture("*.rs", 0, 1, &stream, 11)
                .finish()
                .unwrap()
                .0
                .is_empty()
        );
        let long = entry(
            "100644",
            "blob",
            format!("{}.txt", "a".repeat(4097)).as_bytes(),
        );
        assert_eq!(
            capture("*.txt", 0, 1, &long, 11).finish(),
            Err(TreeError::UnreadablePath(0))
        );
        assert!(
            capture("*.rs", 0, 1, &long, 11)
                .finish()
                .unwrap()
                .0
                .is_empty()
        );
    }

    #[test]
    fn cached_windows_match_streaming_and_validate_raw_candidates() {
        let mut stream = entry("100644", "blob", b"ok.txt");
        stream.extend(entry("120000", "blob", b"link.txt"));
        stream.extend(entry("100644", "blob", b"non-utf8-\xff.txt"));
        stream.extend(entry("100644", "blob", b"back\\slash.txt"));
        stream.extend(entry("100755", "blob", b"line\nname.txt"));
        stream.extend(entry("100644", "blob", b"other.rs"));

        let mut first = capture("*.txt", 0, 1, &stream, 11);
        let matched = first.matched.take().unwrap();
        assert_eq!(first.finish().unwrap(), (vec!["ok.txt".to_owned()], true));
        for offset in [0, 1, 2, 3, 4, 5, u64::MAX] {
            for limit in [1, 2, 5] {
                assert_eq!(
                    matched.page(offset, limit),
                    capture("*.txt", offset, limit, &stream, 7).finish(),
                    "offset {offset}, limit {limit}"
                );
            }
        }
        assert_eq!(matched.page(1, 1), Err(TreeError::NonUtf8Path(1)));
        assert_eq!(matched.page(2, 1), Err(TreeError::UnreadablePath(2)));
    }

    #[test]
    fn cached_window_validates_before_json_page_is_shrunk() {
        let mut stream = Vec::new();
        for index in 0..5 {
            let path = format!("dir/{index}{}.txt", "\u{1}".repeat(3990));
            stream.extend(entry("100644", "blob", path.as_bytes()));
        }
        stream.extend(entry("100644", "blob", b"bad-\xff.txt"));
        let mut first = capture("*.txt", 0, 1, &stream, 4096);
        let matched = first.matched.take().unwrap();
        first.finish().unwrap();

        let args = arguments("*.txt", 0, 5);
        let (paths, more) = matched.page(0, 5).unwrap();
        let cold = capture("*.txt", 0, 5, &stream, 4096).finish().unwrap();
        assert_eq!((paths.clone(), more), cold);
        let json = render_page(&args, paths, more).unwrap();
        let page: serde_json::Value = serde_json::from_str(&json).unwrap();
        let returned = page["paths"].as_array().unwrap().len();
        assert!(returned > 0 && returned < 5);
        assert_eq!(page["next_offset"], returned as u64);
        assert_eq!(matched.page(0, 6), Err(TreeError::NonUtf8Path(5)));
        assert_eq!(
            capture("*.txt", 0, 6, &stream, 4096).finish(),
            Err(TreeError::NonUtf8Path(5))
        );
    }

    fn cache_binding(workspace: &str, identity: u8) -> WorkspaceRootBindingV1 {
        WorkspaceRootBindingV1::new(
            WorkspaceId::new(workspace).unwrap(),
            codepursuit_core::PlatformFileIdentityV1::new(vec![identity]).unwrap(),
        )
    }

    #[test]
    fn cache_is_scoped_to_binding_commit_normalized_pattern_and_session() {
        let cache = GitGlobCache::default();
        let other_session = GitGlobCache::default();
        let root = cache_binding("workspace", 1);
        let other_identity = cache_binding("workspace", 2);
        let other_id = cache_binding("other", 1);
        let cancellation = ProcessCancellation::default();
        let cancelled = ProcessCancellation::default();
        let pattern = discovery_glob_pattern("*.rs");
        assert_eq!(pattern, discovery_glob_pattern("**/*.rs"));
        let mut paths = MatchedPaths::default();
        assert!(paths.push(b"dir/file.rs"));
        cache.insert(&root, "commit-a", &pattern, paths, &cancellation);

        let first = cache.get(&root, "commit-a", &pattern).unwrap();
        assert!(Arc::ptr_eq(
            &first,
            &cache.get(&root, "commit-a", "**/*.rs").unwrap()
        ));
        assert!(cache.get(&other_identity, "commit-a", &pattern).is_none());
        assert!(cache.get(&other_id, "commit-a", &pattern).is_none());
        assert!(cache.get(&root, "commit-b", &pattern).is_none());
        assert!(cache.get(&root, "commit-a", "**/*.txt").is_none());
        assert!(other_session.get(&root, "commit-a", &pattern).is_none());

        cancelled.cancel();
        cache.insert(
            &root,
            "commit-b",
            &pattern,
            MatchedPaths::default(),
            &cancelled,
        );
        assert!(cache.get(&root, "commit-a", &pattern).is_some());
        cache.insert(
            &root,
            "commit-b",
            &pattern,
            MatchedPaths::default(),
            &cancellation,
        );
        assert!(cache.get(&root, "commit-a", &pattern).is_none());
        assert_eq!(first.page(0, 1).unwrap().0, ["dir/file.rs"]);
        assert!(cache.get(&root, "commit-b", &pattern).is_some());
    }

    #[test]
    fn oversized_match_list_keeps_streaming_the_requested_page() {
        let mut full = MatchedPaths::default();
        let path = vec![b'x'; 4092];
        for _ in 0..MAX_GIT_GLOB_CACHE_BYTES / 4096 {
            assert!(full.push(&path));
        }
        assert_eq!(
            full.names.len() + full.ends.len() * size_of::<u32>(),
            MAX_GIT_GLOB_CACHE_BYTES
        );
        assert!(!full.push(b"x"));
        drop(full);

        let suffix = "x".repeat(3990);
        let name = |index| format!("dir/{index:04}-{suffix}.txt");
        for offset in [0, 2107] {
            let mut tree = TreeCapture::new(compile_glob_matcher("*.txt").unwrap(), offset, 2);
            for index in 0..2110 {
                tree.push(&entry("100644", "blob", name(index).as_bytes()));
            }
            assert!(tree.matched.is_none());
            let (paths, more) = tree.finish().unwrap();
            assert_eq!(paths, [name(offset), name(offset + 1)]);
            assert!(more);
        }
    }

    #[test]
    fn raw_git_names_keep_tabs_quotes_newlines_and_utf8() {
        let path = "dir/名称\twith\"quote\nand-newline.txt";
        let stream = entry("100644", "blob", path.as_bytes());
        let (paths, more) = capture("*.txt", 0, 1, &stream, 1).finish().unwrap();
        let json = render_page(&arguments("*.txt", 0, 1), paths, more).unwrap();
        let page: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(page["paths"], serde_json::json!([path]));
        assert_eq!(page["eof"], true);
    }

    #[test]
    fn incomplete_or_oversized_tree_records_fail() {
        let mut partial = entry("100644", "blob", b"file.txt");
        partial.pop();
        assert_eq!(
            capture("*.txt", 0, 1, &partial, 4).finish(),
            Err(TreeError::IncompleteEntry)
        );
        let huge = vec![b'x'; MAX_TREE_RECORD_BYTES + 1];
        assert_eq!(
            capture("*.txt", 0, 1, &huge, 17).finish(),
            Err(TreeError::EntryTooLong)
        );
        let malformed = b"100644blob\tfile.txt\0";
        assert_eq!(
            capture("*.txt", 0, 1, malformed, 4).finish(),
            Err(TreeError::InvalidEntry)
        );
    }

    #[test]
    fn result_budget_reduces_pages_without_skipping_and_rejects_unfittable_entries() {
        let paths = (0..5)
            .map(|index| format!("{index}{}", "\u{1}".repeat(4095)))
            .collect();
        let args = arguments("*", 9, 100);
        let json = render_page(&args, paths, false).unwrap();
        assert!(json.len() <= MAX_TOOL_RESULT_BYTES);
        let page: serde_json::Value = serde_json::from_str(&json).unwrap();
        let paths = page["paths"].as_array().unwrap();
        assert!(!paths.is_empty() && paths.len() < 5);
        assert_eq!(page["eof"], false);
        assert_eq!(page["next_offset"], 9 + paths.len() as u64);

        let args = arguments(&"x".repeat(50_000), 0, 1);
        assert_eq!(
            render_page(&args, vec!["\u{1}".repeat(4096)], false),
            Err("result_entry_too_large")
        );
        let args = arguments(&"x".repeat(MAX_TOOL_RESULT_BYTES), 0, 1);
        assert_eq!(
            render_page(&args, vec![], false),
            Err("result_header_too_large")
        );
    }
}
