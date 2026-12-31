use crate::preview::PreviewOwnerChannel;
use crate::tools::{
    VerificationFileObservation, VerificationFileVersions, observe_verification_file,
};
use codepursuit_core::WorkspaceRelativePathV1;
use codepursuit_platform::{
    BackgroundProcessHandle, BackgroundProcessSnapshot, BackgroundProcessTerminalObserver,
    ManagedWorkspace, ProcessCancellation, ProcessExecutionError, ProcessExecutionSources,
    ProcessIntent, ProcessOutput, ProcessSandboxLevel,
};
use codepursuit_protocol::{ToolOutputStream, WorkspaceId};
use codepursuit_storage::{
    BackgroundProcessTask, SqliteJournalError, ToolOutputPage, ToolOutputStore,
    page_retained_background_output,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Owner-local handles for explicitly started background processes.
///
/// The registry owns no journal connection and never writes durable state. The
/// SessionRuntime remains the sole writer; this type only keeps the live
/// supervisor handles needed to observe, stop, and reap processes.
pub(crate) struct BackgroundProcessRegistry {
    workspace: Arc<ManagedWorkspace>,
    linked_workspace: Option<Arc<ManagedWorkspace>>,
    handles: Mutex<HashMap<String, Arc<LiveProcess>>>,
    durable: Mutex<HashMap<String, BackgroundProcessTask>>,
    output_store: Option<ToolOutputStore>,
    preview_channel: Mutex<Option<PreviewOwnerChannel>>,
    preview_task: Mutex<Option<String>>,
}

pub(crate) struct BoundBaselineFile {
    pub(crate) workspace: Arc<ManagedWorkspace>,
    pub(crate) path: WorkspaceRelativePathV1,
    pub(crate) before: VerificationFileObservation,
}

struct LiveProcess {
    handle: BackgroundProcessHandle,
    file_versions: Option<Arc<Mutex<Option<Vec<VerificationFileVersions>>>>>,
}

pub(crate) enum BackgroundProcessWriteError {
    TaskUnavailable,
    NotTerminal,
    NotLive,
    Failed {
        detail: String,
    },
    OutcomeUnknown {
        bytes_written: usize,
        detail: String,
    },
}

pub(crate) enum BackgroundProcessResizeError {
    TaskUnavailable,
    NotTerminal,
    NotLive,
    Failed { detail: String },
}

impl BackgroundProcessRegistry {
    pub(crate) fn new(
        workspace: Arc<ManagedWorkspace>,
        linked_workspace: Option<Arc<ManagedWorkspace>>,
        output_store: Option<ToolOutputStore>,
    ) -> Self {
        Self {
            workspace,
            linked_workspace,
            handles: Mutex::new(HashMap::new()),
            durable: Mutex::new(HashMap::new()),
            output_store,
            preview_channel: Mutex::new(None),
            preview_task: Mutex::new(None),
        }
    }

    pub(crate) fn bound_workspace(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Option<Arc<ManagedWorkspace>> {
        std::iter::once(&self.workspace)
            .chain(self.linked_workspace.iter())
            .find(|workspace| workspace.binding().workspace_id() == workspace_id)
            .cloned()
    }

    pub(crate) fn set_preview_channel(&self, preview: Option<PreviewOwnerChannel>) {
        let removed = preview.is_none();
        *self
            .preview_channel
            .lock()
            .expect("preview channel lock poisoned") = preview;
        if removed {
            *self
                .preview_task
                .lock()
                .expect("preview task lock poisoned") = None;
        }
    }

    pub(crate) fn cache_task(&self, task: BackgroundProcessTask) {
        self.durable
            .lock()
            .expect("background process durable cache lock poisoned")
            .insert(task.task_id.clone(), task);
    }

    pub(crate) fn durable_task(&self, task_id: &str) -> Option<BackgroundProcessTask> {
        self.durable
            .lock()
            .expect("background process durable cache lock poisoned")
            .get(task_id)
            .cloned()
    }

    pub(crate) fn durable_tasks(&self) -> Vec<BackgroundProcessTask> {
        self.durable
            .lock()
            .expect("background process durable cache lock poisoned")
            .values()
            .cloned()
            .collect()
    }

    pub(crate) fn read_output(
        &self,
        task_id: &str,
        stream: codepursuit_protocol::ToolOutputStream,
        offset: u64,
        max_bytes: u32,
    ) -> Result<ToolOutputPage, SqliteJournalError> {
        self.output_store
            .as_ref()
            .ok_or_else(|| SqliteJournalError::BackgroundTaskOutputUnavailable {
                task_id: task_id.to_owned(),
                stream,
                detail: "background task output store is unavailable".to_owned(),
            })?
            .read_background(task_id, stream, offset, max_bytes)
    }

    pub(crate) fn live_output_page(
        &self,
        task_id: &str,
        stream: ToolOutputStream,
        offset: u64,
        max_bytes: u32,
    ) -> Result<Option<ToolOutputPage>, SqliteJournalError> {
        let Some(snapshot) = self.snapshot(task_id) else {
            return Ok(None);
        };
        let live = !snapshot.complete;
        let captured = match stream {
            ToolOutputStream::Stdout => snapshot.stdout,
            ToolOutputStream::Stderr => snapshot.stderr,
        };
        let page = page_retained_background_output(
            captured.head_bytes(),
            captured.tail_bytes(),
            captured.omitted_bytes() as u64,
            offset,
            max_bytes,
            live,
        )?;
        Ok(Some(page))
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "The registry launches the selected process and its optional file observations."
    )]
    pub(crate) fn start(
        &self,
        task_id: &str,
        intent: &ProcessIntent,
        cancellation: &ProcessCancellation,
        preview_port: Option<u16>,
        tty: bool,
        sources: &ProcessExecutionSources<'_>,
        baseline_files: Option<Vec<BoundBaselineFile>>,
    ) -> Result<(), ProcessExecutionError> {
        if tty && preview_port.is_some() {
            return Err(ProcessExecutionError::BackgroundStartFailed {
                detail: "tty process.run cannot be combined with preview_port".to_owned(),
            });
        }
        let preview = if let Some(port) = preview_port {
            let owner_channel = self
                .preview_channel
                .lock()
                .expect("preview channel lock poisoned")
                .clone()
                .ok_or_else(|| ProcessExecutionError::BackgroundStartFailed {
                    detail: "process.run preview_port is not configured on the Session owner"
                        .to_owned(),
                })?;
            if owner_channel.port() != port {
                return Err(ProcessExecutionError::BackgroundStartFailed {
                    detail: "process.run preview_port does not match the stdio MCP owner binding"
                        .to_owned(),
                });
            }
            let mut active = self
                .preview_task
                .lock()
                .expect("preview task lock poisoned");
            if let Some(owner) = active.as_deref()
                && owner != task_id
            {
                return Err(ProcessExecutionError::BackgroundStartFailed {
                    detail: format!(
                        "Task {owner} holds isolated preview port {port}. Check that task with process.task.status and process.task.output. To replace it, call process.task.stop on that ID and wait for confirmed_reap."
                    ),
                });
            }
            *active = Some(task_id.to_owned());
            Some(owner_channel.app_capability())
        } else {
            None
        };
        let (file_versions, on_terminal) = match baseline_files {
            Some(files) => {
                let slot = Arc::new(Mutex::new(None));
                let worker_slot = Arc::clone(&slot);
                let callback: BackgroundProcessTerminalObserver =
                    Box::new(move |_output: &ProcessOutput| {
                        let versions = files
                            .into_iter()
                            .map(|file| VerificationFileVersions {
                                before: file.before,
                                after: observe_verification_file(&file.workspace, &file.path),
                            })
                            .collect();
                        *worker_slot
                            .lock()
                            .expect("verification file versions lock poisoned") = Some(versions);
                    });
                (Some(slot), Some(callback))
            }
            None => (None, None),
        };
        let started = match (preview.as_ref(), tty) {
            (Some(preview), _) => self
                .workspace
                .start_background_preview_process_with_sources(
                    intent,
                    ProcessSandboxLevel::Strong,
                    cancellation,
                    sources,
                    preview,
                ),
            (None, true) => self
                .workspace
                .start_background_terminal_process_with_sources(
                    intent,
                    ProcessSandboxLevel::Strong,
                    cancellation,
                    sources,
                ),
            (None, false) => self.workspace.start_background_process_with_sources(
                intent,
                ProcessSandboxLevel::Strong,
                cancellation,
                sources,
                on_terminal,
            ),
        };
        let handle = match started {
            Ok(handle) => Arc::new(LiveProcess {
                handle,
                file_versions,
            }),
            Err(error) => {
                self.release_preview_task(task_id, preview.is_some());
                return Err(error);
            }
        };
        if cancellation.is_cancelled() {
            let _ = handle.handle.stop();
            self.release_preview_task(task_id, preview.is_some());
            return Err(ProcessExecutionError::BackgroundStartupFailed {
                detail: "background process was cancelled after Strong readiness".to_owned(),
            });
        }
        let mut handles = self
            .handles
            .lock()
            .expect("background process registry lock poisoned");
        if handles.contains_key(task_id) {
            let _ = handle.handle.stop();
            drop(handles);
            self.release_preview_task(task_id, preview.is_some());
            return Err(ProcessExecutionError::BackgroundStartupFailed {
                detail: "background task identity is already registered".to_owned(),
            });
        }
        handles.insert(task_id.to_owned(), handle);
        if cancellation.is_cancelled() {
            let handle = handles
                .remove(task_id)
                .expect("background task was inserted immediately before cancellation check");
            drop(handles);
            let _ = handle.handle.stop();
            self.release_preview_task(task_id, preview.is_some());
            return Err(ProcessExecutionError::BackgroundStartupFailed {
                detail: "background process was cancelled after Strong readiness".to_owned(),
            });
        }
        Ok(())
    }

    pub(crate) fn snapshot(&self, task_id: &str) -> Option<BackgroundProcessSnapshot> {
        self.handles
            .lock()
            .expect("background process registry lock poisoned")
            .get(task_id)
            .map(|handle| handle.handle.snapshot())
    }

    pub(crate) fn is_complete(&self, task_id: &str) -> Option<bool> {
        self.handles
            .lock()
            .expect("background process registry lock poisoned")
            .get(task_id)
            .map(|handle| handle.handle.is_complete())
    }

    pub(crate) fn file_versions(&self, task_id: &str) -> Option<Vec<VerificationFileVersions>> {
        let handle = self
            .handles
            .lock()
            .expect("background process registry lock poisoned")
            .get(task_id)
            .cloned()?;
        let versions = handle.file_versions.as_ref()?;
        let versions = versions
            .lock()
            .expect("verification file versions lock poisoned");
        versions.clone()
    }

    pub(crate) fn wait_for_completion(
        &self,
        task_id: &str,
        timeout: Duration,
        cancellation: &ProcessCancellation,
    ) {
        let started = Instant::now();
        let handle = self
            .handles
            .lock()
            .expect("background process registry lock poisoned")
            .get(task_id)
            .cloned();
        let Some(handle) = handle else {
            return;
        };
        let active = self
            .durable
            .lock()
            .expect("background process durable cache lock poisoned")
            .get(task_id)
            .is_some_and(|task| !task.state.is_terminal());
        if !active {
            return;
        }
        loop {
            if handle.handle.is_complete() || cancellation.is_cancelled() {
                return;
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return;
            }
            std::thread::sleep(remaining.min(Duration::from_millis(10)));
        }
    }

    pub(crate) fn terminal_mode(&self, task_id: &str) -> Option<bool> {
        if let Some(snapshot) = self.snapshot(task_id) {
            return Some(snapshot.terminal);
        }
        self.durable_task(task_id)
            .and_then(|task| terminal_mode_from_json(task.terminal_json.as_deref()))
    }

    pub(crate) fn write_stdin(
        &self,
        task_id: &str,
        bytes: &[u8],
        cancellation: &ProcessCancellation,
    ) -> Result<usize, BackgroundProcessWriteError> {
        let task = self
            .durable_task(task_id)
            .ok_or(BackgroundProcessWriteError::TaskUnavailable)?;
        if self.terminal_mode(task_id) == Some(false) {
            return Err(BackgroundProcessWriteError::NotTerminal);
        }
        if !matches!(
            task.state,
            codepursuit_storage::BackgroundProcessTaskState::Running
        ) || !task.ready
        {
            return Err(BackgroundProcessWriteError::NotLive);
        }
        let handle = self
            .handles
            .lock()
            .expect("background process registry lock poisoned")
            .get(task_id)
            .cloned()
            .ok_or(BackgroundProcessWriteError::NotLive)?;
        let snapshot = handle.handle.snapshot();
        if !snapshot.terminal {
            return Err(BackgroundProcessWriteError::NotTerminal);
        }
        if snapshot.complete || snapshot.termination.is_some() {
            return Err(BackgroundProcessWriteError::NotLive);
        }
        handle
            .handle
            .write_stdin(bytes, std::time::Duration::from_secs(1), cancellation)
            .map(|()| bytes.len())
            .map_err(|error| {
                let bytes_written = error.bytes_written();
                let detail = error.into_error().to_string();
                if bytes_written == 0 {
                    BackgroundProcessWriteError::Failed { detail }
                } else {
                    BackgroundProcessWriteError::OutcomeUnknown {
                        bytes_written,
                        detail,
                    }
                }
            })
    }

    pub(crate) fn resize_terminal(
        &self,
        task_id: &str,
        rows: u16,
        cols: u16,
        cancellation: &ProcessCancellation,
    ) -> Result<(), BackgroundProcessResizeError> {
        let task = self
            .durable_task(task_id)
            .ok_or(BackgroundProcessResizeError::TaskUnavailable)?;
        if self.terminal_mode(task_id) == Some(false) {
            return Err(BackgroundProcessResizeError::NotTerminal);
        }
        if !matches!(
            task.state,
            codepursuit_storage::BackgroundProcessTaskState::Running
        ) || !task.ready
        {
            return Err(BackgroundProcessResizeError::NotLive);
        }
        let handle = self
            .handles
            .lock()
            .expect("background process registry lock poisoned")
            .get(task_id)
            .cloned()
            .ok_or(BackgroundProcessResizeError::NotLive)?;
        let snapshot = handle.handle.snapshot();
        if !snapshot.terminal {
            return Err(BackgroundProcessResizeError::NotTerminal);
        }
        if snapshot.complete || snapshot.termination.is_some() {
            return Err(BackgroundProcessResizeError::NotLive);
        }
        handle
            .handle
            .resize_terminal(rows, cols, cancellation)
            .map_err(|error| BackgroundProcessResizeError::Failed {
                detail: error.to_string(),
            })
    }

    pub(crate) fn stop(&self, task_id: &str) -> Result<ProcessOutput, ProcessExecutionError> {
        let handle = self
            .handles
            .lock()
            .expect("background process registry lock poisoned")
            .get(task_id)
            .cloned()
            .ok_or_else(|| ProcessExecutionError::BackgroundStartupFailed {
                detail: "background task has no live supervisor in this Session".to_owned(),
            })?;
        handle.handle.stop()
    }

    pub(crate) fn join(&self, task_id: &str) -> Result<ProcessOutput, ProcessExecutionError> {
        let handle = self
            .handles
            .lock()
            .expect("background process registry lock poisoned")
            .get(task_id)
            .cloned()
            .ok_or_else(|| ProcessExecutionError::BackgroundStartupFailed {
                detail: "background task has no live supervisor in this Session".to_owned(),
            })?;
        handle.handle.join()
    }

    pub(crate) fn task_ids(&self) -> Vec<String> {
        self.handles
            .lock()
            .expect("background process registry lock poisoned")
            .keys()
            .cloned()
            .collect()
    }

    pub(crate) fn remove(&self, task_id: &str) {
        self.handles
            .lock()
            .expect("background process registry lock poisoned")
            .remove(task_id);
        self.release_preview_task(task_id, true);
    }

    fn release_preview_task(&self, task_id: &str, preview: bool) {
        if !preview {
            return;
        }
        let mut preview_task = self
            .preview_task
            .lock()
            .expect("preview task lock poisoned");
        if preview_task.as_deref() == Some(task_id) {
            if let Some(channel) = self
                .preview_channel
                .lock()
                .expect("preview channel lock poisoned")
                .as_ref()
            {
                channel.cleanup_app_socket();
            }
            *preview_task = None;
        }
    }
}

pub(crate) fn terminal_mode_from_json(terminal_json: Option<&str>) -> Option<bool> {
    terminal_json
        .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
        .and_then(|value| {
            value
                .get("output_mode")
                .and_then(serde_json::Value::as_str)
                .map(|mode| mode == "combined_terminal")
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_platform::HeadTailCapture;

    #[test]
    fn removing_preview_channel_clears_the_preview_capability_and_task_binding() {
        let root = std::env::temp_dir().join(format!(
            "codepursuit-preview-channel-removal-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let workspace = Arc::new(
            ManagedWorkspace::open(
                &root,
                codepursuit_protocol::WorkspaceId::new("preview-removal").unwrap(),
            )
            .unwrap(),
        );
        let registry = BackgroundProcessRegistry::new(workspace, None, None);
        registry.set_preview_channel(Some(PreviewOwnerChannel::create(4173, &root).unwrap()));
        *registry
            .preview_task
            .lock()
            .expect("preview task lock poisoned") = Some("settled-preview".to_owned());

        registry.set_preview_channel(None);

        assert!(
            registry
                .preview_channel
                .lock()
                .expect("preview channel lock poisoned")
                .is_none()
        );
        assert!(
            registry
                .preview_task
                .lock()
                .expect("preview task lock poisoned")
                .is_none()
        );
        drop(registry);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn captured(bytes: &[u8]) -> codepursuit_platform::CapturedProcessStream {
        let mut capture = HeadTailCapture::new(8);
        capture.push(bytes);
        capture.finish()
    }

    #[test]
    fn live_background_output_uses_absolute_positions_when_the_tail_rolls() {
        let mut capture = HeadTailCapture::new(8);
        capture.push(b"01234567");
        let initial = capture.clone().finish();
        let continuous = page_retained_background_output(
            initial.head_bytes(),
            initial.tail_bytes(),
            initial.omitted_bytes() as u64,
            2,
            4,
            true,
        )
        .unwrap();
        assert_eq!(continuous.bytes, b"2345");
        assert_eq!(continuous.head_bytes, 4);
        assert_eq!(continuous.next_offset, Some(6));

        let first = page_retained_background_output(
            initial.head_bytes(),
            initial.tail_bytes(),
            initial.omitted_bytes() as u64,
            4,
            2,
            true,
        )
        .unwrap();
        assert_eq!(first.bytes, b"45");
        assert_eq!(first.offset, 4);
        assert_eq!(first.stored_bytes, 8);
        assert_eq!(first.head_bytes, 4);
        assert_eq!(first.unavailable_bytes, 0);
        assert_eq!(first.next_offset, Some(6));

        capture.push(b"89AB");
        let rolled = capture.finish();
        assert_eq!(rolled.head_bytes(), b"0123");
        assert_eq!(rolled.tail_bytes(), b"89AB");
        assert_eq!(rolled.omitted_bytes(), 4);
        let gap = page_retained_background_output(
            rolled.head_bytes(),
            rolled.tail_bytes(),
            rolled.omitted_bytes() as u64,
            6,
            2,
            true,
        )
        .unwrap();
        assert!(gap.bytes.is_empty());
        assert_eq!(gap.offset, 6);
        assert_eq!(gap.stored_bytes, 8);
        assert_eq!(gap.head_bytes, 4);
        assert_eq!(gap.unavailable_bytes, 4);
        assert_eq!(gap.next_offset, Some(8));

        let live_tail = page_retained_background_output(
            rolled.head_bytes(),
            rolled.tail_bytes(),
            rolled.omitted_bytes() as u64,
            8,
            4,
            true,
        )
        .unwrap();
        let settled_tail = page_retained_background_output(
            rolled.head_bytes(),
            rolled.tail_bytes(),
            rolled.omitted_bytes() as u64,
            8,
            4,
            false,
        )
        .unwrap();
        assert_eq!(live_tail.bytes, b"89AB");
        assert_eq!(settled_tail.bytes, live_tail.bytes);
        assert_eq!(settled_tail.offset, live_tail.offset);
        assert_eq!(settled_tail.stored_bytes, live_tail.stored_bytes);
        assert_eq!(settled_tail.head_bytes, live_tail.head_bytes);
        assert_eq!(settled_tail.unavailable_bytes, live_tail.unavailable_bytes);
        assert_eq!(live_tail.next_offset, Some(12));
        assert_eq!(settled_tail.next_offset, None);

        let live_eof = page_retained_background_output(
            rolled.head_bytes(),
            rolled.tail_bytes(),
            rolled.omitted_bytes() as u64,
            12,
            4,
            true,
        )
        .unwrap();
        let settled_eof = page_retained_background_output(
            rolled.head_bytes(),
            rolled.tail_bytes(),
            rolled.omitted_bytes() as u64,
            12,
            4,
            false,
        )
        .unwrap();
        assert!(live_eof.bytes.is_empty());
        assert_eq!(live_eof.next_offset, Some(12));
        assert_eq!(settled_eof.next_offset, None);

        let empty = captured(b"");
        assert_eq!(
            page_retained_background_output(
                empty.head_bytes(),
                empty.tail_bytes(),
                empty.omitted_bytes() as u64,
                0,
                4,
                true,
            )
            .unwrap()
            .next_offset,
            Some(0)
        );
        assert_eq!(
            page_retained_background_output(
                empty.head_bytes(),
                empty.tail_bytes(),
                empty.omitted_bytes() as u64,
                0,
                4,
                false,
            )
            .unwrap()
            .next_offset,
            None
        );
        assert!(matches!(
            page_retained_background_output(
                rolled.head_bytes(),
                rolled.tail_bytes(),
                rolled.omitted_bytes() as u64,
                13,
                4,
                false,
            ),
            Err(SqliteJournalError::ToolOutputRangeOutOfBounds {
                offset: 13,
                addressable_bytes: 12
            })
        ));
    }
}
