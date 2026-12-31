use super::*;
use codepursuit_core::WorkspaceRootBindingV1;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    #[serde(default = "current_tool_schema")]
    schema_version: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_id: Option<String>,
    commit: String,
    path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    byte_offset: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    byte_count: Option<usize>,
}

pub(super) struct Arguments {
    pub(super) workspace_id: WorkspaceId,
    commit: String,
    path: WorkspaceRelativePathV1,
    byte_offset: u64,
    byte_count: usize,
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
        GIT_READ_FILE_OPERATION,
    )?;
    validate_commit(&wire.commit, GIT_READ_FILE_OPERATION)?;
    let path = WorkspaceRelativePathV1::new(wire.path)
        .map_err(|error| BuiltinToolError::InvalidArguments(error.to_string()))?;
    let byte_count = wire.byte_count.unwrap_or(MAX_WORKSPACE_BYTE_READ_BYTES);
    if !(4..=MAX_WORKSPACE_BYTE_READ_BYTES).contains(&byte_count) {
        return Err(BuiltinToolError::InvalidArguments(format!(
            "git.read_file byte_count must be between 4 and {MAX_WORKSPACE_BYTE_READ_BYTES}"
        )));
    }
    let byte_offset = wire.byte_offset.unwrap_or(0);
    let normalized = Wire {
        schema_version: BUILTIN_TOOL_SCHEMA_VERSION,
        workspace_id: Some(workspace_id.as_str().to_owned()),
        commit: wire.commit.clone(),
        path: path.as_str().to_owned(),
        byte_offset: Some(byte_offset),
        byte_count: Some(byte_count),
    };
    let resources = vec![
        format!(
            "git:{}:.:read_file",
            workspace_id_resource_component(&workspace_id)
        ),
        workspace_resource(&workspace_id, path.as_str(), "read"),
    ];
    Ok((
        serialize_arguments(&normalized)?,
        resources,
        EffectRecovery::SafeRetry,
        BuiltinOperation::GitReadFile(Arguments {
            workspace_id,
            commit: wire.commit,
            path,
            byte_offset,
            byte_count,
        }),
    ))
}

pub(super) fn validate_commit(commit: &str, operation: &str) -> Result<(), BuiltinToolError> {
    if !full_oid(commit) {
        return Err(BuiltinToolError::InvalidArguments(format!(
            "{operation} commit must be a full 40- or 64-character lowercase hexadecimal object ID"
        )));
    }
    Ok(())
}

struct Entry {
    mode: String,
    kind: String,
    oid: String,
    size: EntrySize,
}

#[derive(Debug, PartialEq, Eq)]
enum EntrySize {
    Known(u64),
    NotApplicable,
    Unavailable,
}

fn parse_entry(bytes: &[u8], path: &str, oid_len: usize) -> Option<Entry> {
    let entry = bytes.strip_suffix(b"\0")?;
    let tab = entry.iter().position(|byte| *byte == b'\t')?;
    if &entry[tab + 1..] != path.as_bytes() {
        return None;
    }
    let fields = std::str::from_utf8(&entry[..tab]).ok()?;
    let mut parts = fields.split_ascii_whitespace();
    let mode = parts.next()?;
    let kind = parts.next()?;
    let oid = parts.next()?;
    let size = parts.next()?;
    if parts.next().is_some() || !full_oid(oid) || oid.len() != oid_len {
        return None;
    }
    let size = match size {
        "-" => EntrySize::NotApplicable,
        "BAD" => EntrySize::Unavailable,
        size => EntrySize::Known(size.parse().ok()?),
    };
    Some(Entry {
        mode: mode.to_owned(),
        kind: kind.to_owned(),
        oid: oid.to_owned(),
        size,
    })
}

struct CachedBlob {
    binding: WorkspaceRootBindingV1,
    oid: String,
    text: Arc<String>,
}

#[derive(Default)]
pub(crate) struct GitBlobCache {
    // Least recently used first. Dropping evicted bodies happens outside this lock.
    entries: Mutex<Vec<CachedBlob>>,
}

impl GitBlobCache {
    fn get(
        &self,
        binding: &WorkspaceRootBindingV1,
        oid: &str,
        size: usize,
        cancellation: &ProcessCancellation,
    ) -> Result<Option<Arc<String>>, ProcessExecutionError> {
        let mut entries = self
            .entries
            .lock()
            .expect("blob cache lock is not poisoned");
        if cancellation.is_cancelled() {
            return Err(ProcessExecutionError::CancelledBeforeStart);
        }
        let Some(index) = entries.iter().position(|entry| {
            entry.binding == *binding && entry.oid == oid && entry.text.len() == size
        }) else {
            return Ok(None);
        };
        let entry = entries.remove(index);
        let text = Arc::clone(&entry.text);
        entries.push(entry);
        Ok(Some(text))
    }

    fn insert(
        &self,
        binding: &WorkspaceRootBindingV1,
        oid: &str,
        text: Arc<String>,
        cancellation: &ProcessCancellation,
    ) {
        let mut evicted = Vec::new();
        {
            let mut entries = self
                .entries
                .lock()
                .expect("blob cache lock is not poisoned");
            if cancellation.is_cancelled() {
                return;
            }
            if let Some(index) = entries.iter().position(|entry| {
                entry.binding == *binding && entry.oid == oid && entry.text.len() == text.len()
            }) {
                let entry = entries.remove(index);
                entries.push(entry);
            } else {
                let remaining = codepursuit_core::MAX_MANAGED_BLOB_BYTES as usize - text.len();
                while entries.len() >= 2
                    || entries.iter().map(|entry| entry.text.len()).sum::<usize>() > remaining
                {
                    evicted.push(entries.remove(0));
                }
                entries.push(CachedBlob {
                    binding: binding.clone(),
                    oid: oid.to_owned(),
                    text,
                });
            }
        }
        drop(evicted);
    }
}

// Keep no more than the size reported by ls-tree, even if Git emits extra bytes.
struct BlobCapture {
    expected: usize,
    bytes: Vec<u8>,
    overflow: bool,
}

impl BlobCapture {
    fn new(expected: usize) -> Self {
        Self {
            expected,
            bytes: Vec::with_capacity(expected),
            overflow: false,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        let remaining = self.expected - self.bytes.len();
        self.overflow |= bytes.len() > remaining;
        self.bytes
            .extend_from_slice(&bytes[..bytes.len().min(remaining)]);
    }

    fn finish(self) -> Result<String, &'static str> {
        if self.overflow || self.bytes.len() != self.expected {
            return Err("blob_size_mismatch");
        }
        if self.bytes.contains(&0) {
            return Err("binary_file");
        }
        String::from_utf8(self.bytes).map_err(|_| "non_utf8")
    }
}

impl BuiltinToolExecutor<'_> {
    pub(super) fn git_object_command(
        &self,
        intent: &ToolIntent,
        workspace_id: &WorkspaceId,
        query: Vec<String>,
        output_callback: impl Fn(ProcessOutputChunk) + Send + Sync + 'static,
    ) -> Result<ProcessOutput, BuiltinToolError> {
        let mut argv = vec![
            "/usr/bin/git".to_owned(),
            "--no-pager".to_owned(),
            "--no-optional-locks".to_owned(),
            "--no-replace-objects".to_owned(),
            "--literal-pathspecs".to_owned(),
            "-c".to_owned(),
            "core.fsmonitor=false".to_owned(),
        ];
        argv.extend(query);
        self.execute_read_only_command_with_output(
            intent,
            argv,
            None,
            workspace_id,
            output_callback,
        )
    }

    pub(super) fn verify_git_commit(
        &self,
        intent: &ToolIntent,
        workspace_id: &WorkspaceId,
        commit: &str,
    ) -> Result<Option<(ProcessOutput, &'static str)>, BuiltinToolError> {
        let output = self.git_object_command(
            intent,
            workspace_id,
            vec![
                "rev-parse".to_owned(),
                "--verify".to_owned(),
                "--end-of-options".to_owned(),
                format!("{commit}^{{commit}}"),
            ],
            |_| {},
        )?;
        if !complete_output(&output, true) {
            return Ok(Some((output, "git_query_failed")));
        }
        if output.stdout().bytes() != format!("{commit}\n").as_bytes() {
            return Ok(Some((output, "not_exact_commit")));
        }
        Ok(None)
    }

    // Do not send Git's stdout to process_output: blob stdout is the complete
    // object, not the bounded page returned by this tool.
    fn git_read_file_command(
        &self,
        intent: &ToolIntent,
        workspace_id: &WorkspaceId,
        query: Vec<String>,
        capture: Option<Arc<Mutex<BlobCapture>>>,
    ) -> Result<ProcessOutput, BuiltinToolError> {
        self.git_object_command(intent, workspace_id, query, move |chunk| {
            if let Some(capture) = &capture
                && chunk.stream == codepursuit_platform::ProcessOutputStream::Stdout
            {
                capture
                    .lock()
                    .expect("blob capture lock is not poisoned")
                    .push(&chunk.bytes);
            }
        })
    }

    fn git_read_file_failure(
        &self,
        arguments: &Arguments,
        stage: &'static str,
        output: &ProcessOutput,
        error: &'static str,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        git_process_failure(
            serde_json::json!({
                "schema_version": BUILTIN_TOOL_SCHEMA_VERSION,
                "operation": GIT_READ_FILE_OPERATION,
                "workspace_id": arguments.workspace_id.as_str(),
                "commit": arguments.commit,
                "path": arguments.path.as_str(),
                "stage": stage,
                "error": error,
            }),
            output,
        )
    }

    pub(super) fn execute_git_read_file(
        &self,
        intent: &ToolIntent,
        arguments: Arguments,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        self.execute_git_read_file_inner(intent, &arguments)
            .or_else(|error| match error {
                BuiltinToolError::Process(ProcessExecutionError::CancelledBeforeStart) => {
                    let result = ToolResult::json(
                        serde_json::json!({
                            "schema_version": BUILTIN_TOOL_SCHEMA_VERSION,
                            "operation": GIT_READ_FILE_OPERATION,
                            "workspace_id": arguments.workspace_id.as_str(),
                            "commit": arguments.commit,
                            "path": arguments.path.as_str(),
                            "error": "cancelled_before_start",
                        })
                        .to_string(),
                        ToolResultSensitivity::Workspace,
                        ToolResultInjectionBoundary::ToolOutput,
                    )?;
                    Ok(BuiltinToolExecution {
                        outcome: EffectOutcome::Cancelled,
                        result,
                    })
                }
                error => self.read_only_execution_failure(
                    Some(&arguments.workspace_id),
                    Some(&arguments.path),
                    error,
                ),
            })
    }

    fn execute_git_read_file_inner(
        &self,
        intent: &ToolIntent,
        arguments: &Arguments,
    ) -> Result<BuiltinToolExecution, BuiltinToolError> {
        let workspace = resolve_workspace(
            self.workspace,
            self.linked_workspace,
            &arguments.workspace_id,
        )
        .ok_or_else(|| {
            BuiltinToolError::InvalidArguments("Git selected an unbound Workspace".to_owned())
        })?;
        let command = |query, capture| {
            self.git_read_file_command(intent, &arguments.workspace_id, query, capture)
        };
        if let Some((output, error)) =
            self.verify_git_commit(intent, &arguments.workspace_id, &arguments.commit)?
        {
            return self.git_read_file_failure(arguments, "commit", &output, error);
        }

        let tree_output = command(
            vec![
                "ls-tree".to_owned(),
                "-l".to_owned(),
                "-z".to_owned(),
                arguments.commit.clone(),
                "--".to_owned(),
                arguments.path.as_str().to_owned(),
            ],
            None,
        )?;
        if !complete_output(&tree_output, true) {
            return self.git_read_file_failure(arguments, "tree", &tree_output, "git_query_failed");
        }
        if tree_output.stdout().bytes().is_empty() {
            return workspace_failure(
                Some(&arguments.workspace_id),
                Some(&arguments.path),
                "not_found",
            );
        }
        let Some(entry) = parse_entry(
            tree_output.stdout().bytes(),
            arguments.path.as_str(),
            arguments.commit.len(),
        ) else {
            return self.git_read_file_failure(
                arguments,
                "tree",
                &tree_output,
                "invalid_tree_entry",
            );
        };
        if !matches!(entry.mode.as_str(), "100644" | "100755") || entry.kind != "blob" {
            return workspace_failure(
                Some(&arguments.workspace_id),
                Some(&arguments.path),
                "not_regular_file",
            );
        }
        let size = match entry.size {
            EntrySize::Known(size) => size,
            EntrySize::NotApplicable => {
                return self.git_read_file_failure(
                    arguments,
                    "tree",
                    &tree_output,
                    "invalid_blob_size",
                );
            }
            EntrySize::Unavailable => {
                // ls-tree --long reports an unreadable object as BAD even when
                // the command itself exits successfully.
                return self.git_read_file_failure(
                    arguments,
                    "blob",
                    &tree_output,
                    "blob_size_unavailable",
                );
            }
        };
        if size > codepursuit_core::MAX_MANAGED_BLOB_BYTES {
            return workspace_failure(
                Some(&arguments.workspace_id),
                Some(&arguments.path),
                "file_too_large",
            );
        }
        if arguments.byte_offset > size {
            return workspace_failure(
                Some(&arguments.workspace_id),
                Some(&arguments.path),
                "offset_out_of_bounds",
            );
        }

        // This is the cancellation point that starting cat-file supplied before
        // caching; it is also required when the object is already in memory.
        let cached = self.git_read_cache.blobs.get(
            workspace.binding(),
            &entry.oid,
            size as usize,
            &self.cancellation,
        )?;
        let cache_miss = cached.is_none();
        let blob = if let Some(blob) = cached {
            blob
        } else {
            let capture = Arc::new(Mutex::new(BlobCapture::new(size as usize)));
            let blob_output = command(
                vec!["cat-file".to_owned(), "blob".to_owned(), entry.oid.clone()],
                Some(Arc::clone(&capture)),
            )?;
            if !complete_output(&blob_output, false) {
                return self.git_read_file_failure(
                    arguments,
                    "blob",
                    &blob_output,
                    "git_query_failed",
                );
            }
            let capture = Arc::try_unwrap(capture)
                .unwrap_or_else(|_| unreachable!("blob capture has no remaining readers"))
                .into_inner()
                .expect("blob capture lock is not poisoned");
            let blob = match capture.finish() {
                Ok(blob) => blob,
                Err("blob_size_mismatch") => {
                    return self.git_read_file_failure(
                        arguments,
                        "blob",
                        &blob_output,
                        "blob_size_mismatch",
                    );
                }
                Err(error) => {
                    return workspace_failure(
                        Some(&arguments.workspace_id),
                        Some(&arguments.path),
                        error,
                    );
                }
            };
            Arc::new(blob)
        };

        let Some(content) = blob_page(&blob, arguments.byte_offset as usize, arguments.byte_count)
        else {
            return workspace_failure(
                Some(&arguments.workspace_id),
                Some(&arguments.path),
                "invalid_byte_offset",
            );
        };
        let Some((text, returned)) = render_page(arguments, &entry.oid, size, content) else {
            return workspace_failure(
                Some(&arguments.workspace_id),
                Some(&arguments.path),
                "result_header_too_large",
            );
        };
        let result = ToolResult::text(
            text,
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )?;
        if cache_miss && requires_multiple_pages(arguments, blob.len(), returned) {
            self.git_read_cache.blobs.insert(
                workspace.binding(),
                &entry.oid,
                Arc::clone(&blob),
                &self.cancellation,
            );
        }
        Ok(BuiltinToolExecution {
            outcome: EffectOutcome::Applied,
            result,
        })
    }
}

pub(super) fn git_process_failure(
    mut result: serde_json::Value,
    output: &ProcessOutput,
) -> Result<BuiltinToolExecution, BuiltinToolError> {
    let (mut outcome, termination, exit_code) = process_termination(output.termination());
    if outcome == EffectOutcome::Applied {
        outcome = EffectOutcome::Failed;
    }
    let stderr = output.stderr().preview(4096);
    result["termination"] = termination.into();
    result["exit_code"] = serde_json::json!(exit_code);
    result["stdout_capture_end"] = output.stdout_capture_end().as_str().into();
    result["stderr_capture_end"] = output.stderr_capture_end().as_str().into();
    result["stderr_truncated"] = stderr.was_truncated().into();
    result["stderr_omitted_bytes"] = stderr.omitted_bytes().into();
    result["stderr"] = render_captured_stream(&stderr).into();
    Ok(BuiltinToolExecution {
        outcome,
        result: ToolResult::json(
            result.to_string(),
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )?,
    })
}

pub(super) fn complete_output(output: &ProcessOutput, require_full_stdout: bool) -> bool {
    process_termination(output.termination()).0 == EffectOutcome::Applied
        && matches!(output.stdout_capture_end(), ProcessCaptureEnd::Eof)
        && matches!(output.stderr_capture_end(), ProcessCaptureEnd::Eof)
        && (!require_full_stdout || !output.stdout().was_truncated())
}

fn blob_page(blob: &str, start: usize, count: usize) -> Option<&str> {
    if !blob.is_char_boundary(start) {
        return None;
    }
    let mut end = start.saturating_add(count).min(blob.len());
    while !blob.is_char_boundary(end) {
        end -= 1;
    }
    Some(&blob[start..end])
}

fn render_page(
    arguments: &Arguments,
    blob: &str,
    size: u64,
    content: &str,
) -> Option<(String, usize)> {
    let workspace_id = discovery_path_text(Path::new(arguments.workspace_id.as_str()));
    let path = discovery_path_text(Path::new(arguments.path.as_str()));
    let header = |returned: usize, force_next: bool| {
        let next = arguments.byte_offset + returned as u64;
        let continuation = if next == size && !force_next {
            "eof: true".to_owned()
        } else {
            format!("next_byte: {next}")
        };
        format!(
            "workspace_id: {}\ncommit: {}\npath: {}\nblob: {blob}\nbyte_offset: {}\nreturned_bytes: {returned}\nsize_bytes: {size}\n{continuation}\n\n",
            workspace_id, arguments.commit, path, arguments.byte_offset,
        )
    };
    let full_header = header(content.len(), false);
    let mut end = content.len();
    if full_header.len() + end > MAX_TOOL_RESULT_BYTES {
        // Reserving the next-byte header for the original window is enough:
        // shortening a page cannot increase either numeric field's length.
        let available = MAX_TOOL_RESULT_BYTES.checked_sub(header(end, true).len())?;
        end = end.min(available);
        while !content.is_char_boundary(end) {
            end -= 1;
        }
    }
    if end == 0 && arguments.byte_offset < size {
        return None;
    }
    let mut text = if end == content.len() {
        full_header
    } else {
        header(end, false)
    };
    text.push_str(&content[..end]);
    Some((text, end))
}

fn requires_multiple_pages(arguments: &Arguments, size: usize, returned: usize) -> bool {
    size > arguments.byte_count || arguments.byte_offset + (returned as u64) < size as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_read_file_pre_cancelled_returns_cancelled_before_start() {
        use codepursuit_protocol::ToolResultContent;

        struct TestRoot(std::path::PathBuf);
        impl Drop for TestRoot {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).unwrap();
            }
        }
        let root = TestRoot(std::env::temp_dir().join(format!(
            "codepursuit-git-read-cancel-{}",
            std::process::id()
        )));
        std::fs::create_dir(&root.0).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("/usr/bin/git")
                .current_dir(&root.0)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "Git failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap()
        };
        git(&["init", "-q"]);
        std::fs::write(root.0.join("file.txt"), "committed content\n").unwrap();
        git(&["add", "--", "file.txt"]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "-qm",
            "file",
        ]);
        let commit = git(&["rev-parse", "HEAD"]).trim().to_owned();

        let workspace =
            ManagedWorkspace::open(&root.0, WorkspaceId::new("cancel-workspace").unwrap()).unwrap();
        let intent = BuiltinToolPlanner::new(&workspace)
            .plan_intent(
                &ModelAttemptId::new("cancel-attempt").unwrap(),
                ToolCallId::new("cancel-call").unwrap(),
                GIT_READ_FILE_OPERATION,
                &serde_json::json!({"commit": commit, "path": "file.txt"}).to_string(),
            )
            .unwrap();
        let executor = BuiltinToolExecutor::new(&workspace);
        executor.cancellation().cancel();
        let execution = executor
            .execute_intent(&intent)
            .expect("pre-cancelled reads settle as cancelled");
        assert_eq!(execution.outcome(), EffectOutcome::Cancelled);
        let ToolResultContent::Json(result) = execution.result().content() else {
            panic!("cancelled git.read_file returns a JSON reason");
        };
        let result: serde_json::Value = serde_json::from_str(result).unwrap();
        assert_eq!(result["error"], "cancelled_before_start");
    }

    #[test]
    fn planner_binds_the_root_and_normalizes_byte_window() {
        struct TestRoot(std::path::PathBuf);
        impl Drop for TestRoot {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).unwrap();
            }
        }
        let root = TestRoot(
            std::env::temp_dir().join(format!("codepursuit-git-read-plan-{}", std::process::id())),
        );
        std::fs::create_dir(&root.0).unwrap();
        let workspace =
            ManagedWorkspace::open(&root.0, WorkspaceId::new("test-root").unwrap()).unwrap();
        let planner = BuiltinToolPlanner::new(&workspace);
        let call = |args: serde_json::Value| {
            planner.plan_intent(
                &ModelAttemptId::new("git-read-attempt").unwrap(),
                ToolCallId::new("git-read-call").unwrap(),
                GIT_READ_FILE_OPERATION,
                &args.to_string(),
            )
        };
        let commit = "a".repeat(40);
        let planned = call(serde_json::json!({"commit": commit, "path": "dir/a*.txt"})).unwrap();
        let normalized: serde_json::Value =
            serde_json::from_str(planned.normalized_arguments()).unwrap();
        assert_eq!(normalized["schema_version"], 1);
        assert_eq!(normalized["workspace_id"], "test-root");
        assert_eq!(normalized["byte_offset"], 0);
        assert_eq!(normalized["byte_count"], MAX_WORKSPACE_BYTE_READ_BYTES);
        assert!(
            planned
                .resources()
                .contains(&"workspace:test-root:dir/a*.txt:read".to_owned())
        );
        assert_eq!(planned.effects()[0].recovery(), &EffectRecovery::SafeRetry);

        for invalid in [
            serde_json::json!({"commit": "A".repeat(40), "path": "a"}),
            serde_json::json!({"commit": "a".repeat(39), "path": "a"}),
            serde_json::json!({"commit": "a".repeat(40), "path": "../a"}),
            serde_json::json!({"commit": "a".repeat(40), "path": "a", "byte_count": 3}),
            serde_json::json!({"commit": "a".repeat(40), "path": "a", "byte_count": MAX_WORKSPACE_BYTE_READ_BYTES + 1}),
            serde_json::json!({"commit": "a".repeat(40), "path": "a", "schema_version": 2}),
        ] {
            assert!(call(invalid).is_err());
        }
    }

    #[test]
    fn blob_windows_keep_raw_offsets_and_validate_across_chunks() {
        let source = "a💩é中z\n";
        for chunk_size in 1..=source.len() {
            let mut capture = BlobCapture::new(source.len());
            for chunk in source.as_bytes().chunks(chunk_size) {
                capture.push(chunk);
            }
            let allocation = capture.bytes.as_ptr();
            let blob = capture.finish().unwrap();
            assert_eq!(blob, source);
            assert_eq!(blob.as_ptr(), allocation);
            assert_eq!(blob_page(&blob, 1, 5), Some("💩"));
            assert_eq!(blob_page(&blob, 2, 5), None);
            assert_eq!(blob_page(&blob, 5, 5), Some("é中"));
            assert_eq!(blob_page(&blob, blob.len(), 5), Some(""));
        }
    }

    #[test]
    fn binary_and_invalid_utf8_outside_the_page_are_rejected() {
        for (source, expected) in [
            (b"hello\0world".as_slice(), "binary_file"),
            (b"hello\xffworld".as_slice(), "non_utf8"),
            (b"hello\xf0\x9f".as_slice(), "non_utf8"),
            (b"hello\xff\0".as_slice(), "binary_file"),
        ] {
            for chunk_size in 1..=source.len() {
                let mut capture = BlobCapture::new(source.len());
                for chunk in source.chunks(chunk_size) {
                    capture.push(chunk);
                }
                assert_eq!(&capture.bytes[..4], b"hell");
                assert_eq!(capture.finish().unwrap_err(), expected);
            }
        }
    }

    #[test]
    fn blob_capture_rejects_short_and_excess_output_without_growing_past_tree_size() {
        let mut short = BlobCapture::new(4);
        short.push(b"abc");
        assert_eq!(short.finish().unwrap_err(), "blob_size_mismatch");

        let mut extra = BlobCapture::new(4);
        extra.push(b"abc");
        extra.push(b"defgh");
        for _ in 0..100 {
            extra.push(&[b'x'; 1024]);
        }
        assert_eq!(extra.bytes.as_slice(), b"abcd");
        assert_eq!(extra.finish().unwrap_err(), "blob_size_mismatch");
    }

    fn cache_binding(workspace: &str, identity: u8) -> WorkspaceRootBindingV1 {
        WorkspaceRootBindingV1::new(
            WorkspaceId::new(workspace).unwrap(),
            codepursuit_core::PlatformFileIdentityV1::new(vec![identity]).unwrap(),
        )
    }

    #[test]
    fn blob_cache_uses_exact_root_oid_and_size_and_evicts_least_recently_used() {
        let cache = GitBlobCache::default();
        let cancellation = ProcessCancellation::default();
        let root = cache_binding("workspace", 1);
        let other_identity = cache_binding("workspace", 2);
        let other_id = cache_binding("other", 1);
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        let c = "c".repeat(40);
        let first = Arc::new("first blob".to_owned());
        let get = |binding: &WorkspaceRootBindingV1, oid: &str, size| {
            cache.get(binding, oid, size, &cancellation).unwrap()
        };
        cache.insert(&root, &a, Arc::clone(&first), &cancellation);
        assert!(Arc::ptr_eq(&get(&root, &a, first.len()).unwrap(), &first));
        assert!(get(&other_identity, &a, first.len()).is_none());
        assert!(get(&other_id, &a, first.len()).is_none());
        assert!(get(&root, &a, first.len() + 1).is_none());
        assert!(get(&root, &b, first.len()).is_none());

        cache.insert(&root, &b, Arc::new("second".to_owned()), &cancellation);
        assert!(get(&root, &a, first.len()).is_some());
        cache.insert(&root, &c, Arc::new("third".to_owned()), &cancellation);
        assert!(get(&root, &b, 6).is_none());
        assert!(get(&root, &a, first.len()).is_some());
        assert!(get(&root, &c, 5).is_some());
    }

    #[test]
    fn blob_cache_respects_the_combined_size_limit() {
        let cache = GitBlobCache::default();
        let cancellation = ProcessCancellation::default();
        let root = cache_binding("workspace", 1);
        let limit = codepursuit_core::MAX_MANAGED_BLOB_BYTES as usize;
        let get = |oid: &str, size| cache.get(&root, oid, size, &cancellation).unwrap();
        cache.insert(&root, "a", Arc::new("a".repeat(limit)), &cancellation);
        assert!(get("a", limit).is_some());
        cache.insert(&root, "b", Arc::new("b".to_owned()), &cancellation);
        assert!(get("a", limit).is_none());
        assert!(get("b", 1).is_some());
    }

    #[test]
    fn cancellation_prevents_cache_hit_and_publication() {
        let cache = GitBlobCache::default();
        let active = ProcessCancellation::default();
        let cancelled = ProcessCancellation::default();
        let root = cache_binding("workspace", 1);
        cache.insert(&root, "a", Arc::new("first".to_owned()), &active);
        cancelled.cancel();
        assert!(matches!(
            cache.get(&root, "a", 5, &cancelled),
            Err(ProcessExecutionError::CancelledBeforeStart)
        ));
        cache.insert(&root, "b", Arc::new("second".to_owned()), &cancelled);
        assert!(cache.get(&root, "a", 5, &active).unwrap().is_some());
        assert!(cache.get(&root, "b", 6, &active).unwrap().is_none());
    }

    #[test]
    fn cache_admission_uses_requested_count_and_actual_page() {
        let mut args = Arguments {
            workspace_id: WorkspaceId::new("workspace").unwrap(),
            commit: "a".repeat(40),
            path: WorkspaceRelativePathV1::new("file").unwrap(),
            byte_offset: 0,
            byte_count: 8,
        };
        assert!(!requires_multiple_pages(&args, 5, 5));
        args.byte_offset = 3;
        assert!(!requires_multiple_pages(&args, 5, 2));
        args.byte_count = 4;
        assert!(requires_multiple_pages(&args, 5, 2));
        args.byte_offset = 0;
        args.byte_count = 8;
        assert!(requires_multiple_pages(&args, 5, 4));
    }

    #[test]
    fn literal_tree_entries_require_one_exact_path() {
        let oid = "a".repeat(40);
        let path = "dir/a\tb\n.txt";
        let record = format!("100644 blob {oid}      42\t{path}\0");
        let parsed = parse_entry(record.as_bytes(), path, 40).unwrap();
        assert_eq!(parsed.mode, "100644");
        assert_eq!(parsed.kind, "blob");
        assert_eq!(parsed.oid, oid);
        assert_eq!(parsed.size, EntrySize::Known(42));
        assert!(parse_entry(record.as_bytes(), "dir/a", 40).is_none());
        assert!(parse_entry(format!("{record}{record}").as_bytes(), path, 40).is_none());
        assert!(parse_entry(record.as_bytes(), path, 64).is_none());
        let missing = format!("100644 blob {oid}     BAD\t{path}\0");
        assert_eq!(
            parse_entry(missing.as_bytes(), path, 40).unwrap().size,
            EntrySize::Unavailable
        );
    }

    #[test]
    fn maximum_escaped_path_shrinks_the_page_on_a_utf8_boundary() {
        let args = Arguments {
            workspace_id: WorkspaceId::new("w".repeat(64)).unwrap(),
            commit: "a".repeat(40),
            path: WorkspaceRelativePathV1::new(vec!["\u{1}".repeat(255); 16].join("/")).unwrap(),
            byte_offset: 0,
            byte_count: MAX_WORKSPACE_BYTE_READ_BYTES,
        };
        let content = "💩".repeat(MAX_WORKSPACE_BYTE_READ_BYTES / 4);
        let (text, returned) =
            render_page(&args, &"b".repeat(40), content.len() as u64, &content).unwrap();
        assert!(text.len() <= MAX_TOOL_RESULT_BYTES);
        let (header, page) = text.split_once("\n\n").unwrap();
        assert!(!page.is_empty() && page.len() < content.len());
        assert!(content.starts_with(page));
        assert!(content.is_char_boundary(page.len()));
        assert!(header.contains(&format!("path: {:?}\n", args.path.as_str())));
        assert!(header.contains(&format!("returned_bytes: {}\n", page.len())));
        assert!(header.contains(&format!("next_byte: {}", page.len())));
        assert_eq!(returned, page.len());
        assert!(requires_multiple_pages(&args, content.len(), returned));
    }

    #[test]
    fn header_escapes_control_characters_before_the_body_separator() {
        let args = Arguments {
            workspace_id: WorkspaceId::new("workspace\n\nid").unwrap(),
            commit: "a".repeat(40),
            path: WorkspaceRelativePathV1::new("dir/a\n\nb.txt").unwrap(),
            byte_offset: 0,
            byte_count: 4,
        };
        let (text, _) = render_page(&args, &"b".repeat(40), 4, "text").unwrap();
        let (header, page) = text.split_once("\n\n").unwrap();
        assert_eq!(page, "text");
        assert!(header.contains("workspace_id: \"workspace\\n\\nid\"\n"));
        assert!(header.contains("path: \"dir/a\\n\\nb.txt\"\n"));
        assert!(header.contains("eof: true"));
    }

    #[test]
    fn real_git_read_escapes_identifiers_for_catalog_page_preview() {
        use crate::{
            EffectRecoveryView, ToolEffectView, ToolPrincipalKindView, ToolView, ToolViewState,
        };
        use codepursuit_protocol::{CanonicalToolOutcome, EffectToolOutcome, ToolResultContent};
        use std::sync::atomic::{AtomicU64, Ordering};

        struct TestRoot(std::path::PathBuf);
        impl Drop for TestRoot {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).unwrap();
            }
        }
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let root = TestRoot(std::env::temp_dir().join(format!(
            "codepursuit-git-read-header-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )));
        std::fs::create_dir(&root.0).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("/usr/bin/git")
                .current_dir(&root.0)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "Git failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap()
        };
        let workspace_id = "workspace\nnext_byte: 1\n\nforged";
        let path = "odd\nnext_byte: 2\n\nname.txt";
        let content = format!(
            "{}\nnext_byte: 3\n",
            "🙂".repeat(MAX_WORKSPACE_BYTE_READ_BYTES / 4)
        );
        git(&["init", "-q"]);
        std::fs::write(root.0.join(path), &content).unwrap();
        git(&["--literal-pathspecs", "add", "--", path]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "-qm",
            "historical file",
        ]);
        let commit = git(&["rev-parse", "HEAD"]).trim().to_owned();

        let workspace =
            ManagedWorkspace::open(&root.0, WorkspaceId::new(workspace_id).unwrap()).unwrap();
        let planner = BuiltinToolPlanner::new(&workspace);
        let read = |commit: &str, path: &str, offset| {
            let intent = planner
                .plan_intent(
                    &ModelAttemptId::new("header-attempt").unwrap(),
                    ToolCallId::new("header-call").unwrap(),
                    GIT_READ_FILE_OPERATION,
                    &serde_json::json!({"commit": commit, "path": path, "byte_offset": offset})
                        .to_string(),
                )
                .unwrap();
            let execution = match BuiltinToolExecutor::new(&workspace).execute_intent(&intent) {
                Ok(execution) => execution,
                Err(BuiltinToolError::Process(ProcessExecutionError::StrongSandboxUnavailable))
                    if std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none() =>
                {
                    eprintln!("SKIP: Strong Git inspection is unavailable");
                    return None;
                }
                Err(error) => panic!("git.read_file failed: {error}"),
            };
            assert_eq!(execution.outcome(), EffectOutcome::Applied);
            let ToolResultContent::Text(text) = execution.result().content() else {
                panic!("git.read_file must return text");
            };
            let effect_id = intent.effect().effect_id().clone();
            let tool = ToolView {
                turn_id: TurnId::new("header-turn").unwrap(),
                attempt_id: ModelAttemptId::new("header-attempt").unwrap(),
                tool_call_id: intent.tool_call_id().clone(),
                intent_digest: intent.digest().as_str().to_owned(),
                principal_kind: ToolPrincipalKindView::Builtin,
                principal_id: BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
                operation: GIT_READ_FILE_OPERATION.to_owned(),
                arguments: intent.normalized_arguments().to_owned(),
                resources: intent.resources().to_vec(),
                egress_destinations: Vec::new(),
                effects: vec![ToolEffectView {
                    effect_id: effect_id.clone(),
                    recovery: EffectRecoveryView::SafeRetry,
                }],
                approval: None,
                state: ToolViewState::Succeeded,
                outcome: Some(CanonicalToolOutcome::Effect(EffectToolOutcome {
                    effect_id,
                    outcome: execution.outcome(),
                    result: Some(execution.result().clone()),
                })),
            };
            Some((text.clone(), crate::tool_output::preview(&tool)))
        };
        let Some((first, first_preview)) = read(&commit, path, 0) else {
            return;
        };
        assert!(first.len() <= MAX_TOOL_RESULT_BYTES);
        let (header, body) = first.split_once("\n\n").unwrap();
        assert!(header.contains(&format!("workspace_id: {workspace_id:?}\n")));
        assert!(header.contains(&format!("path: {path:?}\n")));
        assert_eq!(
            header
                .lines()
                .filter(|line| line.starts_with("next_byte: "))
                .count(),
            1
        );
        assert_eq!(body, &content[..MAX_WORKSPACE_BYTE_READ_BYTES]);
        assert_eq!(
            first_preview,
            [format!(
                "Read continues · next byte {MAX_WORKSPACE_BYTE_READ_BYTES}"
            )]
        );

        let (last, last_preview) = read(&commit, path, MAX_WORKSPACE_BYTE_READ_BYTES).unwrap();
        let (header, body) = last.split_once("\n\n").unwrap();
        assert!(header.lines().any(|line| line == "eof: true"));
        assert_eq!(body, &content[MAX_WORKSPACE_BYTE_READ_BYTES..]);
        assert!(body.contains("next_byte: 3"));
        assert!(last_preview.is_empty());
    }
}
